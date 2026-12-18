//! Connectivity checks for `config check` (unless `--offline`): log in to the database,
//! reach the bucket, and prove the upload permissions without leaving anything behind.

use std::process::ExitCode;
use std::time::Duration;

use mariadb_backup_aws_core::config::Retention;
use mariadb_backup_aws_core::dump::{self, ConnectionSettings};
use mariadb_backup_aws_pipeline::DumpCommand;
use mariadb_backup_aws_pipeline::s3::S3Store;
use mariadb_backup_aws_pipeline::store::ObjectStore as _;

use crate::backup::{EXIT_CONFIG, EXIT_DUMP, EXIT_UPLOAD, lifecycle_report, runtime};
use crate::settings::Loaded;

const DATABASE_TIMEOUT: Duration = Duration::from_mins(1);

/// Runs every check and prints one line each; returns the first failure's exit code.
pub fn run(loaded: &Loaded) -> ExitCode {
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(code) => return code,
    };
    ExitCode::from(runtime.block_on(checks(loaded)))
}

async fn checks(loaded: &Loaded) -> u8 {
    let config = &loaded.config;
    let mut code = 0;
    let mut fail = |what: &str, error: &str, exit: u8| {
        println!("{what:<12} FAILED: {error}");
        if code == 0 {
            code = exit;
        }
    };

    if let Some(recipients) = &loaded.recipients {
        match mariadb_backup_aws_pipeline::parse_recipients(recipients) {
            Ok(_) => println!(
                "{:<12} ok: {} post-quantum recipient(s)",
                "keys",
                recipients.len()
            ),
            Err(error) => fail("keys", &error, EXIT_CONFIG),
        }
    }

    match dump::option_file(&ConnectionSettings {
        endpoint: &config.db.endpoint,
        user: &config.db.user,
        password: &loaded.password,
        tls: &config.db.tls,
    }) {
        Ok(option_file) => {
            let command = DumpCommand {
                program: "mariadb-dump".into(),
                args: dump::check_args(&config.db.databases),
                option_file,
                path: std::env::var_os("PATH"),
            };
            match mariadb_backup_aws_pipeline::check::check_database(command, DATABASE_TIMEOUT)
                .await
            {
                Ok(()) => println!(
                    "{:<12} ok: logged in and read the selected databases",
                    "database"
                ),
                Err(error) => fail("database", &error, EXIT_DUMP),
            }
        }
        Err(error) => fail("database", &error, EXIT_CONFIG),
    }

    let store = S3Store::new(&config.s3).await;
    match store.check_bucket().await {
        Ok(()) => println!(
            "{:<12} ok: bucket {} is reachable",
            "bucket", config.s3.bucket
        ),
        Err(error) => fail("bucket", &error.0, EXIT_UPLOAD),
    }
    let mut random = [0_u8; 4];
    let _ = getrandom::fill(&mut random);
    let probe = format!(
        "{}.config-check-{}",
        config.s3.prefix.list_prefix(),
        u32::from_be_bytes(random)
    );
    match store.check_upload(&probe).await {
        Ok(()) => println!("{:<12} ok: started and aborted a test upload", "upload"),
        Err(error) => fail("upload", &error.0, EXIT_UPLOAD),
    }

    match config.retention {
        Retention::Count(keep) => match store.list_keys(&config.s3.prefix.list_prefix()).await {
            Ok(keys) => println!(
                "{:<12} ok: keeps {keep}; {} object(s) under the prefix",
                "retention",
                keys.len()
            ),
            Err(error) => fail(
                "retention",
                &format!("cannot list the prefix: {}", error.0),
                EXIT_UPLOAD,
            ),
        },
        Retention::Lifecycle => match lifecycle_report(&store, &config.s3.prefix).await {
            Ok(coverage) => match coverage.expiration_days {
                Some(days) => println!(
                    "{:<12} ok: an S3 Lifecycle rule expires backups after {days} days",
                    "retention"
                ),
                None => println!(
                    "{:<12} WARNING: no S3 Lifecycle rule expires backups under the prefix",
                    "retention"
                ),
            },
            Err(error) => println!(
                "{:<12} WARNING: cannot read the Lifecycle rules: {error}",
                "retention"
            ),
        },
    }

    code
}
