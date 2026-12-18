# mariadb-backup-aws v2.0.0 — Specification

| | |
|---|---|
| Status | Draft, for review (all open questions decided 2026-12-18; M0–M5 done; next: `2.0.0-rc.1`, M6) |
| Target | v2.0.0, a full rewrite in Rust; nothing carries over from the v1 PHP code base |
| Date | 2026-12-18 |

---

## 1. Goals

1. **Security first.** A compromised backup host must not be able to read old backups or destroy them. With client-side encryption switched on, a leaked bucket exposes no data.
2. **Correctness over convenience.** A failed or partial dump must never become a "successful" backup, and a backup must never be overwritten or silently rotated out.
3. **Low resource use.** Memory use is bounded and independent of database size, and no dump is ever written to local disk. A small static binary and a minimal image.
4. **Simple to operate.** One binary, one process, configured through environment variables, flags or a file.

### Non-goals (v2.0.0)

- Physical or incremental backups (`mariadb-backup` / binlog streaming).
- Writing our own SQL dumper. `mariadb-dump` remains the source of truth for dump correctness.
- Storage backends other than S3 and S3-compatible servers (MinIO, Ceph, R2, …).
- A web UI.

---

## 2. Threat model

| # | Threat | Mitigation in v2 |
|---|---|---|
| T1 | The bucket is leaked or made public by mistake | Optional client-side **age** encryption to a public key (§6.3), off by default as in v1. **With it off, T1 is not mitigated**: SSE-S3/KMS (always on) only protects the disks at AWS, not a bucket readable by the wrong principal. The docs recommend switching encryption on. |
| T2 | The backup host is compromised and the attacker reads its stored backups | The IAM policy grants no `s3:GetObject` (§7.3), so the host's credentials cannot download backups. With encryption on, the host also holds **only the public key**, so even downloaded backups stay unreadable. |
| T3 | Ransomware or an attacker uses the tool's AWS credentials to delete backups | The default IAM policy has **no `s3:DeleteObject`**. Retention is done by S3 (Lifecycle), with optional Object Lock (§7). |
| T4 | Credentials leak through `ps`, `/proc/*/cmdline`, logs or core dumps | No secrets on the command line. The DB password reaches `mariadb-dump` through an in-memory option file (§6.2). Secrets are wrapped in `secrecy`/`zeroize`, and the process disables core dumps (`PR_SET_DUMPABLE=0`). |
| T5 | The plaintext dump is left on disk | Nothing touches disk; the dump is streamed straight into the upload (§5). |
| T6 | A failed dump is uploaded as an empty or partial backup (regression of v0.2.0) | The multipart upload is **completed only after** `mariadb-dump` exits 0 and has produced non-empty output. Otherwise the upload is aborted (§5.2). |
| T7 | A new backup overwrites an existing object | Conditional write `If-None-Match: *` plus a random suffix in the key. |
| T8 | Network attacker (MITM) on the DB or S3 connection | rustls only. TLS to S3 is mandatory, and TLS to the DB is verified by default (§6.4). |
| T9 | Bucket sniping or an attacker-controlled bucket with the same name | `ExpectedBucketOwner` (an AWS account ID) is sent on every request when configured. |
| T10 | Supply-chain compromise (crates, base image, CI) | `Cargo.lock` is committed, plus `cargo-deny`, `cargo-audit`, a minimal feature set, pinned image digests, signed images, SBOM and provenance (§10). |
| T11 | Memory-safety bugs | `#![forbid(unsafe_code)]` in our crate. Unsafe code in dependencies is reviewed and kept to a small set (§9). |
| T12 | Silent stoppage: backups quietly stop and lifecycle expiration deletes the old ones | Heartbeat ping on success and failure (§8.3) and non-zero exit codes. The retention design accounts for it (§7.2). |
| T13 | Misconfiguration (e.g. a retention of 0 deletes everything) | Strict typed config validation. Unknown keys are rejected. Count-based retention must be ≥ 1. |

**Trusted:** the operator who writes the config, the `mariadb-dump` binary in the image, and AWS IAM.
**Out of scope:** an attacker who already has root on the MariaDB server itself.

---

## 3. Technology

