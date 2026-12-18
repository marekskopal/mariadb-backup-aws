//! The `backup` command: build the dump command, the object key and the store from the
//! configuration, run the pipeline, and map the outcome to an exit code (spec §8.2).

use std::process::ExitCode;
use std::sync::Arc;

use jiff::Timestamp;
use mariadb_backup_aws_core::config::Config;
use mariadb_backup_aws_core::dump::{self, ConnectionSettings, Databases, Tls};
use mariadb_backup_aws_core::naming;
use mariadb_backup_aws_pipeline::s3::S3Store;
use mariadb_backup_aws_pipeline::{Backup, BackupError, DumpCommand};

use crate::settings::Loaded;

/// Exit codes (spec §8.2).
pub const EXIT_INTERNAL: u8 = 1;
pub const EXIT_CONFIG: u8 = 2;
pub const EXIT_DUMP: u8 = 3;
pub const EXIT_UPLOAD: u8 = 4;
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
    let Loaded {
        config,
        password,
        recipients,
    } = loaded;
    warn_about_weak_settings(&config, recipients.is_some());

    let recipients = match recipients
        .as_deref()
        .map(mariadb_backup_aws_pipeline::parse_recipients)
        .transpose()
    {
        Ok(recipients) => recipients.unwrap_or_default(),
        Err(error) => {
            tracing::error!("{error}");
            return ExitCode::from(EXIT_CONFIG);
        }
    };

    let option_file = match dump::option_file(&ConnectionSettings {
        endpoint: &config.db.endpoint,
        user: &config.db.user,
        password: &password,
        tls: &config.db.tls,
    }) {
        Ok(option_file) => option_file,
        Err(error) => {
            tracing::error!("{error}");
            return ExitCode::from(EXIT_CONFIG);
        }
    };

    let mut random = [0_u8; 4];
    if let Err(error) = getrandom::fill(&mut random) {
        tracing::error!(%error, "cannot read random bytes for the object key");
        return ExitCode::from(EXIT_INTERNAL);
    }
    let encrypted = !recipients.is_empty();
    let key = naming::object_key(&config.s3.prefix, Timestamp::now(), random, encrypted);

    let request = Backup {
        dump: DumpCommand {
            program: "mariadb-dump".into(),
            args: dump::dump_args(&config.db.extra_dump_options, &config.db.databases),
            option_file,
            path: std::env::var_os("PATH"),
        },
        recipients,
        compression_level: i32::from(config.compression_level),
        key,
        metadata: metadata(&config, encrypted),
        part_size: usize::try_from(config.part_size).unwrap_or(usize::MAX),
        concurrency: usize::from(config.upload_concurrency.get()),
        timeout: config.backup_timeout,
    };

    tracing::info!(key = %request.key, bucket = %config.s3.bucket, encrypted, "backup started");
    let started = std::time::Instant::now();
    let store = Arc::new(S3Store::new(&config.s3).await);

    match mariadb_backup_aws_pipeline::run(store, request, shutdown_signal()).await {
        Ok(summary) => {
            let stats = summary.stats;
            tracing::info!(
                key = %summary.key,
                dump_bytes = stats.bytes_in,
                stored_bytes = stats.bytes_out,
                parts = stats.parts,
                seconds = started.elapsed().as_secs(),
                "backup completed"
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            tracing::error!("{error}; nothing was stored");
            ExitCode::from(match error {
                BackupError::Dump(_) => EXIT_DUMP,
                BackupError::Upload(_) => EXIT_UPLOAD,
                BackupError::Timeout(_) => EXIT_TIMEOUT,
                BackupError::Interrupted("SIGINT") => EXIT_SIGINT,
                BackupError::Interrupted(_) => EXIT_SIGTERM,
                BackupError::Internal(_) => EXIT_INTERNAL,
            })
        }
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
