# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [2.0.0-rc.1] - 2026-12-19

First release candidate of v2. v2.0.0 is a rewrite from scratch in Rust; see [docs/v2/SPEC.md](docs/v2/SPEC.md). v1 is
maintained on the `1.x` branch for security fixes only.

### Changed
- `main` now holds the v2 Rust workspace (M0 skeleton: commands defined, none implemented yet). The PHP implementation, its Composer package files and the PHP release workflow were removed from `main`
- The Docker image is built from the Rust binary on Alpine 3.25 with `mariadb-client`, runs as UID 65532, and has base images pinned by digest
- CI runs rustfmt, clippy (pedantic, no `unwrap`/`expect`/`panic`/indexing/unchecked arithmetic), the binary tests, cargo-deny and an image smoke test; actions are pinned by commit SHA

### Added
- `config check` validates the configuration from flags, environment and a TOML config file (in that order of precedence), reads `DB_PASSWORD_FILE` and `AGE_RECIPIENTS_FILE`, and prints a summary without secrets; configuration errors exit with code 2 and name the setting
- v1 environment variables (`AWS_BUCKET`, `AWS_ROOT_PATH`, `AWS_MAX_BACKUPS`, …) are rejected with a message naming their v2 replacement
- `DB_DUMP_OPTIONS` is checked against an allowlist of exact `mariadb-dump` option names
- Fuzz targets for every parser in the core crate, run in CI on change and nightly
- `backup`: streams `mariadb-dump` through zstd and optional age encryption into an S3 multipart upload, without touching local disk. The upload is completed only after the dump exits successfully with output; a failed dump, failed upload, timeout (exit 6) or SIGINT/SIGTERM aborts it, so nothing is stored. Objects are written with `If-None-Match: *`, SSE, SHA-256 part checksums and metadata
- Client-side encryption to post-quantum age recipients (`ENCRYPTION=age`, `AGE_RECIPIENTS=age1pq1…`)
- End-to-end suite against MariaDB 11.8 and MinIO, run in CI: backup and restore to identical data (plain and encrypted), multipart, failed dumps, a hostile password, no overwrite
- Retention: `RETENTION_MODE=lifecycle` (default) checks before each backup that an S3 Lifecycle rule expires objects under the prefix and warns if not; `RETENTION_MODE=count` keeps the newest `RETENTION_COUNT` v2 backups after a successful upload and never touches v1 backups or unrelated objects (exit 5 if a delete fails; the new backup is stored)
- Object Lock (`S3_OBJECT_LOCK_MODE`, `S3_OBJECT_LOCK_DAYS`) and SSE-KMS (`S3_SSE=aws:kms`), covered end to end
- `run [--run-on-start]`: backs up on `BACKUP_SCHEDULE` (5-field cron, UTC) until SIGINT/SIGTERM; the image's default command, daily at 01:00 UTC
- `restore <key|latest> [--identity FILE] [-o FILE]`: downloads, decrypts and decompresses a backup; never overwrites or leaves a partial file, refuses to write to a terminal (exit 7 for a wrong key or corrupt data)
- `list`: the backups under the prefix with time, size and encryption
- `keygen [-o FILE]`: a post-quantum age key pair in `age-keygen -pq` format
- `config check` now logs in to the database, reaches the bucket and starts and aborts a test upload (`--offline` to skip)
- `HEARTBEAT_URL`: healthchecks.io-style start, success and failure pings
- Process hardening: umask 077, no core dumps, not dumpable; `backup` and `run` refuse root unless `ALLOW_ROOT=true`
- The image is built `FROM scratch`: the binary, `mariadb-dump` with its six libraries, the CA bundle; no shell or package manager; 36 MB (from 85 MB); 0 known vulnerabilities. A trimmed package database and `cargo auditable` keep it fully scannable
- Release workflow: native x86_64 and arm64 binaries, a multi-arch image on Docker Hub and GHCR with SBOM and provenance, keyless cosign signatures for images and binaries, build attestations, and a GitHub release; it refuses tags whose CI did not pass
- CI runs the built image against MariaDB and MinIO under a 96 MiB memory limit, and fails on fixable HIGH/CRITICAL vulnerabilities
- README for v2, `MIGRATION.md`, IAM and Lifecycle templates in `docs/aws/`, and a hardened `docker-compose.example.yml`

### Removed
- `DB_CONNECT_TIMEOUT`: `mariadb-dump` has no connect timeout option; `BACKUP_TIMEOUT` bounds the whole run

## [1.0.2] - 2026-10-21

Maintenance release: PHP base image update and test tooling changes. No functional changes to the backup workflow.

### Changed
- Updated the Docker base image to php 8.5.12-cli-alpine
- Replaced `tomasvotruba/unused-public` with `shipmonk/dead-code-detector` for dead-code detection in static analysis
- End-to-end tests now use the `pgsty/minio` image (RELEASE.2026-08-04T00-00-00Z) as the S3-compatible stand-in