| Concern | Choice | Why |
|---|---|---|
| Language | Rust (stable, edition 2024, MSRV pinned in `Cargo.toml`) | Memory safety without a GC, small RAM footprint, single binary |
| Async runtime | `tokio` (rt-multi-thread, minimal features) | Required by the AWS SDK |
| S3 | `aws-sdk-s3` + `aws-config`, `default-features = false`, rustls | Official SDK, standard credential chain |
| TLS | `rustls` (aws-lc-rs provider); **no OpenSSL** in our binary | Memory-safe TLS; FIPS option via aws-lc |
| Encryption (optional) | `age` 0.13, **post-quantum recipients only** (ML-KEM-768 + X25519, `age1pq1…`) | Reference implementation, public key only on the host, streaming (§6.3). Costs ~98 crates (P-256, HPKE, ML-KEM and i18n are not optional in 0.13), accepted over implementing the format ourselves |
| Compression | `zstd` (bindings to libzstd) | Faster and smaller than gzip. The C dependency is accepted: libzstd is widely used and fuzzed |
| CLI | `clap` (derive) | |
| Config file | `toml` (parse only) | Flat table, unknown keys rejected (§8.1) |
| Secrets | `secrecy`, `zeroize` | Redacted `Debug`, wiped on drop |
| Logging | `tracing` + `tracing-subscriber` (text or JSON) | |
| Errors | `thiserror` (library part), `anyhow` only in `main` | |
| Scheduling | Own 5-field cron parser in `core::schedule` (UTC; `*`, lists, ranges, steps, `@daily`-style aliases) | The cron crates depend on `chrono`; this one needs only `jiff`, rejects schedules that never fire, and is fuzzed. Built-in schedule mode replaces supercronic and supervisord |
| Heartbeat HTTP | `hyper-util` + `hyper-rustls`, with the aws-lc provider and native roots | Already in the AWS SDK's dependency tree with the same features: **0 extra crates**, against 5 for `reqwest` or `ureq` (measured in M1, Q6) |
| Process hardening | `rustix` | `umask`, `setrlimit`, `prctl` and `geteuid` without `unsafe`; the only crate M4 added (with two helpers) |
| Time | `jiff` 1.x | |

---

## 4. Functional scope

### 4.1 Commands

```
mariadb-backup-aws backup            # one-shot backup (default for cron / k8s CronJob / ECS scheduled task)
mariadb-backup-aws run [--run-on-start]
                                     # long-running: performs `backup` on BACKUP_SCHEDULE (UTC), single process; the image's default
mariadb-backup-aws list              # list backups under the prefix (key, size, date)
mariadb-backup-aws restore <key|latest> [--identity FILE] [-o FILE|-]   # never overwrites FILE; refuses a terminal
                                     # download → decrypt → decompress → stdout/file (needs the private key for encrypted backups)
mariadb-backup-aws keygen [-o FILE]  # print a fresh post-quantum age key pair, `age-keygen -pq` format (FILE: mode 0600, never overwritten)
mariadb-backup-aws config check [--offline]
                                     # validate config, then log in with mariadb-dump (no data), HeadBucket, start and
                                     # abort a test multipart upload (proves PutObject + SSE/lock settings), check retention
mariadb-backup-aws --version
```

`restore` runs on an operator's machine, never on the backup host: it needs `s3:GetObject`, which the backup host's credentials do not have, and for encrypted backups the private key, which must never live where backups are made. It detects encryption from the age header bytes, not the key name, and decrypts and decompresses on a separate thread fed by the download, so memory stays small. It needs only storage settings: `list` and `restore` validate `S3_*`, `AWS_REGION` and logging, and ignore database settings. A failed restore deletes its partial output file. Exit codes: 0, 2 (configuration, identity file, or existing output file), 4 (listing or download), 7 (the data cannot be decoded: wrong or missing key, corruption, not a backup).

### 4.2 Dump scope (same as v1)

- One database, a comma-separated list (`--databases`), or all databases when none is given (`--all-databases`).
- Default flags: `--single-transaction --routines --events --triggers` plus `--hex-blob --default-character-set=utf8mb4`.
- `DB_DUMP_OPTIONS` appends extra flags, checked against an **allowlist** of exact long option names (`crates/core/src/dump.rs`). A denylist cannot work: MariaDB's option parser accepts any unambiguous prefix (`--result=x` is `--result-file=x`), `_` for `-`, and `--loose-`, `--skip-`, `--enable-`, `--disable-` and `--maximum-` variants. Short options are rejected; options taking a value must be written `--name=value`. Excluded on purpose: anything that redirects output or changes its format (`--result-file`, `--tab`, `--xml`, `--log-error`), changes how positional arguments are read (`--tables`), loads other option files or plugins (`--defaults-*`, `--plugin-dir`, `--default-auth`), overrides connection or TLS settings, or keeps going after an error (`--force`). The option string is parsed with shell-word rules (quotes are honoured) but is **never** run through a shell.
- Databases are always passed as `--databases -- name…` (or `--all-databases`). Names must not start with `-`, and `--` ends option parsing in `mariadb-dump` (verified), so a name can never be read as an option. Unlike v1, a single database is also dumped with `--databases`, so the dump contains its `CREATE DATABASE` and `USE` statements.

