# Migrating from v1 to v2

v2 is a rewrite in Rust with the same job: dump MariaDB, upload to S3, remove old backups. Settings were renamed, and v2 **refuses to start** with a v1 name set, saying what replaced it, so an upgrade cannot silently drop a setting.

## Before you switch

- **Pin v1 until you are ready.** The `latest` Docker tag will move to v2 with the final `v2.0.0` release. To stay on v1, use the `1` tag (`marekskopal/mariadb-backup-aws:1`); v1 receives security fixes on the `1.x` branch.
- **Your v1 backups stay readable.** v2 neither changes nor deletes them: count-based retention only ever touches objects with the v2 naming scheme. Restore a v1 backup as before: `gunzip < backup.sql.gz | mariadb …`. Remove them yourself, or with a Lifecycle rule, once you no longer need them.
- **Use a database server that supports TLS.** v2 verifies the server certificate by default (see below).

## Renamed and removed settings

| v1 | v2 |
|---|---|
| `AWS_ACCESS_KEY` | `AWS_ACCESS_KEY_ID` (better: an IAM role, which v2 picks up automatically) |
| `AWS_SECRET_ACCESS_KEY` | unchanged |
| `AWS_BUCKET` | `S3_BUCKET` |
| `AWS_ROOT_PATH` | `S3_PREFIX` (default `backup`, as before) |
| `AWS_ENDPOINT` | `S3_ENDPOINT` (https only; plain http needs `S3_ALLOW_INSECURE_ENDPOINT=true`) |
| `AWS_MAX_BACKUPS=30` | `RETENTION_MODE=count` + `RETENTION_COUNT=30`, or better an S3 Lifecycle rule (the default, `RETENTION_MODE=lifecycle`) |
| `DB_DATABASE` | `DB_DATABASES` |
| `DB_DUMP_OPTIONS` | unchanged, but only allowlisted options in the form `--name` or `--name=value` |
| `DB_HOST`, `DB_PORT`, `DB_USER` | unchanged |
| `DB_PASSWORD` | unchanged; `DB_PASSWORD_FILE` is preferred |
| `--password`, `--aws-access-key`, `--aws-secret` flags | removed: secrets are never accepted on the command line |
| The `mariaDbBackup:aws` console command | `mariadb-backup-aws backup` |

## Changed behaviour

| | v1 | v2 |
|---|---|---|
| Compression | gzip, `.sql.gz` | zstd (smaller, faster), `.sql.zst`; `.sql.zst.age` when encrypted |
| Object names | local time | UTC: `{prefix}/{YYYY-MM-DD}/{YYYY-MM-DDTHH-MM-SSZ}_{random}.sql.zst` |
| Local disk | the dump was written to a temp file | nothing is written; the dump is streamed to S3 |
| Single database | dumped without `CREATE DATABASE` | always `--databases`, so the dump contains `CREATE DATABASE` and `USE` |
| Database TLS | client default | verified (`DB_TLS=verify`). MariaDB ≥ 11.4 servers verify without a CA; for older servers set `DB_TLS_CA`, or `DB_TLS=disabled` if the connection never leaves a trusted network |
| Scheduling | supercronic + supervisord in the image, 01:00 | the image runs `mariadb-backup-aws run` with `BACKUP_SCHEDULE="0 1 * * *"`, now in **UTC** |
| Container user | root | UID 65532; `backup` and `run` refuse root unless `ALLOW_ROOT=true` |
| Logs | `/app/log/cron.log` in the container | stderr (`docker logs`); `LOG_FORMAT=json` for log shippers |
| Retention | the tool deleted beyond `AWS_MAX_BACKUPS` | by default an S3 Lifecycle rule; the tool deletes nothing and needs no delete permission |
| Encryption | S3 server-side (AES-256) | the same, plus optional client-side encryption to a post-quantum key (`ENCRYPTION=age`) |

## Step by step

1. **Retention.** Either add the Lifecycle rule from [docs/aws/lifecycle.json](docs/aws/lifecycle.json) (for 30 daily backups, `Days: 35`), or keep v1's behaviour with `RETENTION_MODE=count` and `RETENTION_COUNT=30`.
2. **IAM.** Narrow the backup credentials to [docs/aws/backup-policy.json](docs/aws/backup-policy.json) (no read, no delete), or [backup-policy-count.json](docs/aws/backup-policy-count.json) for count mode. Give restores their own credentials ([restore-policy.json](docs/aws/restore-policy.json)).
3. **Encryption (recommended).** `docker run --rm marekskopal/mariadb-backup-aws:2 keygen`, store the private key offline in two places, and set `ENCRYPTION=age` with the public key in `AGE_RECIPIENTS` or `AGE_RECIPIENTS_FILE`.
4. **Environment.** Rename the variables from the table above, and move the password to a secret file (`DB_PASSWORD_FILE`).
5. **Check.** `docker run --rm --env-file … marekskopal/mariadb-backup-aws:2 config check` validates the settings, logs in to the database, reaches the bucket and starts and aborts a test upload.
6. **Switch the image tag** to `2`, add the hardening from [docker-compose.example.yml](docker-compose.example.yml) (`read_only`, `cap_drop: [ALL]`, `no-new-privileges`), and drop the v1 log volume.
7. **Run once and restore once.** `docker compose run --rm mariadb-backup-aws backup`, then on another machine `mariadb-backup-aws restore latest -o dump.sql` (with `--identity` if encrypted), and load the dump into a scratch database.
8. **Monitor.** Set `HEARTBEAT_URL` to a healthchecks.io or Uptime Kuma check, so a backup that stops running is noticed before the Lifecycle rule expires the last good one.
