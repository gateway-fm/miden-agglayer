# Pinned to the workspace toolchain (rust-toolchain.toml / Cargo.toml
# rust-version = 1.100.1), not a floating nightly: on 2026-10-13 the day's
# nightly (1.101.0-nightly e9bbadf68) ICE'd in `check_well_formed` compiling
# p3-goldilocks 0.8.0, which broke every image build (release.yml included)
# with no change on our side. Bump this together with rust-toolchain.toml.
FROM rust:1.100.1-slim-trixie AS builder

# Refresh Cargo's native trust store before fetching dependencies. Debian's
# DSA-6572-1 removes the roots that trust the compromised eMudhra CAs.
# DSA-6582-1 fixes Brotli's decoder overflow (CVE-2026-111497); refresh the
# native library before Cargo fetches dependencies, and enforce the fixed floor.
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates libbrotli1 \
    && dpkg --compare-versions "$(dpkg-query -W -f='${Version}' ca-certificates)" ge 20250419+deb13u1 \
    && dpkg --compare-versions "$(dpkg-query -W -f='${Version}' libbrotli1)" ge 1.1.0-2+deb13u1 \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /usr/src/app

# copy sources
COPY src src
COPY axum-jrpc axum-jrpc
COPY migrations migrations
COPY Cargo.* .

# build
ENV CARGO_REGISTRIES_CRATES_IO_PROTOCOL=sparse
RUN mkdir bin
RUN \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/src/app/target \
    cargo build --locked --profile=release --features=postgres --bin=miden-agglayer-service --bin=bridge-out-tool --bin=bridge-autoclaim \
    && cp target/release/miden-agglayer-service bin/miden-agglayer-service \
    && cp target/release/bridge-out-tool bin/bridge-out-tool \
    && cp target/release/bridge-autoclaim bin/bridge-autoclaim

# Named so release.yml can mark this stage uncached (`no-cache-filters`). The
# `apt-get upgrade` below is what carries Debian security updates into the
# image, and its buildx cache key is the instruction text (never changes) plus
# the debian:trixie-slim digest — so while the base digest sits still, every
# release after the first restores this layer from the gha cache and reships
# the same package versions.
FROM debian:trixie-slim AS runtime

RUN apt-get update && apt-get upgrade -y && apt-get install -y --no-install-recommends \
    ca-certificates \
    curl \
    libbrotli1 \
    && dpkg --compare-versions "$(dpkg-query -W -f='${Version}' ca-certificates)" ge 20250419+deb13u1 \
    && dpkg --compare-versions "$(dpkg-query -W -f='${Version}' libbrotli1)" ge 1.1.0-2+deb13u1 \
    && rm -rf /var/lib/apt/lists/*

COPY --from=builder /usr/src/app/bin/miden-agglayer-service /usr/local/bin/
COPY --from=builder /usr/src/app/bin/bridge-out-tool /usr/local/bin/
COPY --from=builder /usr/src/app/bin/bridge-autoclaim /usr/local/bin/
COPY LICENSE-APACHE LICENSE-MIT /usr/share/licenses/miden-agglayer/
COPY axum-jrpc/LICENSE /usr/share/licenses/miden-agglayer/LICENSE-axum-jrpc-MIT
RUN mkdir -p /var/lib/miden-agglayer-service

# 8546 - JSON-RPC HTTP
EXPOSE 8546

ENTRYPOINT ["miden-agglayer-service"]
# chain_id and network_id read from CHAIN_ID / NETWORK_ID env vars (clap env support)
CMD [ \
    "--miden-node=http://miden-node-001:57291", \
    "--miden-store-dir=/var/lib/miden-agglayer-service", \
    "--port=8546" \
]
