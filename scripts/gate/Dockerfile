# SPDX-License-Identifier: AGPL-3.0-only
# The test container of scripts/local-gate.sh: the Rust toolchain of the tested ref plus what the
# CI runner has (docker CLI + buildx, curl, openssl, jq, git, musl-tools, Railpack). Built by the
# gate, tagged gate-rust:<toolchain> (arm64) and gate-rust:<toolchain>-amd64 (release step).
ARG RUST_VERSION=1.100.1
FROM docker:29-cli AS dockercli

FROM rust:${RUST_VERSION}-trixie
ARG RAILPACK_VERSION=0.46.1
ARG TARGETARCH
LABEL gate.railpack=${RAILPACK_VERSION}
RUN apt-get update -qq \
    && apt-get install -y --no-install-recommends \
        ca-certificates curl openssl jq git rsync file binutils musl-tools postgresql-client \
    && rm -rf /var/lib/apt/lists/*
COPY --from=dockercli /usr/local/bin/docker /usr/local/bin/docker
COPY --from=dockercli /usr/local/libexec/docker/cli-plugins/docker-buildx /usr/local/libexec/docker/cli-plugins/docker-buildx
RUN rustup component add rustfmt clippy
# The static release target is only needed (and only added) in the amd64 image.
RUN if [ "$TARGETARCH" = amd64 ]; then rustup target add x86_64-unknown-linux-musl; fi
# Pinned and checksum verified, for the container's own architecture (like ci.yml does for x86_64).
RUN set -eu; \
    case "$TARGETARCH" in amd64) arch=x86_64 ;; arm64) arch=arm64 ;; *) echo "unsupported $TARGETARCH"; exit 1 ;; esac; \
    archive="railpack-v${RAILPACK_VERSION}-${arch}-unknown-linux-musl.tar.gz"; \
    base="https://github.com/railwayapp/railpack/releases/download/v${RAILPACK_VERSION}"; \
    cd /tmp; curl -sfLO "${base}/${archive}"; curl -sfLO "${base}/checksums.txt"; \
    grep " ${archive}\$" checksums.txt | sha256sum -c -; \
    mkdir unpacked; tar -xzf "$archive" -C unpacked; \
    install "$(find unpacked -type f -name railpack | head -n 1)" /usr/local/bin/railpack; \
    rm -rf /tmp/*; railpack --version
