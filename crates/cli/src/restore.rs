//! `restore`: download a backup and write the SQL dump. Runs on an operator's machine:
//! it needs `s3:GetObject`, which the backup host lacks, and, for encrypted backups, the
//! private key, which must never be on the backup host.

use std::fs::OpenOptions;
use std::io::{IsTerminal, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::str::FromStr;

use mariadb_backup_aws_core::config::StorageConfig;
use mariadb_backup_aws_core::naming::parse_object_key;
use mariadb_backup_aws_pipeline::restore::{RestoreError, decode};
use mariadb_backup_aws_pipeline::s3::S3Store;
use mariadb_backup_aws_pipeline::store::ObjectStore as _;
use secrecy::{ExposeSecret, SecretString};

use crate::backup::{EXIT_CONFIG, EXIT_DECODE, EXIT_INTERNAL, EXIT_UPLOAD, runtime};

pub fn run(storage: &StorageConfig, key: &str, identity: Option<&Path>, output: &str) -> ExitCode {
    let identities = match identity.map(read_identities).transpose() {
        Ok(identities) => identities.unwrap_or_default(),
        Err(error) => {
            eprintln!("error: {error}");
            return ExitCode::from(EXIT_CONFIG);
        }
    };

    let (writer, file): (Box<dyn Write + Send>, Option<PathBuf>) = if output == "-" {
        if std::io::stdout().is_terminal() {
            eprintln!(
                "error: refusing to write a database dump to the terminal; use -o FILE or a pipe"
            );
            return ExitCode::from(EXIT_CONFIG);
        }
        (Box::new(std::io::stdout()), None)
    } else {
        let path = PathBuf::from(output);
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => (Box::new(std::io::BufWriter::new(file)), Some(path)),
            Err(error) => {
                eprintln!(
                    "error: cannot create {output} (an existing file is never overwritten): {error}"
                );
                return ExitCode::from(EXIT_CONFIG);
            }
        }
    };

    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(code) => return code,
    };
    let code = runtime.block_on(async {
        let store = S3Store::new(&storage.s3).await;
        let key = match resolve(&store, storage, key).await {
            Ok(key) => key,
            Err(error) => {
                eprintln!("error: {error}");
                return EXIT_UPLOAD;
            }
        };
        let body = match store.download(&key).await {
            Ok(body) => body,
            Err(error) => {
                eprintln!("error: cannot download {key}: {error}");
                return EXIT_UPLOAD;
            }
        };
        match decode(body, identities, writer).await {
            Ok(bytes) => {
                eprintln!("restored {key}: {bytes} bytes of SQL");
                0
            }
            Err(error) => {
                eprintln!("error: {error}");
                match error {
                    RestoreError::Download(_) => EXIT_UPLOAD,
                    RestoreError::Decode(_) => EXIT_DECODE,
                    RestoreError::Output(_) => EXIT_INTERNAL,
                }
            }
        }
    });

    if code != 0
        && let Some(path) = file
    {
        // Never leave a partial dump that looks like a complete one.
        let _ = std::fs::remove_file(path);
    }
    ExitCode::from(code)
}

/// `latest` is the newest v2 backup under the prefix; anything else is taken as a key.
async fn resolve(store: &S3Store, storage: &StorageConfig, key: &str) -> Result<String, String> {
    if key != "latest" {
        return Ok(key.to_owned());
    }
    let prefix = &storage.s3.prefix;
    let keys = store
        .list_keys(&prefix.list_prefix())
        .await
        .map_err(|error| {
            format!(
                "cannot list s3://{}/{}: {error}",
                storage.s3.bucket,
                prefix.list_prefix()
            )
        })?;
    keys.into_iter()
        .filter_map(|key| parse_object_key(prefix, &key).map(|parsed| (parsed.taken_at, key)))
        .max()
        .map(|(_, key)| key)
        .ok_or_else(|| {
            format!(
                "no backups under s3://{}/{}",
                storage.s3.bucket,
                prefix.list_prefix()
            )
        })
}

/// Reads post-quantum identities (`AGE-SECRET-KEY-PQ-1…`) from an age identity file, as
/// written by `keygen` or `age-keygen -pq`.
fn read_identities(path: &Path) -> Result<Vec<age::pq::Identity>, String> {
    let content = SecretString::from(
        std::fs::read_to_string(path)
            .map_err(|error| format!("cannot read {}: {error}", path.display()))?,
    );
    let identities = content
        .expose_secret()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            age::pq::Identity::from_str(line).map_err(|error| {
                format!(
                    "{}: not a post-quantum age identity: {error}",
                    path.display()
                )
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if identities.is_empty() {
        return Err(format!("{} contains no identity", path.display()));
    }
    Ok(identities)
}
