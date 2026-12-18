# syntax=docker/dockerfile:1
#
# v2 image (spec §10). Base images are pinned by digest; bump tag and digest together.
# M0 skeleton: the hardened runtime settings, signing, SBOM and provenance arrive in M5.

FROM rust:1.100.1-alpine3.25@sha256:68c96a48cf7f805dc474b7f73379b03b79753d9894bf35d2fbdfa5c59b06e8b0 AS build

# C toolchain for the zstd and aws-lc (TLS crypto) libraries, linked statically.
RUN apk add --no-cache musl-dev gcc g++ make

WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates

# The host target of the Alpine Rust image is *-linux-musl, which links statically.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked --bin mariadb-backup-aws \
    && cp target/release/mariadb-backup-aws /mariadb-backup-aws


FROM alpine:3.25.1@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e

# mariadb-client provides mariadb-dump, the only runtime dependency. `apk upgrade`
# pulls security fixes released after the pinned base digest (busybox, openssl, …), so
# the image does not ship CVEs that Alpine has already fixed.
RUN apk upgrade --no-cache \
    && apk add --no-cache mariadb-client \
    && addgroup -S -g 65532 backup \
    && adduser -S -D -H -u 65532 -G backup -s /sbin/nologin backup

COPY --from=build /mariadb-backup-aws /usr/local/bin/mariadb-backup-aws

USER 65532:65532

# By default the container stays up and backs up daily at 01:00 UTC, as v1 did.
# Override BACKUP_SCHEDULE, or run `backup` from an external scheduler instead.
ENV BACKUP_SCHEDULE="0 1 * * *"
ENTRYPOINT ["/usr/local/bin/mariadb-backup-aws"]
CMD ["run"]
