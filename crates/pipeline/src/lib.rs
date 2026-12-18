//! The backup pipeline of mariadb-backup-aws: the `mariadb-dump` child process, the
//! zstd (and optional age) stream, the multipart uploader and the commit protocol that
//! completes an upload only after a successful dump (spec §5).

mod backup;
pub mod check;
mod encode;
pub mod restore;
pub mod retention;
pub mod s3;
pub mod store;

pub use backup::{Backup, BackupError, DumpCommand, Summary, run};
pub use encode::{EncodeStats, MAX_PARTS, parse_recipients};

#[cfg(test)]
mod tests;