## [1.0.1] - 2026-09-10

Fixes a release-blocking fatal error in the console entrypoint: v0.3.1 and v1.0.0 could
not run at all. Anyone on either version should upgrade.

### Fixed
- **`bin/console` no longer fatals on every invocation.** The entrypoint called `Application::add()`, which symfony/console 8 removed in favour of `addCommand()`, so v0.3.1 and v1.0.0 (Composer package and Docker image alike) died with `PHP Fatal error: Call to undefined method Symfony\Component\Console\Application::add()` before any backup ran. No test executed the binary, so the suite stayed green.

### Added
- `tests/ConsoleEntrypointTest.php` runs the real `bin/console` in a subprocess, so an entrypoint incompatible with the installed symfony/console fails the build
- End-to-end test suite exercising the published binary against a live MariaDB and MinIO (an S3-compatible stand-in for AWS S3): asserts the uploaded object is restorable gzip containing the seeded data, that the reported key matches the stored object, that AES-256 encryption is applied, that rotation deletes only the oldest surplus backups, and that a failed dump uploads nothing at all
- `docker-compose.test.yml` and `.env.test`, a ready-made MariaDB + MinIO environment for that suite, used unchanged by CI
- `--aws-endpoint` / `AWS_ENDPOINT` for S3-compatible storage (MinIO, LocalStack, Ceph); a custom endpoint switches on path-style addressing
- CI job that runs the entrypoint from the built Docker image, and the same smoke test in the release workflow before the image is pushed

### Changed
- Updated Composer dependencies to their latest versions (aws/aws-sdk-php 3.394.11, symfony/console 8.1.6, PHPUnit 13.3.3, PHPStan 2.2.13, Slevomat Coding Standard 8.31.1)
- Updated Docker base images to their latest versions (composer 2.10.3, php 8.5.10-cli-alpine) and MinIO in the test environment to RELEASE.2025-09-07T16-13-09Z

## [1.0.0] - 2026-06-21

First stable release, hardening the backup workflow for production use.

### Added
- Consistent, complete dumps by default (`--single-transaction --routines --events --triggers`), with extra `mariadb-dump` options configurable via `--dump-options` / `DB_DUMP_OPTIONS`
- Database port support via `--port` / `DB_PORT` (default 3306)
- Multiple-database and all-databases support (comma-separated list, or all databases when none is given)
- S3 server-side encryption (AES-256) for uploaded backups
- Console progress output reporting the uploaded S3 key
- GitHub Actions CI (PHPStan, PHPCS, PHPUnit) and a release workflow publishing a multi-arch Docker image to Docker Hub
- Integration test running the real dump against a MariaDB service container

### Changed
- Database credentials are passed through a temporary `--defaults-extra-file` instead of the command line, so they no longer appear in the process list
- The temporary dump is created with `0600` permissions and always cleaned up, even on failure
- Backup rotation now paginates the S3 listing, so it is no longer capped at 1000 objects
- `maxBackups` must be at least 1 (validated on construction)
- Empty option/environment values are treated as missing
- Require PHP >= 8.4 and updated all dependencies to their latest versions
- Updated Dockerfile base images to latest versions (composer 2.10.1, php-extension-installer 2.11.12, php 8.5.7-cli-alpine)

### Fixed
- A failed `mariadb-dump` is no longer reported as success: the dump runs without a shell pipeline so its real exit code is checked, and an empty dump is rejected before upload (previously a failed dump could upload an empty backup and rotate out good ones)

## [0.3.1] - 2026-03-16

### Changed
- Updated Composer and Docker dependencies
- Added project guidance file (`CLAUDE.md`)

### Fixed
- Various bug fixes

## [0.2.0] - 2025-01-28

### Changed
- Updated Docker images
- Updated PHPUnit and PHPStan

## [0.1.0] - 2024-11-06

### Added
- Initial release: dump MariaDB databases and upload them to AWS S3 with automatic backup rotation
- Command options for configuration

### Fixed
- Cron file
- Backup deletion (rotation)

[Unreleased]: https://github.com/marekskopal/mariadb-backup-aws/compare/v1.0.2...HEAD
[1.0.2]: https://github.com/marekskopal/mariadb-backup-aws/compare/v1.0.1...v1.0.2
[1.0.1]: https://github.com/marekskopal/mariadb-backup-aws/compare/v1.0.0...v1.0.1
[1.0.0]: https://github.com/marekskopal/mariadb-backup-aws/compare/v0.3.1...v1.0.0
[0.3.1]: https://github.com/marekskopal/mariadb-backup-aws/compare/v0.2.0...v0.3.1
[0.2.0]: https://github.com/marekskopal/mariadb-backup-aws/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/marekskopal/mariadb-backup-aws/releases/tag/v0.1.0