### 4.3 Object layout

```
{prefix}/{YYYY-MM-DD}/{YYYY-MM-DDTHH-MM-SSZ}_{8 hex random}.sql.zst        # encryption off (default)
{prefix}/{YYYY-MM-DD}/{YYYY-MM-DDTHH-MM-SSZ}_{8 hex random}.sql.zst.age    # encryption on
```

- Times are UTC (v1 used local time, so the dates were ambiguous).
- Object metadata: `x-amz-meta-format: 2`, `x-amz-meta-tool-version`, `x-amz-meta-compression: zstd`, `x-amz-meta-encryption: none|age`, `x-amz-meta-databases` (only when `BACKUP_METADATA_DATABASES=true`; off by default, because database names can themselves be sensitive).
- Checksum: `ChecksumAlgorithm=SHA256` on every part (S3 combines them into a composite checksum for the object), so S3 verifies integrity on upload. The zstd frame carries its own checksum as well, so a restore detects corruption even without encryption.

---

## 5. Backup pipeline

### 5.1 Data flow

```
mariadb-dump (child, no shell)
    │ stdout (pipe)
    ▼
zstd encoder (level 3 default, optional multithread)
    ▼
age encryptor (1..n recipients) — only when ENCRYPTION=age, otherwise skipped
    ▼
part buffer (PART_SIZE, default 16 MiB) ──► UploadPart (≤ UPLOAD_CONCURRENCY in flight, default 2)
                                              with SHA-256 checksum per part
```

- Peak memory is bounded by `PART_SIZE × (UPLOAD_CONCURRENCY + 2)`: the parts in flight, one waiting in a channel of capacity 1, and one being filled (≤ 64 MiB of buffers with the defaults), regardless of database size. Measured in M2: an 82 MB dump with encryption peaked at **40 MiB for the whole container, `mariadb-dump` included**.
- Backpressure: when the upload is slower, the pipe to `mariadb-dump` fills and the dump blocks. Nothing is buffered without limit.
- S3 allows at most 10,000 parts. With 16 MiB parts that is about 156 GiB compressed per backup. The part size can be configured. The tool fails before starting if `BACKUP_MAX_SIZE` would not fit.

### 5.2 Commit protocol (the core correctness rule)

1. `CreateMultipartUpload` with `If-None-Match: *`, SSE and the checksum algorithm.
2. Stream the parts.
3. When `mariadb-dump` exits:
   - exit code ≠ 0, **or** zero bytes of dump output → `AbortMultipartUpload`, exit with code `3`. The tail of `mariadb-dump`'s stderr goes into the error message; stderr on a successful run is logged as a warning.
   - otherwise flush the encryptor (if any) and the compressor, upload the final part, then `CompleteMultipartUpload`.
4. The object becomes visible **only** at `CompleteMultipartUpload`. A failure at any point before that leaves no backup object behind.
5. On SIGTERM or SIGINT: kill the child, abort the upload, exit with code `130` or `143`.
6. Safety net in case the abort itself fails (crash, OOM kill): the documented bucket setup includes a Lifecycle rule `AbortIncompleteMultipartUpload: 1 day`.

### 5.3 Timeouts and retries

- `BACKUP_TIMEOUT` (default `6h`) is a hard limit on the whole run. When it is reached, the run is aborted as described above.
- Per-request retries use the AWS SDK's standard retry mode (exponential backoff, 5 attempts). A part is retried from its in-memory buffer.
- There is no separate connect timeout: `mariadb-dump` has no such option, and an unknown option in the `[client]` group makes it exit (found by the M2 end-to-end tests). `BACKUP_TIMEOUT` bounds a hanging connection.

---

## 6. Security design details

### 6.1 Secrets sources (in order of preference)

| Secret | Preferred | Also accepted | Removed in v2 |
|---|---|---|---|
| AWS credentials | Default credential chain: IAM role (EC2 instance profile, ECS task role, EKS IRSA / Pod Identity), SSO, `AWS_PROFILE` | `AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` env | `--aws-access-key`, `--aws-secret` flags; `AWS_ACCESS_KEY` (non-standard name) |
| DB password | `DB_PASSWORD_FILE` (Docker / k8s secret mount) | `DB_PASSWORD` env | `--password` / `-p` flag |
| age recipients | `AGE_RECIPIENTS` (public keys, not secret) or `AGE_RECIPIENTS_FILE` | — | — |

Command-line flags are visible to every user on the host, so secrets are never accepted as flags.

