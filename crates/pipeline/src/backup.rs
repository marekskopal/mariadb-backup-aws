//! The backup run and its commit protocol (spec §5.2): the multipart upload is completed
//! only after `mariadb-dump` exited 0 and produced output, and every other outcome
//! (dump failure, upload failure, timeout, signal) aborts it, so no backup object exists
//! unless the dump fully succeeded.

use std::ffi::OsString;
use std::future::Future;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use secrecy::{ExposeSecret, SecretString};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;

use crate::encode::{self, EncodeSettings, EncodeStats, Part};
use crate::store::{CompletedPart, ObjectStore, StoreError};

/// How much of `mariadb-dump`'s stderr is kept for the error message.
const STDERR_TAIL: usize = 16 * 1024;

/// The `mariadb-dump` invocation.
pub struct DumpCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    /// Written to the child's stdin, read back as `--defaults-extra-file=/dev/stdin`.
    pub option_file: SecretString,
    /// `PATH` for the child; nothing else from our environment is passed on.
    pub path: Option<OsString>,
}

/// One backup to run.
pub struct Backup {
    pub dump: DumpCommand,
    /// age recipients; empty means no client-side encryption.
    pub recipients: Vec<Box<dyn age::Recipient + Send>>,
    pub compression_level: i32,
    pub key: String,
    pub metadata: Vec<(String, String)>,
    pub part_size: usize,
    pub concurrency: usize,
    pub timeout: Duration,
}

/// What a successful backup produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub key: String,
    pub stats: EncodeStats,
}

