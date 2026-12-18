//! `list`: the v2 backups under the prefix, oldest first.

use std::process::ExitCode;

use mariadb_backup_aws_core::config::StorageConfig;
use mariadb_backup_aws_core::naming::parse_object_key;
use mariadb_backup_aws_pipeline::s3::S3Store;

use crate::backup::{EXIT_UPLOAD, runtime};

pub fn run(storage: &StorageConfig) -> ExitCode {
    let runtime = match runtime() {
        Ok(runtime) => runtime,
        Err(code) => return code,
    };
    runtime.block_on(async {
        let store = S3Store::new(&storage.s3).await;
        let objects = match store.list_objects(&storage.s3.prefix.list_prefix()).await {
            Ok(objects) => objects,
            Err(error) => {
                eprintln!(
                    "error: cannot list s3://{}/{}: {error}",
                    storage.s3.bucket,
                    storage.s3.prefix.list_prefix()
                );
                return ExitCode::from(EXIT_UPLOAD);
            }
        };

        let total_objects = objects.len();
        let mut backups: Vec<_> = objects
            .into_iter()
            .filter_map(|(key, size)| {
                parse_object_key(&storage.s3.prefix, &key).map(|parsed| (parsed, size, key))
            })
            .collect();
        backups.sort_by(|a, b| (a.0.taken_at, &a.2).cmp(&(b.0.taken_at, &b.2)));

        for (parsed, size, key) in &backups {
            println!(
                "{}  {:>10}  {:<4}  {key}",
                parsed.taken_at,
                human(*size),
                if parsed.encrypted { "age" } else { "-" },
            );
        }
        let total: i64 = backups
            .iter()
            .map(|(_, size, _)| *size)
            .fold(0, i64::saturating_add);
        eprintln!(
            "{} backup(s), {} in total; {} other object(s) under the prefix not shown",
            backups.len(),
            human(total),
            total_objects.saturating_sub(backups.len()),
        );
        ExitCode::SUCCESS
    })
}

/// Bytes in binary units with one decimal.
fn human(bytes: i64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    #[allow(clippy::cast_precision_loss, reason = "a display value")]
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len().saturating_sub(1) {
        value /= 1024.0;
        unit = unit.saturating_add(1);
    }
    format!("{value:.1} {}", UNITS.get(unit).copied().unwrap_or("B"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn human_sizes() {
        assert_eq!(super::human(512), "512.0 B");
        assert_eq!(super::human(16 << 20), "16.0 MiB");
        assert_eq!(super::human(1_610_612_736), "1.5 GiB");
    }
}