### 6.2 Handing the password to `mariadb-dump`

- **Decided (Q3, verified against MariaDB 11.8):** the option file is written to a pipe connected to the child's **stdin**, and the child gets `--defaults-extra-file=/dev/stdin`. `mariadb-dump` never reads stdin otherwise. The password touches neither the command line nor any filesystem, and the standard library does this without `unsafe` code or an extra crate. No temp-file fallback is needed.
- The option file is a `[client]` section with `user`, `password`, `host` and `port` (or `socket`) and the TLS settings, so the argument list carries no connection details at all.
- Quoting: every value is wrapped in `"`, with `\`, `"`, newline and carriage return escaped. Verified against the server with passwords containing `"`, `\`, `'`, `#`, `;`, `=`, `$(…)`, backticks, tabs, newlines, carriage returns, leading and trailing spaces and non-ASCII text. A raw newline breaks the file (it was v1's one gap). NUL is rejected. The `option_quote` fuzz target checks that the quoting round-trips through a model of MariaDB's reader and always stays on one line.

### 6.3 Encryption

- **Optional, off by default**, matching v1 (which uploads plaintext gzip with SSE only). Switched on with `ENCRYPTION=age`.
- The setting is explicit, and a half-configured state is a configuration error in both directions: `ENCRYPTION=age` without any recipient fails, and recipients set while `ENCRYPTION=none` also fail. A typo therefore cannot silently produce unencrypted backups.
- When encryption is off, every run logs one `info` line saying so, and `config check` prints a recommendation to switch it on.
- **Post-quantum recipients only (`age1pq1…`, ML-KEM-768 + X25519 hybrid).** Backups are long-lived, which is exactly what a "harvest now, decrypt later" attacker collects. The age crate also already gates encryption to classic X25519 keys behind a `legacy` feature it plans to switch off by default. Classic `age1…` keys are rejected with a hint; v1 had no client-side encryption, so no existing keys are affected. Decryption needs age ≥ 1.3, rage ≥ 0.13, or this tool's `restore`.
- Several recipients are supported, e.g. an "ops" key and an offline "break-glass" key.
- SSE is still applied on top: `S3_SSE=AES256` (default) or `aws:kms` with `S3_SSE_KMS_KEY_ID`.
- The documentation covers key handling: generate the key offline, store the identity file in a password manager or HSM, and test restores.

### 6.4 Transport

- S3: HTTPS only. An `http://` endpoint is rejected unless `S3_ALLOW_INSECURE_ENDPOINT=true`, which is meant only for local MinIO tests and logs a warning on every run.
- DB: `DB_TLS = verify` (default; server certificate checked against `DB_TLS_CA` or the system roots), `required` (encrypted, not verified), or `disabled` (explicit opt-out, logs a warning on every run). The value maps to `ssl`, `ssl-ca` and `ssl-verify-server-cert` / `skip-ssl-verify-server-cert` / `skip-ssl` in the option file.
- **Decided (Q7):** `verify` stays the default. MariaDB ≥ 11.4 servers generate a self-signed certificate, and the 11.x client verifies it through the password ("zero-configuration TLS"). So `verify` works on Docker-internal networks without a CA file. Verified in M1: a password-authenticated user connects with verification on, and a passwordless user fails with `self-signed certificate`, which proves the check is real. Older servers without TLS need `DB_TLS_CA` or an explicit `DB_TLS=disabled`.

### 6.5 Process hardening

- `#![forbid(unsafe_code)]` in all first-party crates.
- No core dumps (`prctl(PR_SET_DUMPABLE, 0)` and `RLIMIT_CORE=0`), applied through a vetted crate (`rustix`), not hand-written FFI.
- `backup` and `run` refuse to start as root (effective UID 0) unless `ALLOW_ROOT=true`; the image runs as UID 65532.
- `umask 077` at start-up.
- The child gets an explicitly built, minimal environment: only `PATH`, nothing else inherited. In particular, `AWS_*` and `DB_PASSWORD` are not passed to `mariadb-dump`.
- Logs never contain secrets (`SecretString` redacts them), and object keys are logged without bucket credentials.

---

## 7. Retention

### 7.1 Modes

