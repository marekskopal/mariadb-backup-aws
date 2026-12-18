//! The `backup` command: build the dump command, the object key and the store from the
//! configuration, run the pipeline, and map the outcome to an exit code (spec §8.2).

use std::num::NonZeroU32;
use std::process::ExitCode;
use std::sync::Arc;

use jiff::Timestamp;
use mariadb_backup_aws_core::config::{Config, Retention};
use mariadb_backup_aws_core::dump::{self, ConnectionSettings, Databases, Tls};
use mariadb_backup_aws_core::naming::{self, Prefix};
use mariadb_backup_aws_core::retention::lifecycle_coverage;
use mariadb_backup_aws_pipeline::s3::S3Store;
use mariadb_backup_aws_pipeline::{Backup, BackupError, DumpCommand};

use crate::settings::Loaded;

/// Exit codes (spec §8.2).
pub const EXIT_INTERNAL: u8 = 1;
pub const EXIT_CONFIG: u8 = 2;
pub const EXIT_DUMP: u8 = 3;
pub const EXIT_UPLOAD: u8 = 4;
pub const EXIT_RETENTION: u8 = 5;
pub const EXIT_TIMEOUT: u8 = 6;
pub const EXIT_SIGINT: u8 = 130;
pub const EXIT_SIGTERM: u8 = 143;

/// Runs one backup. Logging must already be set up.
pub fn run(loaded: Loaded) -> ExitCode {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        // The work is I/O-bound and the encoder has its own thread: two workers suffice.
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            tracing::error!(%error, "cannot start the async runtime");
            return ExitCode::from(EXIT_INTERNAL);
        }
    };

    runtime.block_on(backup(loaded))
}

async fn backup(loaded: Loaded) -> ExitCode {
    let request = match prepare(&loaded) {
        Ok(request) => request,
        Err(code) => return code,
    };
    let config = &loaded.config;

    tracing::info!(key = %request.key, bucket = %config.s3.bucket, encrypted = !request.recipients.is_empty(), "backup started");
    let started = std::time::Instant::now();
    let store = Arc::new(S3Store::new(&config.s3).await);
    if config.retention == Retention::Lifecycle {
        check_lifecycle(&store, &config.s3.prefix).await;
    }

    let summary = match mariadb_backup_aws_pipeline::run(
        Arc::clone(&store),
        request,
        shutdown_signal(),
    )
    .await
    {
        Ok(summary) => summary,
        Err(error) => {
            tracing::error!("{error}; nothing was stored");
            return ExitCode::from(match error {
                BackupError::Dump(_) => EXIT_DUMP,
                BackupError::Upload(_) => EXIT_UPLOAD,
                BackupError::Timeout(_) => EXIT_TIMEOUT,
                BackupError::Interrupted("SIGINT") => EXIT_SIGINT,
                BackupError::Interrupted(_) => EXIT_SIGTERM,
                BackupError::Internal(_) => EXIT_INTERNAL,
            });
        }
    };
    let stats = summary.stats;
    tracing::info!(
        key = %summary.key,
        dump_bytes = stats.bytes_in,
        stored_bytes = stats.bytes_out,
        parts = stats.parts,
        seconds = started.elapsed().as_secs(),
        "backup completed"
    );

    match config.retention {
        Retention::Count(keep) => prune(&store, &config.s3.prefix, keep, &summary.key).await,
        Retention::Lifecycle => ExitCode::SUCCESS,
    }
}

/// Builds the pipeline request from the configuration; on failure, logs why and returns
/// the exit code.
fn prepare(loaded: &Loaded) -> Result<Backup, ExitCode> {
    let config = &loaded.config;
    warn_about_weak_settings(config, loaded.recipients.is_some());

    let recipients = loaded
        .recipients
        .as_deref()
        .map(mariadb_backup_aws_pipeline::parse_recipients)
        .transpose()
        .map_err(|error| {
            tracing::error!("{error}");
            ExitCode::from(EXIT_CONFIG)
        })?
        .unwrap_or_default();

    let option_file = dump::option_file(&ConnectionSettings {
        endpoint: &config.db.endpoint,
        user: &config.db.user,
        password: &loaded.password,
        tls: &config.db.tls,
    })
    .map_err(|error| {
        tracing::error!("{error}");
        ExitCode::from(EXIT_CONFIG)
    })?;

    let mut random = [0_u8; 4];
    getrandom::fill(&mut random).map_err(|error| {
        tracing::error!(%error, "cannot read random bytes for the object key");
        ExitCode::from(EXIT_INTERNAL)
    })?;
    let encrypted = !recipients.is_empty();

    Ok(Backup {
        dump: DumpCommand {
            program: "mariadb-dump".into(),
            args: dump::dump_args(&config.db.extra_dump_options, &config.db.databases),
            option_file,
            path: std::env::var_os("PATH"),
        },
        recipients,
        compression_level: i32::from(config.compression_level),
        key: naming::object_key(&config.s3.prefix, Timestamp::now(), random, encrypted),
        metadata: metadata(config, encrypted),
        part_size: usize::try_from(config.part_size).unwrap_or(usize::MAX),
        concurrency: usize::from(config.upload_concurrency.get()),
        timeout: config.backup_timeout,
    })
}

