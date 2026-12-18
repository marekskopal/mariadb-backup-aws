//! Pure logic of mariadb-backup-aws, free of I/O: configuration parsing and validation,
//! option-file escaping, `mariadb-dump` argument building, object key naming and
//! retention selection (spec §9).
//!
//! Everything here is deterministic and unit-testable without a database or S3.

pub mod config;
pub mod dump;
pub mod naming;
pub mod retention;
pub mod schedule;
pub mod values;