| `RETENTION_MODE` | Who deletes | IAM needs `DeleteObject` | Notes |
|---|---|---|---|
| `lifecycle` **(default)** | S3 Lifecycle rule (`Expiration: N days` on the prefix) | **No** | Before each backup the tool reads the bucket's rules (`GetBucketLifecycleConfiguration`). It logs the expiration if an enabled rule without tag or size filters covers the prefix, and warns otherwise; it also notes a missing `AbortIncompleteMultipartUpload` rule. Unreadable rules give a warning. The backup never fails because of this check. |
| `count` | The tool, as in v1: keep the newest `RETENTION_COUNT` v2 backups (paginated listing, ordered by the time in the key, not by `LastModified`; `DeleteObjects` in batches of 1,000) | Yes | For S3-compatible servers without Lifecycle support. Deletes run **only after** a successful upload, never delete the object just uploaded (even if a clock skew makes it look oldest), and only touch keys matching the v2 naming pattern: v1 `.sql.gz` backups and unrelated objects are left alone. A failed delete exits with code `5`; the new backup is stored. |

Optional on top of either mode: **Object Lock** (`S3_OBJECT_LOCK_MODE=GOVERNANCE|COMPLIANCE`, `S3_OBJECT_LOCK_DAYS`). Every uploaded object then gets a retain-until date, so not even the bucket owner's credentials (COMPLIANCE mode) can delete it early. The bucket must have been created with Object Lock enabled, which also turns on versioning. In a versioned bucket a delete without a version ID only adds a delete marker, so count-mode retention hides locked backups from listings but cannot destroy them (verified end to end). Their data versions stay until the lock expires and a `NoncurrentVersionExpiration` Lifecycle rule removes them, so a lock-enabled bucket needs that rule in either retention mode.

### 7.2 The "silent stoppage" problem

Age-based Lifecycle expiration keeps deleting old backups even when new ones have stopped arriving. After N days of unnoticed failures, nothing is left. Mitigations:

1. The heartbeat (§8.3) is a documented, strongly recommended part of the setup.
2. The documented Lifecycle rule uses a longer window than the restore objective (e.g. 35 days for a 30-day policy).
3. Considered and deferred (Q1, §13): an alternative retention mode `versioned`, which writes to one stable key per database set in a bucket with versioning and uses a Lifecycle `NoncurrentVersionExpiration` with `NewerNoncurrentVersions = N`. S3 then keeps the newest N versions **regardless of their age**, never deletes the current one, and the tool still needs no delete permission.

### 7.3 Reference IAM policy (lifecycle mode)

```json
{
  "Version": "2012-10-17",
  "Statement": [
    { "Effect": "Allow", "Action": ["s3:PutObject", "s3:AbortMultipartUpload"],
      "Resource": "arn:aws:s3:::BUCKET/PREFIX/*" },
    { "Effect": "Allow", "Action": ["s3:ListBucket"], "Resource": "arn:aws:s3:::BUCKET",
      "Condition": { "StringLike": { "s3:prefix": ["PREFIX/*"] } } },
    { "Effect": "Allow", "Action": ["s3:GetLifecycleConfiguration"], "Resource": "arn:aws:s3:::BUCKET" }
  ]
}
```

No `GetObject` and no `DeleteObject`, so the backup host can neither read nor delete backups. `restore` uses separate, operator-held credentials.

---

## 8. Configuration and operations

### 8.1 Configuration

Precedence: **CLI flag > environment variable > config file (`--config FILE` / `CONFIG_FILE`) > default.** Every value is validated into typed structures before any work starts. Invalid config exits with code `2` and a message that names the offending key. An empty value counts as unset, so Compose's `${VAR}` for an unset variable falls through to the default.

The config file is a flat TOML table whose keys are the environment names in lower case (`db_host = "db"`, `age_recipients = ["age1…"]`). Unknown keys are rejected, and so are secrets (`db_password`): point `db_password_file` at a secret file instead. v1 variable names (`AWS_BUCKET`, `AWS_MAX_BACKUPS`, …) are rejected with a message naming the replacement. `DB_PASSWORD_FILE` loses one trailing newline and nothing else.

