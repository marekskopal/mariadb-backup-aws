# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## State of the repository

`main` is **v2.0.0 in development**: a rewrite from scratch in Rust. The spec is `docs/v2/SPEC.md` and is the source of truth for scope, security design and milestones (§14). **M0–M5 are done**: every command works and is tested end to end; the image is `scratch`-based, scanned and memory-tested in CI; the release workflow signs and attests. Next is M6: tag `v2.0.0-rc.1` (bump the workspace version first; the release workflow refuses a mismatched tag) and run it in staging next to v1 with restore drills.

v1 (PHP) lives on the **`1.x`** branch, which receives security fixes only. Do not port PHP code; port the lessons recorded below and in the spec.

## Commands

The toolchain is pinned in `rust-toolchain.toml` (rustup installs it automatically). Rust is not installed on the maintainer's Mac; run cargo through the pinned image instead, with `target/` in a Docker volume (building onto the macOS bind mount crashes rustc with SIGBUS):

```bash
docker run --rm -v "$PWD":/src -v mba-cargo-registry:/usr/local/cargo/registry -v mba-target:/target \
  -e CARGO_TARGET_DIR=/target -w /src rust:1.100.1-alpine3.25 \
  sh -c 'apk add -q musl-dev && rustup component add rustfmt clippy && <cargo commands>'
```

```bash
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo deny check                      # needs git in the container: apk add git
docker build -t mariadb-backup-aws .  # image smoke: docker run --rm mariadb-backup-aws --version
```

Fuzzing needs nightly and libFuzzer, so `fuzz/` is a separate crate outside the workspace, run in the Debian-based Rust image (AddressSanitizer does not support musl). CI pins the nightly in `.github/workflows/fuzz.yml`:

```bash
cargo +nightly-2026-12-17 install cargo-fuzz --locked --version 0.13.2
cd fuzz && cargo +nightly-2026-12-17 fuzz run <target> -- -max_total_time=60   # targets: cargo fuzz list
```

End-to-end suite (MariaDB 11.8 + MinIO; the tests run in the pinned Rust Alpine image because they need a MariaDB 11.4+ client):

```bash
docker compose -f docker-compose.test.yml run --rm e2e
# The built image against the same stack, under the 96 MiB memory budget (needs the
# bucket the e2e run creates and a `memtest` database; see the CI end-to-end job):
docker build -t mariadb-backup-aws:test .
docker compose -f docker-compose.test.yml run --rm image backup
docker compose -f docker-compose.test.yml down -v
```

## Architecture

Cargo workspace (spec §9):

- `crates/core` (`mariadb-backup-aws-core`): pure logic, no I/O. `config` (keys, layers, validation into a typed `Config`), `dump` (option allowlist, shell-word splitting, args, option file and its quoting), `naming` (object keys), `values` (durations, sizes).
- `crates/pipeline` (`mariadb-backup-aws-pipeline`): `backup.rs` runs the `mariadb-dump` child (option file on its stdin, environment cleared except `PATH`), `encode.rs` compresses, encrypts and cuts parts on its own thread, sending them over a capacity-1 channel (the backpressure), and `store.rs`/`s3.rs` upload them. Commit protocol: the upload is completed only after `mariadb-dump` exits 0 with non-empty output; every other outcome aborts it. `tests.rs` covers each branch with `/bin/sh` scripts against an in-memory store.
- `crates/cli` (package and binary `mariadb-backup-aws`): one module per command (`backup.rs` for `backup` and `run`, `restore.rs`, `list.rs`, `keygen.rs`, `check.rs` for `config check`), plus `settings.rs` (config loading and file reads), `heartbeat.rs`, `shutdown.rs` (signals), `hardening.rs` (umask, no core dumps, root refusal) and `logging.rs`. Exit codes are constants in `backup.rs` (spec §8.2). `core::schedule` is the cron parser for `run`.

## Rules

- `unsafe_code` is forbidden workspace-wide. Clippy pedantic plus `unwrap_used`, `expect_used`, `panic`, `indexing_slicing` and `arithmetic_side_effects` are denied (workspace `[lints]`); tests may unwrap/expect/panic/index (`clippy.toml`), and integration-test helpers need a file-level `#![allow]`.
- Every crate opts in with `[lints] workspace = true`; shared dependencies go in `[workspace.dependencies]` with the smallest feature set that works.
- `Cargo.lock` is committed and every build uses `--locked`. v1 did not commit `composer.lock`, and that is how a release resolved a dependency version its code could not run on.
- New dependencies must pass `cargo deny check`; add a licence to `deny.toml` only after checking the crate.
- GitHub Actions are pinned by commit SHA with the release in a comment; workflows default to `permissions: contents: read`.
- Base images in the `Dockerfile` are pinned by tag **and** digest; bump both together.
- The final image is `scratch`: anything new `mariadb-dump` needs must be copied in the `runtime-files` stage. That stage also writes the trimmed package database (only the packages whose files ship); keep it, or scanners go blind to the libraries. The `docker-smoke` job asserts there is no shell and runs Trivy as a gate.
- Secrets never come from command-line flags or the config file, never reach logs, and are not inherited by the `mariadb-dump` child (spec §6).
- `DB_DUMP_OPTIONS` is an allowlist of exact option names in `crates/core/src/dump.rs`. Never turn it into a denylist: MariaDB accepts option prefixes (`--result=` is `--result-file=`), `_` for `-` and `--loose-`/`--skip-` variants, so forbidden names can always be spelled another way.
- The option file reaches `mariadb-dump` through its stdin (`--defaults-extra-file=/dev/stdin`); quoting is `dump::quote`, verified against a real server and fuzzed (`option_quote`). Only options every `[client]` program knows may go in it: `mariadb-dump` exits on an unknown one (that is why there is no connect timeout).
- Count-mode retention may only ever delete keys `naming::parse_object_key` recognises, never the backup just uploaded (`core::retention::select_for_deletion`). Keep that the single place that decides.
- Encryption accepts post-quantum age recipients (`age1pq1…`) only; do not re-enable the age crate's `legacy` feature for X25519 encryption.

## Testing

- The e2e container runs as root, so the suite passes `ALLOW_ROOT=true`; `backup_refuses_to_run_as_root` checks the refusal itself.
- `crates/cli/tests/binary.rs` runs the **real binary** in a subprocess. Keep it: v0.3.1 and v1.0.0 shipped an entrypoint that died on every invocation while every library-level test stayed green. CI's `docker-smoke` job does the same against the built image.
- The end-to-end suite (from M2) must keep v1's production canaries: a failed dump uploads nothing (v0.2.0 uploaded an empty gzip and rotated good backups out); count-mode rotation deletes only the oldest surplus; a DB password containing `"`, `\`, `#` and a trailing space survives option-file quoting.
- `docker-compose.test.yml` gives MinIO a `MINIO_KMS_SECRET_KEY`; without it MinIO rejects the SSE header the uploader sends.
