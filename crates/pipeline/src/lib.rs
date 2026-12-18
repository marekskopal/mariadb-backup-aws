//! The backup pipeline of mariadb-backup-aws: the `mariadb-dump` child process, the
//! zstd (and optional age) stream, the multipart uploader and the commit protocol that
//! completes an upload only after a successful dump (spec §5).