| Env | Flag | Default | Notes |
|---|---|---|---|
| `DB_HOST` | `--db-host` | required | |
| `DB_PORT` | `--db-port` | `3306` | |
| `DB_SOCKET` | `--db-socket` | — | Mutually exclusive with host |
| `DB_USER` | `--db-user` | required | |
| `DB_PASSWORD_FILE` / `DB_PASSWORD` | — | required (one of them) | §6.1 |
| `DB_DATABASES` | `--db-databases` | all | Comma-separated |
| `DB_DUMP_OPTIONS` | `--db-dump-options` | — | Allowlist in §4.2 |
| `DB_TLS`, `DB_TLS_CA` | `--db-tls`, `--db-tls-ca` | `verify` | |
| `S3_BUCKET` | `--s3-bucket` | required | |
| `S3_PREFIX` | `--s3-prefix` | `backup` | |
| `AWS_REGION` | `--aws-region` | from chain | |
| `S3_ENDPOINT` | `--s3-endpoint` | AWS | Enables path-style addressing, as in v1 |
| `S3_ALLOW_INSECURE_ENDPOINT` | | `false` | Allows an `http://` endpoint (local testing) |
| `S3_EXPECTED_BUCKET_OWNER` | | — | Strongly recommended on AWS |
| `S3_SSE`, `S3_SSE_KMS_KEY_ID` | | `AES256` | |
| `S3_OBJECT_LOCK_MODE`, `S3_OBJECT_LOCK_DAYS` | | off | |
| `ENCRYPTION` | `--encryption` | `none` | `none` or `age` (§6.3) |
| `AGE_RECIPIENTS` / `AGE_RECIPIENTS_FILE` | `--age-recipient` (repeatable) | — | Required when `ENCRYPTION=age`, rejected otherwise. Public keys only |
| `COMPRESSION_LEVEL` | | `3` | zstd levels 1–19 |
| `PART_SIZE`, `UPLOAD_CONCURRENCY` | | `16MiB`, `2` | |
| `RETENTION_MODE`, `RETENTION_COUNT` | | `lifecycle`, — | |
| `BACKUP_SCHEDULE` | `--schedule` | — | Required for `run`; cron expression in UTC |
| `BACKUP_TIMEOUT` | | `6h` | |
| `BACKUP_METADATA_DATABASES` | | `false` | Database names in object metadata |
| `HEARTBEAT_URL` | | — | §8.3 |
| `LOG_FORMAT` | `--log-format` | `text` | `text` or `json` |
| `LOG_LEVEL` | | `info` | Applies to this tool; dependencies log at `warn` |
| `ALLOW_ROOT` | | `false` | `backup` and `run` refuse root otherwise |
| `CONFIG_FILE` | `--config` | — | TOML file, lowest precedence |

### 8.2 Exit codes

| Code | Meaning |
|---|---|
| 0 | Backup completed |
| 1 | Unexpected internal error |
| 2 | Configuration error |
| 3 | Dump failed (nothing uploaded) |
| 4 | Upload failed (upload aborted) |
| 6 | Timed out (`BACKUP_TIMEOUT`; upload aborted) |
| 7 | `restore` could not decode the backup (wrong or missing key, corrupt data) |
| 5 | Retention step failed (the backup itself **is** stored) |
| 130 / 143 | Interrupted (SIGINT / SIGTERM) |

### 8.3 Heartbeat

When `HEARTBEAT_URL` is set (a healthchecks.io / Uptime Kuma style URL, https only), the tool sends `GET {url}/start` before the run, `GET {url}` on success and `GET {url}/fail` on any non-zero outcome, retention failures included. Each request has a 10 s timeout. A failed heartbeat request is logged but never fails the backup itself. In `run` mode, a missed schedule is therefore detected by the external monitor.

### 8.4 `run` mode

- Single process, no supervisord or crond. It runs as PID 1 in the container and handles SIGINT/SIGTERM itself; its only children are the `mariadb-dump` processes it waits for.
- Runs never overlap: the next run is computed after the previous one finished, so a run that overran a slot skips it instead of queueing.
- The scheduler sleeps in steps of at most a minute against the wall clock, so a suspended host or a clock change delays a run by at most a minute.
- A signal while idle exits 0; a signal during a backup aborts it (nothing stored) and exits 130/143.
- Optional `--run-on-start`. Configuration, including `DB_PASSWORD_FILE`, is read once at start; restart the process after rotating a secret.
- The image's default command is `run`, with `BACKUP_SCHEDULE="0 1 * * *"` (daily at 01:00 UTC, like v1).

---

## 9. Code structure

```
Cargo workspace
├── crates/core        # pure logic, no I/O: config parsing/validation, option-file escaping,
│                      # dump-arg building + denylist, key naming, retention selection
├── crates/pipeline    # dump child process, zstd+age stream, multipart uploader, commit protocol
└── crates/cli         # clap, tracing, signals, scheduler, exit codes (thin)
```

- Lints: `clippy::pedantic` and `clippy::unwrap_used`, `expect_used`, `panic`, `indexing_slicing` and `arithmetic_side_effects` denied in non-test code; `rustfmt` checked in CI.
- `overflow-checks = true` in the release profile, plus `panic = "abort"`, `lto = "fat"`, `codegen-units = 1`, `strip = true`.
- Traits around S3 and the process runner, so the pipeline can be unit-tested with fakes (e.g. "dump exits 1 after 3 parts → abort called, complete never called").

---

## 10. Build, supply chain and distribution

