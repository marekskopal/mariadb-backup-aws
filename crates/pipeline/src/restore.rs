//! Restore: download a backup, decrypt it if it is age-encrypted, decompress it, and
//! write the SQL dump. Decoding runs on its own thread, fed by the download over a
//! bounded channel, so memory stays small whatever the backup size.

use std::io::{self, BufRead, BufReader, Read, Write};

use aws_sdk_s3::primitives::ByteStream;
use tokio::sync::{mpsc, oneshot};

/// Why a restore failed.
#[derive(Debug, thiserror::Error)]
pub enum RestoreError {
    #[error("download failed: {0}")]
    Download(String),
    #[error("cannot decode the backup: {0}")]
    Decode(String),
    #[error("cannot write the dump: {0}")]
    Output(String),
}

const AGE_HEADER: &[u8] = b"age-encryption.org/v1";

/// Streams `body` through decryption (when the data is age-encrypted, detected from its
/// header, not its name) and zstd into `output`. Returns the dump size in bytes.
pub async fn decode(
    mut body: ByteStream,
    identities: Vec<age::pq::Identity>,
    output: Box<dyn Write + Send>,
) -> Result<u64, RestoreError> {
    let (chunks_tx, chunks_rx) = mpsc::channel(4);
    let (done_tx, done_rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("decode".to_owned())
        .spawn(move || {
            let _ = done_tx.send(decode_sync(
                ChannelReader::new(chunks_rx),
                &identities,
                output,
            ));
        })
        .map_err(|error| {
            RestoreError::Output(format!("cannot start the decoder thread: {error}"))
        })?;

    let mut download = Ok(());
    while let Some(chunk) = body.next().await {
        let chunk = chunk.map_err(|error| error.to_string());
        let failed = chunk.is_err();
        if let Err(error) = &chunk {
            download = Err(RestoreError::Download(error.clone()));
        }
        if chunks_tx.send(chunk).await.is_err() || failed {
            break; // the decoder stopped (its error is reported below) or the download broke
        }
    }
    drop(chunks_tx);

    let decoded = done_rx.await.map_err(|_| {
        RestoreError::Output("the decoder thread ended without a result".to_owned())
    })?;
    download?;
    decoded
}

fn decode_sync(
    input: impl Read,
    identities: &[age::pq::Identity],
    mut output: Box<dyn Write + Send>,
) -> Result<u64, RestoreError> {
    let mut input = BufReader::new(input);
    let header = input
        .fill_buf()
        .map_err(|error| RestoreError::Download(error.to_string()))?;
    let encrypted = header.starts_with(AGE_HEADER);

    let plain: Box<dyn Read> = if encrypted {
        if identities.is_empty() {
            return Err(RestoreError::Decode(
                "the backup is age-encrypted; pass the private key with --identity FILE".to_owned(),
            ));
        }
        let decryptor =
            age::Decryptor::new(input).map_err(|error| RestoreError::Decode(error.to_string()))?;
        Box::new(
            decryptor
                .decrypt(
                    identities
                        .iter()
                        .map(|identity| identity as &dyn age::Identity),
                )
                .map_err(|error| {
                    RestoreError::Decode(format!("{error} (is this the right private key?)"))
                })?,
        )
    } else {
        Box::new(input)
    };

    let mut decoder = zstd::stream::read::Decoder::new(plain)
        .map_err(|error| RestoreError::Decode(error.to_string()))?;
    let bytes = copy(&mut decoder, &mut output)?;
    output
        .flush()
        .map_err(|error| RestoreError::Output(error.to_string()))?;

    Ok(bytes)
}

/// `io::copy`, telling read errors (corrupt or truncated data) from write errors.
fn copy(input: &mut impl Read, output: &mut impl Write) -> Result<u64, RestoreError> {
    let mut buffer = vec![0_u8; 64 * 1024];
    let mut total = 0_u64;
    loop {
        let read = match input.read(&mut buffer) {
            Ok(0) => return Ok(total),
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(RestoreError::Decode(error.to_string())),
        };
        let chunk = buffer.get(..read).unwrap_or_default();
        output
            .write_all(chunk)
            .map_err(|error| RestoreError::Output(error.to_string()))?;
        total = total.saturating_add(read as u64);
    }
}

/// A blocking `Read` over chunks arriving from the async download.
struct ChannelReader {
    chunks: mpsc::Receiver<Result<bytes::Bytes, String>>,
    current: bytes::Bytes,
}

impl ChannelReader {
    fn new(chunks: mpsc::Receiver<Result<bytes::Bytes, String>>) -> Self {
        Self {
            chunks,
            current: bytes::Bytes::new(),
        }
    }
}

impl Read for ChannelReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.current.is_empty() {
            match self.chunks.blocking_recv() {
                Some(Ok(chunk)) => self.current = chunk,
                Some(Err(error)) => return Err(io::Error::other(error)),
                None => return Ok(0),
            }
        }
        let read = buffer.len().min(self.current.len());
        let chunk = self.current.split_to(read);
        buffer
            .get_mut(..read)
            .ok_or_else(|| io::Error::other("buffer too small"))?
            .copy_from_slice(&chunk);
        Ok(read)
    }
}
