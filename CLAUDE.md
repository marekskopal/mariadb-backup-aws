# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## State of the repository

`main` is **v2.0.0 in development**: a rewrite from scratch in Rust. The spec is `docs/v2/SPEC.md` and is the source of truth for scope, security design and milestones (§14). The current milestone is **M0 done** (workspace skeleton, CI, image); next is M1.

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

End-to-end stack (MariaDB + MinIO), used by tests from M2 on:

```bash
docker compose -f docker-compose.test.yml up -d --wait
docker compose -f docker-compose.test.yml down -v
```

## Architecture

Cargo workspace (spec §9):

- `crates/core` (`mariadb-backup-aws-core`): pure logic, no I/O. Config, option-file escaping, dump args and the option denylist, key naming, retention selection.
- `crates/pipeline` (`mariadb-backup-aws-pipeline`): `mariadb-dump` child → zstd → optional age → S3 multipart upload, and the commit protocol: the upload is completed only after `mariadb-dump` exits 0 with non-empty output, otherwise aborted.
- `crates/cli` (package and binary `mariadb-backup-aws`): clap, logging, signals, scheduler, exit codes (spec §8.2). Keep it thin.

## Rules

- `unsafe_code` is forbidden workspace-wide. Clippy pedantic plus `unwrap_used`, `expect_used`, `panic`, `indexing_slicing` and `arithmetic_side_effects` are denied (workspace `[lints]`); tests may unwrap/expect/panic/index (`clippy.toml`), and integration-test helpers need a file-level `#![allow]`.
- Every crate opts in with `[lints] workspace = true`; shared dependencies go in `[workspace.dependencies]` with the smallest feature set that works.
- `Cargo.lock` is committed and every build uses `--locked`. v1 did not commit `composer.lock`, and that is how a release resolved a dependency version its code could not run on.
- New dependencies must pass `cargo deny check`; add a licence to `deny.toml` only after checking the crate.
- GitHub Actions are pinned by commit SHA with the release in a comment; workflows default to `permissions: contents: read`.
- Base images in the `Dockerfile` are pinned by tag **and** digest; bump both together.
- Secrets never come from command-line flags, never reach logs, and are not inherited by the `mariadb-dump` child (spec §6).

## Testing

- `crates/cli/tests/binary.rs` runs the **real binary** in a subprocess. Keep it: v0.3.1 and v1.0.0 shipped an entrypoint that died on every invocation while every library-level test stayed green. CI's `docker-smoke` job does the same against the built image.
- The end-to-end suite (from M2) must keep v1's production canaries: a failed dump uploads nothing (v0.2.0 uploaded an empty gzip and rotated good backups out); count-mode rotation deletes only the oldest surplus; a DB password containing `"`, `\`, `#` and a trailing space survives option-file quoting.
- `docker-compose.test.yml` gives MinIO a `MINIO_KMS_SECRET_KEY`; without it MinIO rejects the SSE header the uploader sends.