/// Why a backup failed. In every case the upload was aborted (or its abort failed and
/// was logged), so nothing was stored.
#[derive(Debug, thiserror::Error)]
pub enum BackupError {
    #[error("dump failed: {0}")]
    Dump(String),
    #[error("upload failed: {0}")]
    Upload(String),
    #[error("backup did not finish within {} (BACKUP_TIMEOUT)", humanize(*.0))]
    Timeout(Duration),
    #[error("interrupted by {0}")]
    Interrupted(&'static str),
    #[error("{0}")]
    Internal(String),
}

fn humanize(duration: Duration) -> String {
    format!("{}s", duration.as_secs())
}

/// Runs one backup. `cancel` resolves (with the signal name) when the run must stop.
pub async fn run<S: ObjectStore>(
    store: Arc<S>,
    backup: Backup,
    cancel: impl Future<Output = &'static str>,
) -> Result<Summary, BackupError> {
    let Backup {
        dump,
        recipients,
        compression_level,
        key,
        metadata,
        part_size,
        concurrency,
        timeout,
    } = backup;
    let key: Arc<str> = key.into();

    let upload_id: Arc<str> = store
        .create_upload(&key, &metadata)
        .await
        .map_err(|error| BackupError::Upload(format!("cannot start the upload of {key}: {error}")))?
        .into();
    tracing::debug!(%key, %upload_id, "multipart upload started");

    let settings = EncodeSettings {
        recipients,
        level: compression_level,
        part_size,
    };
    let outcome = tokio::select! {
        outcome = transfer(&store, &key, &upload_id, dump, settings, concurrency.max(1)) => outcome,
        () = tokio::time::sleep(timeout) => Err(BackupError::Timeout(timeout)),
        signal = cancel => Err(BackupError::Interrupted(signal)),
    };

    let result = match outcome {
        Ok((parts, stats)) => store
            .complete_upload(&key, &upload_id, parts)
            .await
            .map(|()| Summary {
                key: key.to_string(),
                stats,
            })
            .map_err(|error| {
                BackupError::Upload(format!("cannot complete the upload of {key}: {error}"))
            }),
        Err(error) => Err(error),
    };

    if result.is_err() {
        match store.abort_upload(&key, &upload_id).await {
            Ok(()) => tracing::debug!(%key, %upload_id, "multipart upload aborted"),
            Err(error) => tracing::error!(
                %key, %upload_id, %error,
                "could not abort the multipart upload; its parts stay in the bucket until an \
                 AbortIncompleteMultipartUpload lifecycle rule removes them"
            ),
        }
    }

    result
}

/// Runs `mariadb-dump`, the encoder thread and the uploads until all three finish.
/// Dropping this future (timeout, signal) kills the child and cancels the uploads.
async fn transfer<S: ObjectStore>(
    store: &Arc<S>,
    key: &Arc<str>,
    upload_id: &Arc<str>,
    dump: DumpCommand,
    settings: EncodeSettings,
    concurrency: usize,
) -> Result<(Vec<CompletedPart>, EncodeStats), BackupError> {
    let mut command = tokio::process::Command::new(&dump.program);
    command
        .args(&dump.args)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some(path) = &dump.path {
        command.env("PATH", path);
    }
    let mut child = command.spawn().map_err(|error| {
        BackupError::Dump(format!("cannot start {}: {error}", dump.program.display()))
    })?;

    let missing =
        |what: &str| BackupError::Internal(format!("the dump process has no {what} pipe"));
    let mut stdin = child.stdin.take().ok_or_else(|| missing("stdin"))?;
    let stderr = child.stderr.take().ok_or_else(|| missing("stderr"))?;
    let stdout = std::fs::File::from(
        child
            .stdout
            .take()
            .ok_or_else(|| missing("stdout"))?
            .into_owned_fd()
            .map_err(|error| {
                BackupError::Internal(format!("cannot take the dump's stdout: {error}"))
            })?,
    );

    let (parts_tx, parts_rx) = mpsc::channel::<Part>(1);
    let (done_tx, done_rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("encode".to_owned())
        .spawn(move || {
            let _ = done_tx.send(encode::encode(stdout, &settings, parts_tx));
        })
        .map_err(|error| {
            BackupError::Internal(format!("cannot start the encoder thread: {error}"))
        })?;

    let option_file = dump.option_file;
    let pass_option_file = async move {
        let written = stdin
            .write_all(option_file.expose_secret().as_bytes())
            .await;
        drop(stdin); // EOF: the client stops reading its option file
        written
    };

    let (option_file_passed, stderr_tail, dump_exit, uploaded, encoder_result) = tokio::join!(
        pass_option_file,
        tail(stderr, STDERR_TAIL),
        child.wait(),
        upload_parts(
            Arc::clone(store),
            Arc::clone(key),
            Arc::clone(upload_id),
            parts_rx,
            concurrency
        ),
        done_rx,
    );

    // An upload failure comes first: it stops the encoder, which in turn kills the dump
    // with SIGPIPE, so the dump's failure is only a consequence.
    let parts = uploaded.map_err(|error| BackupError::Upload(error.0))?;

    let status = dump_exit
        .map_err(|error| BackupError::Internal(format!("cannot wait for mariadb-dump: {error}")))?;
    if !status.success() {
        let stderr = stderr_tail.trim();
        return Err(BackupError::Dump(if stderr.is_empty() {
            format!("mariadb-dump {status}")
        } else {
            format!("mariadb-dump {status}: {stderr}")
        }));
    }
    if let Err(error) = option_file_passed
        && error.kind() != std::io::ErrorKind::BrokenPipe
    {
        return Err(BackupError::Internal(format!(
            "cannot pass the option file to mariadb-dump: {error}"
        )));
    }

    let encoded = encoder_result
        .map_err(|_| BackupError::Internal("the encoder thread ended without a result".to_owned()))?
        .map_err(|error| {
            BackupError::Internal(format!("compressing or encrypting failed: {error}"))
        })?;
    if encoded.bytes_in == 0 {
        return Err(BackupError::Dump(
            "mariadb-dump exited successfully but wrote nothing".to_owned(),
        ));
    }
    if !stderr_tail.trim().is_empty() {
        tracing::warn!(stderr = %stderr_tail.trim(), "mariadb-dump succeeded with warnings");
    }

    Ok((parts, encoded))
}

/// Uploads parts as they arrive, with at most `concurrency` in flight. A part is only
/// taken from the channel when a slot is free, which bounds memory to about
/// `part_size × (concurrency + 2)`: the parts in flight, one waiting in the channel and
/// one being filled. Returns on the first failure.
async fn upload_parts<S: ObjectStore>(
    store: Arc<S>,
    key: Arc<str>,
    upload_id: Arc<str>,
    mut parts: mpsc::Receiver<Part>,
    concurrency: usize,
) -> Result<Vec<CompletedPart>, StoreError> {
    let mut in_flight = JoinSet::new();
    let mut completed = Vec::new();
    let mut open = true;

    while open || !in_flight.is_empty() {
        tokio::select! {
            part = parts.recv(), if open && in_flight.len() < concurrency => match part {
                Some(Part { number, data }) => {
                    let (store, key, upload_id) = (Arc::clone(&store), Arc::clone(&key), Arc::clone(&upload_id));
                    in_flight.spawn(async move {
                        tracing::debug!(part = number, bytes = data.len(), "uploading part");
                        store.upload_part(&key, &upload_id, number, data).await
                    });
                }
                None => open = false,
            },
            Some(result) = in_flight.join_next(), if !in_flight.is_empty() => {
                let part = result.map_err(|error| StoreError(format!("upload task failed: {error}")))??;
                completed.push(part);
            }
        }
    }

    completed.sort_by_key(|part| part.number);
    Ok(completed)
}

/// Reads a stream to its end, keeping only the last `limit` bytes.
async fn tail(mut stream: impl AsyncRead + Unpin, limit: usize) -> String {
    let mut kept = Vec::new();
    let mut chunk = [0_u8; 4096];
    while let Ok(read) = stream.read(&mut chunk).await {
        if read == 0 {
            break;
        }
        kept.extend_from_slice(chunk.get(..read).unwrap_or_default());
        if kept.len() > limit {
            kept.drain(..kept.len().saturating_sub(limit));
        }
    }
    String::from_utf8_lossy(&kept).into_owned()
}
