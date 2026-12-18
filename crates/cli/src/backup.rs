//! `backup` (one run) and `run` (on a schedule): build the dump command, the object key
//! and the store from the configuration, run the pipeline, apply retention, send
//! heartbeats, and map the outcome to an exit code (spec §8.2).

use std::num::NonZeroU32;
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use jiff::Timestamp;
use mariadb_backup_aws_core::config::{Config, Retention};
use mariadb_backup_aws_core::dump::{self, ConnectionSettings, Databases, Tls};
use mariadb_backup_aws_core::naming::{self, Prefix};
use mariadb_backup_aws_core::retention::{LifecycleCoverage, lifecycle_coverage};
use mariadb_backup_aws_pipeline::s3::S3Store;
use mariadb_backup_aws_pipeline::{Backup, BackupError, DumpCommand};

use crate::heartbeat::{Heartbeat, Ping};
use crate::settings::Loaded;
use crate::shutdown::Shutdown;

/// Exit codes (spec §8.2).
pub const EXIT_INTERNAL: u8 = 1;
pub const EXIT_CONFIG: u8 = 2;
pub const EXIT_DUMP: u8 = 3;
pub const EXIT_UPLOAD: u8 = 4;
pub const EXIT_RETENTION: u8 = 5;
pub const EXIT_TIMEOUT: u8 = 6;
pub const EXIT_DECODE: u8 = 7;
pub const EXIT_SIGINT: u8 = 130;
pub const EXIT_SIGTERM: u8 = 143;

/// The async runtime: two workers, as the work is I/O-bound and the encoder has its own
/// thread.
pub fn runtime() -> Result<tokio::runtime::Runtime, ExitCode> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|error| {
            eprintln!("error: cannot start the async runtime: {error}");
            ExitCode::from(EXIT_INTERNAL)
        })
}

/// What stays the same across scheduled runs.
struct Context {
    store: Arc<S3Store>,
    heartbeat: Option<Heartbeat>,
}

impl Context {
    async fn new(config: &Config) -> Self {
        let heartbeat = config.heartbeat_url.as_deref().and_then(|url| {
            Heartbeat::new(url)
                .inspect_err(|error| tracing::error!(%error, "heartbeat disabled"))
                .ok()
        });
        Self {
            store: Arc::new(S3Store::new(&config.s3).await),
            heartbeat,
        }
    }
}

/// `backup`: one run.
pub fn run_once(loaded: &Loaded) -> ExitCode {
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(code) => return code,
    };
    ExitCode::from(runtime.block_on(async {
        let shutdown = Shutdown::listen();
        let context = Context::new(&loaded.config).await;
        backup_once(loaded, &context, shutdown).await
    }))
}

/// `run`: back up on `BACKUP_SCHEDULE` until SIGINT/SIGTERM. Runs never overlap: the
/// next run is computed after the previous one finished, so a run that overran a slot
/// skips it instead of queueing.
pub fn run_scheduled(loaded: &Loaded, run_on_start: bool) -> ExitCode {
    let Some(schedule) = loaded.config.schedule.clone() else {
        tracing::error!("`run` needs BACKUP_SCHEDULE (or --schedule), e.g. `0 1 * * *`");
        return ExitCode::from(EXIT_CONFIG);
    };
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(code) => return code,
    };

    ExitCode::from(runtime.block_on(async {
        let shutdown = Shutdown::listen();
        let context = Context::new(&loaded.config).await;
        tracing::info!(schedule = schedule.as_str(), "scheduler started (UTC)");

        if run_on_start {
            let code = backup_once(loaded, &context, shutdown.clone()).await;
            if matches!(code, EXIT_SIGINT | EXIT_SIGTERM) {
                return code;
            }
        }
        loop {
            let Some(next) = schedule.next_after(Timestamp::now()) else {
                tracing::error!(schedule = schedule.as_str(), "the schedule has no next run");
                return EXIT_CONFIG;
            };
            tracing::info!(%next, "next backup");
            tokio::select! {
                () = sleep_until(next) => {}
                signal = shutdown.clone().requested() => {
                    tracing::info!(signal, "stopping");
                    return 0;
                }
            }
            let code = backup_once(loaded, &context, shutdown.clone()).await;
            if matches!(code, EXIT_SIGINT | EXIT_SIGTERM) {
                return code;
            }
        }
    }))
}

/// Sleeps until the wall clock reaches `until`, re-checking at least every minute so a
/// suspended host or a clock change does not delay a run by the full interval.
async fn sleep_until(until: Timestamp) {
    loop {
        let remaining = until.duration_since(Timestamp::now());
        if remaining.is_negative() || remaining.is_zero() {
            return;
        }
        let remaining = Duration::try_from(remaining).unwrap_or(Duration::from_mins(1));
        tokio::time::sleep(remaining.min(Duration::from_mins(1))).await;
    }
}