- **`Cargo.lock` is committed.** v1's uncommitted `composer.lock` is how the `add()` / console 8 breakage shipped.
- `cargo build --locked` everywhere.
- `cargo-deny` runs in CI and nightly: advisories (the RustSec database `cargo-audit` uses, so a separate `cargo-audit` run adds nothing), licenses, banned crates, crates.io as the only source, duplicate versions.
- GitHub Actions are pinned by commit SHA, and every workflow runs with `permissions: contents: read` unless it publishes.
- Dependency updates through Renovate or Dependabot. Each new crate gets a short review note in its PR (maintainer, unsafe usage, download count).
- Artifacts:
  - Static `x86_64` and `aarch64` Linux musl binaries on GitHub Releases, with SHA-256 sums and **cosign** signatures.
  - Docker image (multi-arch) on Docker Hub (and GHCR), signed with cosign, with an **SBOM** (CycloneDX) and **SLSA provenance** attestation.
  - Publishing to crates.io is optional (Q4).
- Image (decided Q2: Alpine as the source of `mariadb-dump`; built in M5): the final stage is **`scratch`**. It holds the static binary, `mariadb-dump` with the six shared libraries `ldd` reports (musl, `libssl`, `libcrypto`, `libz`, `libstdc++`, `libgcc_s`), its charset files, the CA bundle, and `passwd`/`group` entries for UID 65532. There is no shell, BusyBox or package manager. The files are copied from an Alpine 3.25 stage that runs `apk upgrade`; base images are pinned by tag and digest. The image is **36 MB** (85 MB with an Alpine runtime).
- The image ships a package database trimmed to the 9 Alpine packages whose files are in it, plus `/etc/os-release`. Scanners therefore check exactly what ships: without a database they would skip the libraries, and with the full one they would report BusyBox, which is not there. The binary is built with `cargo auditable`, so scanners also see its crates. Trivy, M5: **0 vulnerabilities** in both (the Alpine runtime had 12, all BusyBox). CI fails on any fixable HIGH or CRITICAL finding.
- Build-time SBOM: `docker buildx --sbom=true` with `BUILDKIT_SBOM_SCAN_STAGE` set on the Alpine stage.
- Recommended runtime settings (in `docker-compose.example.yml`, and used by CI's image test): `read_only: true`, `cap_drop: [ALL]`, `no-new-privileges`, memory limit `128m`. No tmpfs is needed.
- Release (`.github/workflows/release.yml`, on a `v2.*` tag): refuses unless the tag matches the crate version and CI passed on that commit; builds the binary natively on x86_64 and arm64 runners; builds the multi-arch image from those binaries (`BINARY_SOURCE=prebuilt`); runs the smoke test and the vulnerability gate; pushes to Docker Hub and GHCR with SBOM and `mode=max` provenance; signs the image and the binaries with keyless cosign; attests the binaries' build provenance; and creates the GitHub release with `SHA256SUMS`. Prereleases get only their exact version tag.

---

## 11. Testing

| Layer | What it covers |
|---|---|
| Unit (`core`) | Config precedence and validation, option-file escaping (property tests with `proptest`), dump-arg denylist, key naming, retention selection |
| Pipeline (fakes) | Commit protocol: abort on non-zero exit, on empty output, on timeout and on a signal; complete only when everything succeeded; backpressure bound |
| Fuzz (`cargo-fuzz`, `fuzz/`) | `shell_words` (round-trip), `dump_options` (nothing forbidden is ever accepted), `config_toml`, `config_env` (no panics anywhere in validation), `option_quote` (round-trip through a model of MariaDB's reader), `object_key` (only exact self-written keys are recognised). 30 s per target on change, 5 min nightly |
| Binary (`assert_cmd`) | The real binary starts, parses `--help` and config errors, returns the documented exit codes (the successor of v1's entrypoint test) |
| End-to-end (`docker compose -f docker-compose.test.yml run --rm e2e`: MariaDB 11.8 + MinIO) | Backup, drop, restore with the `mariadb` client, then compare checksums, routines, triggers, events and views, both unencrypted and post-quantum encrypted; a multipart backup; a failed dump stores nothing and leaves no pending upload; the password canary (`"`, `\`, `'`, `#`, `$()`, backticks, newline, trailing space) through `DB_PASSWORD_FILE`; `If-None-Match` collision; DB TLS verify (the default); count-mode retention keeps the newest own backups and leaves v1 and unrelated objects alone; the Lifecycle check warns without a rule and not with one; Object Lock is applied, and a locked backup survives a retention delete as a version; SSE-KMS. `ExpectedBucketOwner` is not covered: MinIO ignores the header, so only AWS enforces it |
| Image smoke | The built image runs `--version` and `config check` before it is pushed (keeps v1's `docker-smoke` job) |

Memory budget: CI runs the built image against the stack with a hard 96 MiB limit and no swap (read-only, all capabilities dropped), backing up a 250 MB random-data database (a ~500 MB dump), encrypted; exceeding the budget OOM-kills it. Measured in M5: it passes at 40 MiB and is killed at 32 MiB, so the budget has more than 2× headroom. A 1 GiB dump was not used because memory does not depend on dump size and CI time does.

---

## 12. Migration from v1

- Old backups (`.sql.gz`, unencrypted) stay readable with `gunzip`. v2 neither touches nor rotates them: retention only matches the v2 key pattern.
- Renamed or removed settings (v2 fails with an explicit "renamed to X" message):
  - `AWS_ACCESS_KEY` → `AWS_ACCESS_KEY_ID`
  - `AWS_BUCKET` → `S3_BUCKET`
  - `AWS_ROOT_PATH` → `S3_PREFIX`
  - `AWS_ENDPOINT` → `S3_ENDPOINT`
  - `DB_DATABASE` → `DB_DATABASES` (a single database is now dumped with `--databases`, so its dump includes `CREATE DATABASE` and `USE`)
  - `AWS_MAX_BACKUPS` → `RETENTION_MODE=count` + `RETENTION_COUNT`
  - Secret flags: removed (§6.1)
- No new mandatory settings. Client-side encryption is opt-in (`ENCRYPTION=age` + `AGE_RECIPIENTS`), and the migration guide recommends switching it on.
- `MIGRATION.md` will include a step-by-step guide: generate the key, set the IAM policy, add the Lifecycle rule, switch the image tag.
- The Packagist package is marked abandoned in favour of the binary and the image once v2 is stable.

---

## 13. Open questions

| # | Question | Proposal |
|---|---|---|
| Q1 | Retention default: `lifecycle` (dated keys, age-based) or `versioned` (stable key, count-based by S3, §7.2)? | **Decided:** `lifecycle` (age-based) is the default, `count` stays available; `versioned` is not planned for 2.0 |
| Q2 | Base image for `mariadb-dump`: Alpine (`mariadb-client`), Wolfi/Chainguard, or Debian distroless plus copied libs? | **Decided:** Alpine (§10) |
| Q3 | Does `mariadb-dump` accept `--defaults-extra-file=/proc/self/fd/N` (memfd)? | **Decided:** the option file goes through the child's stdin (`/dev/stdin`), verified (§6.2) |
| Q4 | Publish to crates.io as well? | Not for 2.0 |
| Q5 | Same repository (a `v2` branch, then `main`) or a new repository? | **Decided:** this repository. The current `main` (v1.0.2) becomes the `1.x` maintenance branch for security fixes only; v2 is developed on `main` and tagged `v2.0.0` |
| Q6 | Heartbeat: `reqwest` or something lighter (`ureq` + rustls)? | **Decided:** `hyper-util` + `hyper-rustls`, already in the AWS SDK's tree (0 extra crates, against 5 for either alternative) |
| Q7 | Is `DB_TLS=verify` as the default too strict for Docker-internal networks? | **Decided:** keep `verify`; MariaDB ≥ 11.4 verifies its own certificate through the password (§6.4) |
| Q8 | Client-side encryption on or off by default? | **Decided:** off by default, configurable (§6.3), matching v1 |

---

## 14. Milestones

| | Scope | Exit criteria |
|---|---|---|
| M0 ✅ | Branch `1.x` from the current `main`; workspace skeleton, CI (fmt, clippy, deny, audit, test), release profile, Compose test stack | Green CI on an empty binary |
| M1 ✅ | Spikes Q3, Q6, Alpine image size and CVE baseline; `core` crate (config, escaping, args, naming) | Unit tests plus fuzz targets running |
| M2 ✅ | Pipeline: dump → zstd → (optional age) → multipart, commit protocol, signals, timeouts; the `backup` command | E2E: backup, restore and diff; failed dump leaves nothing behind |
| M3 ✅ | Retention (`lifecycle` check, `count`), Object Lock, SSE-KMS, ExpectedBucketOwner | E2E rotation and lock tests |
| M4 ✅ | `run` mode, heartbeat, `list`, `restore`, `keygen`, `config check`, process hardening | Binary tests for every command and exit code |
| M5 ✅ | Hardened image, cosign, SBOM, provenance, docs (`README`, `MIGRATION.md`, IAM and Lifecycle templates) | Image smoke test; peak RSS test passes |
| M6 | `2.0.0-rc.1` in staging alongside v1 for 2 weeks, with restore drills | Restored data matches; tag `v2.0.0` |
