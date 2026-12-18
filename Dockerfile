# syntax=docker/dockerfile:1
#
# v2 image (spec §10). Base images are pinned by tag and digest; bump both together.
#
# The final image is `scratch` plus exactly what runs: the static mariadb-backup-aws
# binary, mariadb-dump with its six shared libraries and charset files (taken from
# Alpine packages), the CA bundle, and a passwd entry for UID 65532. No shell, no
# BusyBox, no package manager.
#
# Local builds compile the binary (BINARY_SOURCE=build). The release workflow compiles
# it natively per architecture and passes BINARY_SOURCE=prebuilt with dist/<arch>/.

ARG BINARY_SOURCE=build

FROM rust:1.100.1-alpine3.25@sha256:68c96a48cf7f805dc474b7f73379b03b79753d9894bf35d2fbdfa5c59b06e8b0 AS build

# C toolchain for the zstd and aws-lc (TLS crypto) libraries, linked statically.
RUN apk add --no-cache musl-dev gcc g++ make
# cargo-auditable embeds the dependency list in the binary, so scanners (Trivy, Grype,
# Syft) can find vulnerable crates inside it.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    cargo install cargo-auditable --locked --version 0.7.8

WORKDIR /build
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates

# The host target of the Alpine Rust image is *-linux-musl, which links statically.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/build/target \
    cargo auditable build --release --locked --bin mariadb-backup-aws \
    && cp target/release/mariadb-backup-aws /mariadb-backup-aws


FROM scratch AS prebuilt
ARG TARGETARCH
COPY dist/${TARGETARCH}/mariadb-backup-aws /mariadb-backup-aws


FROM ${BINARY_SOURCE} AS binary


FROM alpine:3.25.1@sha256:deacde40308b959536d03736c06b3d40e090189155a25fe244ec5c606cf9dc2e AS runtime-files
# Include this stage's Alpine packages in the image SBOM (docker buildx --sbom=true):
# the final image has no package database of its own.
ARG BUILDKIT_SBOM_SCAN_STAGE=true

# `apk upgrade` pulls security fixes released after the pinned base digest.
RUN apk upgrade --no-cache && apk add --no-cache mariadb-client ca-certificates

# Copy mariadb-dump, every shared library it loads (resolved with ldd, symlinks
# followed), its charset files and the CA bundle into /rootfs.
RUN set -eu; \
    mkdir -p /rootfs/usr/bin /rootfs/usr/local/bin /rootfs/etc/ssl/certs /rootfs/usr/share/mariadb /rootfs/tmp; \
    cp /usr/bin/mariadb-dump /rootfs/usr/bin/; \
    for lib in $(ldd /usr/bin/mariadb-dump | awk '/=>/ { print $3 } !/=>/ { print $1 }' | sort -u); do \
        mkdir -p "/rootfs$(dirname "$lib")"; \
        cp -L "$lib" "/rootfs$lib"; \
    done; \
    loader=$(ls /lib/ld-musl-*.so.1); \
    ln -sf "$(basename "$loader")" "/rootfs/lib/libc.musl-$(uname -m).so.1"; \
    cp -r /usr/share/mariadb/charsets /rootfs/usr/share/mariadb/; \
    cp /etc/ssl/certs/ca-certificates.crt /rootfs/etc/ssl/certs/; \
    echo 'backup:x:65532:65532:backup:/nonexistent:/sbin/nologin' > /rootfs/etc/passwd; \
    echo 'backup:x:65532:' > /rootfs/etc/group; \
    chmod 1777 /rootfs/tmp; \
    chroot /rootfs /usr/bin/mariadb-dump --version

# A package database listing only the packages whose files were copied, so that
# vulnerability scanners check exactly what ships: without one they would skip the
# libraries entirely, and the full database would report packages (BusyBox, apk) that
# are not in the image.
RUN set -eu; \
    owners=$(cd /rootfs && find . -type f ! -path ./etc/passwd ! -path ./etc/group | sed 's|^\.||' \
        | xargs -n1 apk info -qW 2>/dev/null | sed -E 's/-[^-]+-r[0-9]+$//' | sort -u); \
    echo "packages in the image:" $owners; \
    mkdir -p /rootfs/lib/apk/db; \
    awk -v keep="$(echo $owners)" 'BEGIN { RS = ""; ORS = "\n\n"; n = split(keep, k, " "); for (i = 1; i <= n; i++) wanted["P:" k[i]] = 1 } \
        { split($0, lines, "\n"); for (i in lines) if (lines[i] in wanted) { print; next } }' \
        /lib/apk/db/installed > /rootfs/lib/apk/db/installed; \
    cp /etc/alpine-release /etc/os-release /rootfs/etc/


FROM scratch

COPY --from=runtime-files /rootfs /
COPY --from=binary /mariadb-backup-aws /usr/local/bin/mariadb-backup-aws

ENV PATH=/usr/local/bin:/usr/bin
USER 65532:65532

# By default the container stays up and backs up daily at 01:00 UTC, as v1 did.
# Override BACKUP_SCHEDULE, or run `backup` from an external scheduler instead.
ENV BACKUP_SCHEDULE="0 1 * * *"
ENTRYPOINT ["/usr/local/bin/mariadb-backup-aws"]
CMD ["run"]
