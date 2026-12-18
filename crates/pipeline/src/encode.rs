//! The CPU-bound half of the pipeline, run on its own thread: read the dump, compress it
//! with zstd, optionally encrypt it with age, and cut the result into parts that are
//! handed to the async uploader over a bounded channel.

use std::io::{self, Read, Write};

use tokio::sync::mpsc;

/// S3 allows at most 10,000 parts per upload.
pub const MAX_PARTS: i32 = 10_000;

/// One multipart part.
pub(crate) struct Part {
    pub number: i32,
    pub data: Vec<u8>,
}

/// Byte counts of a finished encode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EncodeStats {
    /// Bytes read from `mariadb-dump`.
    pub bytes_in: u64,
    /// Bytes uploaded (compressed, and encrypted if enabled).
    pub bytes_out: u64,
    /// Number of parts.
    pub parts: i32,
}

/// What the encoder needs besides its input.
pub(crate) struct EncodeSettings {
    pub recipients: Vec<Box<dyn age::Recipient + Send>>,
    pub level: i32,
    pub part_size: usize,
}

/// Collects output into `part_size` buffers and sends each full one to the uploader.
/// `blocking_send` on a channel of capacity 1 is the backpressure: when the uploader is
/// busy, this thread stops reading and `mariadb-dump` blocks on its full pipe.
struct PartSink {
    buffer: Vec<u8>,
    part_size: usize,
    next: i32,
    bytes_out: u64,
    parts: mpsc::Sender<Part>,
}

impl PartSink {
    fn new(part_size: usize, parts: mpsc::Sender<Part>) -> Self {
        Self {
            buffer: Vec::with_capacity(part_size),
            part_size,
            next: 1,
            bytes_out: 0,
            parts,
        }
    }

    fn send(&mut self) -> io::Result<()> {
        if self.next > MAX_PARTS {
            return Err(io::Error::other(format!(
                "the backup needs more than {MAX_PARTS} parts; raise PART_SIZE"
            )));
        }
        let data = std::mem::replace(&mut self.buffer, Vec::with_capacity(self.part_size));
        let number = self.next;
        self.parts
            .blocking_send(Part { number, data })
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "the uploader stopped"))?;
        self.next = number.saturating_add(1);
        Ok(())
    }

    /// Sends the last, possibly short, part. An empty last part is only skipped when
    /// earlier parts exist: an upload needs at least one part.
    fn finish(mut self, bytes_in: u64) -> io::Result<EncodeStats> {
        if !self.buffer.is_empty() || self.next == 1 {
            self.send()?;
        }
        Ok(EncodeStats {
            bytes_in,
            bytes_out: self.bytes_out,
            parts: self.next.saturating_sub(1),
        })
    }
}

impl Write for PartSink {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let room = self.part_size.saturating_sub(self.buffer.len());
        let (taken, _) = data.split_at(room.min(data.len()));
        self.buffer.extend_from_slice(taken);
        self.bytes_out = self.bytes_out.saturating_add(taken.len() as u64);
        if self.buffer.len() >= self.part_size {
            self.send()?;
        }
        Ok(taken.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The sink, behind age encryption or not.
enum Output {
    Plain(PartSink),
    Age(age::stream::StreamWriter<PartSink>),
}

impl Write for Output {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        match self {
            Output::Plain(sink) => sink.write(data),
            Output::Age(writer) => writer.write(data),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Output::Plain(sink) => sink.flush(),
            Output::Age(writer) => writer.flush(),
        }
    }
}

/// Reads `input` to its end, encodes it, and sends the parts. Returns when the input is
/// exhausted (the dump exited or was killed) or when the uploader has gone away.
pub(crate) fn encode(
    mut input: impl Read,
    settings: &EncodeSettings,
    parts: mpsc::Sender<Part>,
) -> io::Result<EncodeStats> {
    let sink = PartSink::new(settings.part_size, parts);
    let output = if settings.recipients.is_empty() {
        Output::Plain(sink)
    } else {
        let encryptor = age::Encryptor::with_recipients(
            settings
                .recipients
                .iter()
                .map(|recipient| recipient.as_ref() as &dyn age::Recipient),
        )
        .map_err(io::Error::other)?;
        Output::Age(encryptor.wrap_output(sink)?)
    };

    let mut zstd = zstd::stream::write::Encoder::new(output, settings.level)?;
    // A frame checksum lets a restore detect corruption even without encryption.
    zstd.include_checksum(true)?;
    let bytes_in = io::copy(&mut input, &mut zstd)?;

    let sink = match zstd.finish()? {
        Output::Plain(sink) => sink,
        Output::Age(writer) => writer.finish()?,
    };
    sink.finish(bytes_in)
}

/// Parses age post-quantum recipients (`age1pq1…`); see
/// `mariadb_backup_aws_core::config::parse_recipients` for why only those.
pub fn parse_recipients(
    recipients: &[String],
) -> Result<Vec<Box<dyn age::Recipient + Send>>, String> {
    recipients
        .iter()
        .map(|recipient| {
            let parsed = recipient.parse::<age::pq::Recipient>().map_err(|error| {
                let shown: String = recipient.chars().take(16).collect();
                format!(
                    "AGE_RECIPIENTS `{shown}…` is not a valid age post-quantum public key: {error}"
                )
            })?;
            Ok(Box::new(parsed) as Box<dyn age::Recipient + Send>)
        })
        .collect()
}