/// One backup with heartbeats around it; returns the exit code.
async fn backup_once(loaded: &Loaded, context: &Context, shutdown: Shutdown) -> u8 {
    if let Some(heartbeat) = &context.heartbeat {
        heartbeat.ping(Ping::Start).await;
    }
    let code = attempt(loaded, context, shutdown).await;
    if let Some(heartbeat) = &context.heartbeat {
        heartbeat
            .ping(if code == 0 {
                Ping::Success
            } else {
                Ping::Failure
            })
            .await;
    }
    code
}

async fn attempt(loaded: &Loaded, context: &Context, shutdown: Shutdown) -> u8 {
    let config = &loaded.config;
    let request = match prepare(loaded) {
        Ok(request) => request,
        Err(code) => return code,
    };

    tracing::info!(key = %request.key, bucket = %config.s3.bucket, encrypted = !request.recipients.is_empty(), "backup started");
    let started = std::time::Instant::now();
    if config.retention == Retention::Lifecycle {
        log_lifecycle(
            lifecycle_report(&context.store, &config.s3.prefix).await,
            &config.s3.prefix,
        );
    }

    let summary = match mariadb_backup_aws_pipeline::run(
        Arc::clone(&context.store),
        request,
        shutdown.requested(),
    )
    .await
    {
        Ok(summary) => summary,
        Err(error) => {
            tracing::error!("{error}; nothing was stored");
            return match error {
                BackupError::Dump(_) => EXIT_DUMP,
                BackupError::Upload(_) => EXIT_UPLOAD,
                BackupError::Timeout(_) => EXIT_TIMEOUT,
                BackupError::Interrupted("SIGINT") => EXIT_SIGINT,
                BackupError::Interrupted(_) => EXIT_SIGTERM,
                BackupError::Internal(_) => EXIT_INTERNAL,
            };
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
        Retention::Count(keep) => {
            prune(&context.store, &config.s3.prefix, keep, &summary.key).await
        }
        Retention::Lifecycle => 0,
    }
}

/// Builds the pipeline request; on failure, logs why and returns the exit code.
fn prepare(loaded: &Loaded) -> Result<Backup, u8> {
    let config = &loaded.config;
    if let Err(error) = crate::hardening::refuse_root(config.allow_root) {
        tracing::error!("{error}");
        return Err(EXIT_CONFIG);
    }
    warn_about_weak_settings(config, loaded.recipients.is_some());

    let recipients = loaded
        .recipients
        .as_deref()
        .map(mariadb_backup_aws_pipeline::parse_recipients)
        .transpose()
        .map_err(|error| {
            tracing::error!("{error}");
            EXIT_CONFIG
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
        EXIT_CONFIG
    })?;

    let mut random = [0_u8; 4];
    getrandom::fill(&mut random).map_err(|error| {
        tracing::error!(%error, "cannot read random bytes for the object key");
        EXIT_INTERNAL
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

/// Count-based retention after a stored backup. A failure returns 5: the new backup
/// is stored, but old ones may remain.
async fn prune(store: &S3Store, prefix: &Prefix, keep: NonZeroU32, just_uploaded: &str) -> u8 {
    match mariadb_backup_aws_pipeline::retention::apply(store, prefix, keep, just_uploaded).await {
        Ok(deleted) => {
            tracing::info!(keep, deleted = ?deleted, "retention: deleted {} old backup(s)", deleted.len());
            0
        }
        Err(error) => {
            tracing::error!(%error, "retention failed; the new backup IS stored, but old backups were not all removed");
            EXIT_RETENTION
        }
    }
}

/// What the bucket's Lifecycle rules do for the prefix.
pub async fn lifecycle_report(
    store: &S3Store,
    prefix: &Prefix,
) -> Result<LifecycleCoverage, String> {
    store
        .lifecycle_rules()
        .await
        .map(|rules| lifecycle_coverage(&rules.unwrap_or_default(), prefix))
        .map_err(|error| error.to_string())
}

/// With `RETENTION_MODE=lifecycle` the tool deletes nothing, so it checks that a
/// Lifecycle rule does (spec §7.1). Never fails the backup.
fn log_lifecycle(report: Result<LifecycleCoverage, String>, prefix: &Prefix) {
    let coverage = match report {
        Ok(coverage) => coverage,
        Err(error) => {
            tracing::warn!(
                %error,
                "cannot read the bucket's Lifecycle configuration, so retention is unverified; \
                 grant s3:GetLifecycleConfiguration"
            );
            return;
        }
    };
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
