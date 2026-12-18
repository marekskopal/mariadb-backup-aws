# MariaDB Backup to AWS S3

[![CI](https://github.com/marekskopal/mariadb-backup-aws/actions/workflows/ci.yml/badge.svg)](https://github.com/marekskopal/mariadb-backup-aws/actions/workflows/ci.yml)
[![Fuzz](https://github.com/marekskopal/mariadb-backup-aws/actions/workflows/fuzz.yml/badge.svg)](https://github.com/marekskopal/mariadb-backup-aws/actions/workflows/fuzz.yml)
[![Docker Pulls](https://img.shields.io/docker/pulls/marekskopal/mariadb-backup-aws.svg)](https://hub.docker.com/r/marekskopal/mariadb-backup-aws)
[![License](https://img.shields.io/github/license/marekskopal/mariadb-backup-aws.svg)](LICENSE)

> [!NOTE]
> This is **v2**, a rewrite in Rust (design and threat model: [docs/v2/SPEC.md](docs/v2/SPEC.md)). It is in release-candidate testing; until `v2.0.0` is tagged, v1 remains the supported version: the [`1.x` branch](https://github.com/marekskopal/mariadb-backup-aws/tree/1.x) and the `1` Docker tag. Coming from v1? Read [MIGRATION.md](MIGRATION.md).

Streams MariaDB dumps to AWS S3 (or an S3-compatible server), compressed and optionally encrypted to a post-quantum key, without ever writing the dump to local disk.

## Why it is safe to rely on

- **A failed dump never becomes a backup.** The dump is streamed into an S3 multipart upload, and the upload is completed only after `mariadb-dump` exited successfully with output. A failed dump, failed upload, timeout or signal aborts it, so no object exists unless the dump fully succeeded.
- **Stolen credentials cannot read or delete backups.** The recommended IAM policy grants no `s3:GetObject` and no `s3:DeleteObject`; S3 Lifecycle rules expire old backups, and optional Object Lock makes them immutable.
- **A leaked bucket exposes nothing** with `ENCRYPTION=age`: backups are encrypted on the host to a post-quantum public key (ML-KEM-768 + X25519). The private key never needs to be where backups are made.
- **Secrets stay out of sight.** No secret is accepted as a command-line flag or in the config file. The database password reaches `mariadb-dump` through its stdin, never through the command line or a file. The process cannot dump core, and its child gets no environment except `PATH`.
- **Nothing is overwritten.** Every upload is conditional (`If-None-Match: *`) and its parts carry SHA-256 checksums.
- **A small, verifiable image.** Built `FROM scratch`: the static binary, `mariadb-dump` and six libraries, no shell or package manager, non-root (UID 65532), about 36 MB. Releases are signed with cosign and ship an SBOM and build provenance.
- **Low resource use.** Memory is bounded regardless of database size: a 500 MB dump, encrypted, fits under a 40 MiB container limit. CI enforces a 96 MiB budget.

## Quick start (Docker Compose)

1. Generate an encryption key pair and keep the private key offline:

   ```bash
   docker run --rm marekskopal/mariadb-backup-aws:2 keygen > backup-key.txt   # the private key: store it safely
   grep 'public key' backup-key.txt | cut -d' ' -f4 > secrets/age_recipients.txt
   ```

2. Create a database user for backups:

   ```sql
   CREATE USER 'backup'@'%' IDENTIFIED BY '…';
   GRANT SELECT, SHOW VIEW, TRIGGER, EVENT, LOCK TABLES, SHOW CREATE ROUTINE ON *.* TO 'backup'@'%';
   ```

3. Set up the bucket ([AWS setup](#aws-setup)), then copy [docker-compose.example.yml](docker-compose.example.yml), fill it in, and put the password in `secrets/db_password`. The container runs as UID 65532, so the secret files must be readable by it.

4. Check everything, then start:

   ```bash
   docker compose -f docker-compose.example.yml run --rm mariadb-backup-aws config check
   docker compose -f docker-compose.example.yml up -d
   ```

The container backs up daily at 01:00 UTC. To use an external scheduler instead (Kubernetes `CronJob`, ECS scheduled task, systemd timer, cron), run the `backup` command.

## Commands

```
mariadb-backup-aws backup                      one backup, then exit
mariadb-backup-aws run [--run-on-start]        back up on BACKUP_SCHEDULE until SIGTERM (the image's default)
mariadb-backup-aws list                        backups under the prefix: time, size, encryption
mariadb-backup-aws restore <key|latest> [--identity FILE] [-o FILE]
mariadb-backup-aws keygen [-o FILE]            a post-quantum age key pair
mariadb-backup-aws config check [--offline]    validate the configuration, then test the database login,
                                               the bucket and the upload permissions
```

Objects are stored as `{S3_PREFIX}/{YYYY-MM-DD}/{YYYY-MM-DDTHH-MM-SSZ}_{random}.sql.zst[.age]`, in UTC.

## Configuration

Every setting is an environment variable; some also have a flag. Precedence: flag > environment > config file (`--config FILE` or `CONFIG_FILE`; TOML, the same names in lower case, e.g. `db_host = "db"`) > default. Configuration errors exit with code 2 and name the setting.

| Environment | Flag | Default | Notes |
|---|---|---|---|
| `DB_HOST` / `DB_SOCKET` | `--db-host` / `--db-socket` | required (one of them) | |
| `DB_PORT` | `--db-port` | `3306` | |
| `DB_USER` | `--db-user` | required | |
| `DB_PASSWORD_FILE` / `DB_PASSWORD` | — | required (one of them) | Prefer the file (Docker/Kubernetes secrets); one trailing newline is removed |
| `DB_DATABASES` | `--db-databases` | all databases | Comma-separated |
| `DB_DUMP_OPTIONS` | `--db-dump-options` | — | Extra `mariadb-dump` options from an allowlist, as `--name` or `--name=value` |
| `DB_TLS` | `--db-tls` | `verify` | `verify`, `required` (not verified) or `disabled` |
| `DB_TLS_CA` | `--db-tls-ca` | — | CA file for `verify`; MariaDB ≥ 11.4 servers verify without one |
| `S3_BUCKET` | `--s3-bucket` | required | |
| `S3_PREFIX` | `--s3-prefix` | `backup` | |
| `AWS_REGION` | `--aws-region` | from the AWS chain | |
| `S3_ENDPOINT` | `--s3-endpoint` | AWS | An S3-compatible server (MinIO, Ceph, R2); https only… |
| `S3_ALLOW_INSECURE_ENDPOINT` | | `false` | …unless this is `true` (local testing only) |
| `S3_EXPECTED_BUCKET_OWNER` | | — | 12-digit AWS account ID; recommended on AWS |
| `S3_SSE` / `S3_SSE_KMS_KEY_ID` | | `AES256` | `AES256` or `aws:kms` with a key |
| `S3_OBJECT_LOCK_MODE` / `S3_OBJECT_LOCK_DAYS` | | off | `GOVERNANCE` or `COMPLIANCE`, and the retention in days |
| `ENCRYPTION` | `--encryption` | `none` | `none` or `age` |
| `AGE_RECIPIENTS` / `AGE_RECIPIENTS_FILE` | `--age-recipient` | — | Post-quantum public keys (`age1pq1…`); required with `ENCRYPTION=age`, rejected without it |
| `COMPRESSION_LEVEL` | | `3` | zstd, 1–19 |
| `PART_SIZE` / `UPLOAD_CONCURRENCY` | | `16MiB` / `2` | Memory is about `PART_SIZE × (UPLOAD_CONCURRENCY + 2)` |
| `RETENTION_MODE` / `RETENTION_COUNT` | | `lifecycle` / — | See [Retention](#retention) |
| `BACKUP_SCHEDULE` | `--schedule` | `0 1 * * *` in the image | 5-field cron in UTC, or `@daily`, `@hourly`, … |
| `BACKUP_TIMEOUT` | | `6h` | Units `s`, `m`, `h`, `d` |
| `BACKUP_METADATA_DATABASES` | | `false` | Store the database names in object metadata |
| `HEARTBEAT_URL` | | — | healthchecks.io-style: `/start`, success, `/fail` |
| `LOG_FORMAT` / `LOG_LEVEL` | `--log-format` | `text` / `info` | `json` for log shippers |
| `ALLOW_ROOT` | | `false` | `backup` and `run` refuse to run as root otherwise |

AWS credentials come from the standard AWS chain: an IAM role (EC2 instance profile, ECS task role, EKS) is best, then `AWS_PROFILE`, then `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY`.

## Encryption

`ENCRYPTION=age` encrypts every backup on the host to one or more [age](https://age-encryption.org) public keys before upload, on top of S3 server-side encryption. Only post-quantum hybrid keys (`age1pq1…`) are accepted: backups are long-lived, which is what a "harvest now, decrypt later" attacker collects, and classic X25519 encryption is being phased out by the age library.

- `mariadb-backup-aws keygen` (or `age-keygen -pq`) creates a key pair. Configure the public key; keep the private key **offline and in two places**. Without it, no encrypted backup can be restored.
- Several recipients are allowed, e.g. an operations key and a break-glass key kept in a safe.
- Encrypted backups decrypt with this tool's `restore`, age ≥ 1.3 or rage ≥ 0.13.

## Retention

- **`RETENTION_MODE=lifecycle`** (default): S3 deletes old backups, so the backup credentials need no delete permission. Add the rule in [docs/aws/lifecycle.json](docs/aws/lifecycle.json). Before every backup the tool checks that such a rule covers the prefix and warns if not. Watch the heartbeat: an age-based rule keeps expiring old backups even if new ones stop arriving.
- **`RETENTION_MODE=count`**, `RETENTION_COUNT=N`: after each successful backup the tool deletes all but the newest N. Only backups it wrote are ever deleted (never v1 `.sql.gz` files or unrelated objects, never the backup just made). A failed delete exits with 5; the new backup is stored. Needs `s3:DeleteObject`.
- **Object Lock** (`S3_OBJECT_LOCK_MODE`, `S3_OBJECT_LOCK_DAYS`; the bucket must be created with Object Lock): backups cannot be deleted early, not even with the bucket owner's credentials in `COMPLIANCE` mode. Such buckets are versioned, so a delete only hides an object; the rule's `NoncurrentVersionExpiration` removes the data once the lock expires.

## AWS setup

Templates in [docs/aws/](docs/aws/); replace `BUCKET` and `PREFIX`.

```bash
aws s3api create-bucket --bucket BUCKET --create-bucket-configuration LocationConstraint=eu-central-1
aws s3api put-public-access-block --bucket BUCKET --public-access-block-configuration \
  BlockPublicAcls=true,IgnorePublicAcls=true,BlockPublicPolicy=true,RestrictPublicBuckets=true
aws s3api put-bucket-lifecycle-configuration --bucket BUCKET --lifecycle-configuration file://docs/aws/lifecycle.json
```

| Who | Policy | Can |
|---|---|---|
| The backup host, `RETENTION_MODE=lifecycle` | [backup-policy.json](docs/aws/backup-policy.json) | upload, list the prefix, read the Lifecycle rules |
| The backup host, `RETENTION_MODE=count` | [backup-policy-count.json](docs/aws/backup-policy-count.json) | the above plus delete under the prefix |
| An operator restoring | [restore-policy.json](docs/aws/restore-policy.json) | list and download |

With `S3_SSE=aws:kms`, the backup host also needs `kms:GenerateDataKey` and `kms:Decrypt` on the key (S3 multipart uploads require both), and the restoring operator needs `kms:Decrypt`.

## Restore

On an operator machine with read access (not on the backup host):

```bash
mariadb-backup-aws list
mariadb-backup-aws restore latest --identity backup-key.txt -o dump.sql
mariadb --defaults-extra-file=admin.cnf < dump.sql
```

`restore` never overwrites a file, deletes its output if it fails, and refuses to write to a terminal. Exit code 7 means the backup cannot be decoded: a wrong or missing key, or corrupt data. Test restores regularly.

## Exit codes

| Code | Meaning |
|---|---|
| 0 | Success |
| 1 | Unexpected internal error |
| 2 | Configuration error (also: running as root without `ALLOW_ROOT`) |
| 3 | The dump failed; nothing was stored |
| 4 | Storage failed (upload, listing or download); nothing was stored |
| 5 | Retention failed; the new backup **is** stored |
| 6 | `BACKUP_TIMEOUT` reached; nothing was stored |
| 7 | `restore` cannot decode the backup |
| 130 / 143 | Stopped by SIGINT / SIGTERM; a running backup was aborted |

## Verifying a release

Images are signed keylessly by the release workflow; binaries come with checksums, cosign bundles and GitHub build attestations:

```bash
cosign verify marekskopal/mariadb-backup-aws:2 \
  --certificate-identity-regexp '^https://github.com/marekskopal/mariadb-backup-aws/\.github/workflows/release\.yml@refs/tags/v2\.' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
gh attestation verify mariadb-backup-aws-*-x86_64-linux-musl --repo marekskopal/mariadb-backup-aws
```

## Without Docker

Static Linux binaries (x86_64, aarch64) are attached to each release. They need `mariadb-dump` on `PATH`, ideally from MariaDB 11.4 or newer so that `DB_TLS=verify` works against servers without a CA.

## Development

See [CLAUDE.md](CLAUDE.md) for the commands (build, lint, unit and end-to-end tests, fuzzing) and [docs/v2/SPEC.md](docs/v2/SPEC.md) for the design.

## License

[MIT](LICENSE)