/// Count-based retention after a stored backup. A failure exits with 5: the new backup
/// is stored, but old ones may remain.
async fn prune(
    store: &S3Store,
    prefix: &Prefix,
    keep: NonZeroU32,
    just_uploaded: &str,
) -> ExitCode {
    match mariadb_backup_aws_pipeline::retention::apply(store, prefix, keep, just_uploaded).await {
        Ok(deleted) => {
            tracing::info!(keep, deleted = ?deleted, "retention: deleted {} old backup(s)", deleted.len());
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!(%error, "retention failed; the new backup IS stored, but old backups were not all removed");
            ExitCode::from(EXIT_RETENTION)
        }
    }
}

/// With `RETENTION_MODE=lifecycle` the tool deletes nothing, so it checks that a
/// Lifecycle rule does (spec §7.1). Never fails the backup.
async fn check_lifecycle(store: &S3Store, prefix: &Prefix) {
    let rules = match store.lifecycle_rules().await {
        Ok(rules) => rules.unwrap_or_default(),
        Err(error) => {
            tracing::warn!(
                %error,
                "cannot read the bucket's Lifecycle configuration, so retention is unverified; \
                 grant s3:GetLifecycleConfiguration"
            );
            return;
        }
    };

    let coverage = lifecycle_coverage(&rules, prefix);
    if let Some(days) = coverage.expiration_days {
        tracing::info!(days, prefix = %prefix.list_prefix(), "retention: an S3 Lifecycle rule expires backups");
    } else {
        tracing::warn!(
            prefix = %prefix.list_prefix(),
            "retention: no enabled S3 Lifecycle rule expires objects under this prefix, so old \
             backups are never removed; add an Expiration rule or set RETENTION_MODE=count"
        );
    }
    if !coverage.aborts_incomplete_uploads {
        tracing::info!(
            "no AbortIncompleteMultipartUpload Lifecycle rule covers the prefix; parts of an \
             upload whose abort failed (e.g. after a crash) would stay until removed by hand"
        );
    }
}

/// Object metadata (spec §4.3). Database names only on request: they can be sensitive.
fn metadata(config: &Config, encrypted: bool) -> Vec<(String, String)> {
    let mut metadata = vec![
        ("format".to_owned(), "2".to_owned()),
        (
            "tool-version".to_owned(),
            env!("CARGO_PKG_VERSION").to_owned(),
        ),
        ("compression".to_owned(), "zstd".to_owned()),
        (
            "encryption".to_owned(),
            if encrypted { "age" } else { "none" }.to_owned(),
        ),
    ];
    if config.metadata_databases {
        let databases = match &config.db.databases {
            Databases::All => "*".to_owned(),
            Databases::List(names) => names.join(","),
        };
        metadata.push(("databases".to_owned(), databases));
    }
    metadata
}

/// Logged on every run (spec §6.3, §6.4).
fn warn_about_weak_settings(config: &Config, encrypted: bool) {
    match config.db.tls {
        Tls::Disabled => {
            tracing::warn!("DB_TLS=disabled: the database connection is not encrypted");
        }
        Tls::Required => {
            tracing::warn!("DB_TLS=required: the database certificate is not verified");
        }
        Tls::Verify { .. } => {}
    }
    if config
        .s3
        .endpoint
        .as_deref()
        .is_some_and(|e| e.starts_with("http://"))
    {
        tracing::warn!("S3_ENDPOINT uses plain http: uploads are not encrypted in transit");
    }
    if !encrypted {
        tracing::info!(
            "client-side encryption is off (ENCRYPTION=none); only S3 server-side encryption applies"
        );
    }
}

/// Resolves with the signal name on SIGINT or SIGTERM.
async fn shutdown_signal() -> &'static str {
    use tokio::signal::unix::{SignalKind, signal};

    let (Ok(mut interrupt), Ok(mut terminate)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        tracing::warn!(
            "cannot install signal handlers; SIGINT and SIGTERM will not abort the upload cleanly"
        );
        return std::future::pending().await;
    };
    tokio::select! {
        _ = interrupt.recv() => "SIGINT",
        _ = terminate.recv() => "SIGTERM",
    }
}
