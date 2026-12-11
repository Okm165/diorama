# Diorama images: multi-stage build, slim runtime with curl for smoke tests.
#
# One Dockerfile, one binary per image: `--build-arg BIN=<package>` selects
# which workspace binary to build (diorama-chain-engine, diorama-venue-service,
# diorama-pool-keeper and diorama-cctp-bridge). The runtime
# entrypoint is a symlink to it. `diorama-ast-scope` (the AST gate) ships no image, but its manifest is still copied: cargo resolves
# the whole workspace before building one package.
#
# Base images are pinned to the latest stable releases by tag *and* digest, so a
# rebuilt image is reproducible and no tag can silently move under us.
FROM docker.io/library/rust:1.99.1-slim-trixie@sha256:e6cd1d294a300601eaaa4a294b337e5f0826f427fb2d481e9f76e69e7981e244 AS builder
ARG BIN=diorama-chain-engine
# The compile's parallelism, the host's to bound (`make build BUILD_JOBS=`): each
# rustc job holds its own memory, so fewer jobs is a smaller peak.
ARG CARGO_BUILD_JOBS=3
ENV CARGO_BUILD_JOBS=${CARGO_BUILD_JOBS}
# Hosts without an IPv6 route (this one): crates.io resolves AAAA first and
# cargo's libcurl fails instantly on the unreachable v6 address. Prefer IPv4.
RUN echo 'precedence ::ffff:0:0/96 100' >> /etc/gai.conf
WORKDIR /src

# Dependency layer: build stub members first so `cargo build` caches all deps.
# Cargo.lock is copied and --locked is used so the image builds the exact
# dependency set pinned in the repo (no silent re-resolution, and a stale lock
# fails the build instead of drifting). Every workspace member needs its
# manifest copied and an empty src entry point created here too.
COPY Cargo.toml Cargo.lock ./
COPY crates/anvil/Cargo.toml crates/anvil/
COPY crates/cctp/Cargo.toml crates/cctp/
COPY crates/chain/Cargo.toml crates/chain/
COPY crates/config/Cargo.toml crates/config/
COPY crates/devnet/Cargo.toml crates/devnet/
COPY crates/follow/Cargo.toml crates/follow/
COPY crates/hyperliquid/Cargo.toml crates/hyperliquid/
COPY crates/lighter/Cargo.toml crates/lighter/
COPY crates/market/Cargo.toml crates/market/
COPY crates/pools/Cargo.toml crates/pools/
COPY crates/venues/Cargo.toml crates/venues/
COPY bins/diorama-ast-scope/Cargo.toml bins/diorama-ast-scope/
COPY bins/diorama-cctp-bridge/Cargo.toml bins/diorama-cctp-bridge/
COPY bins/diorama-chain-engine/Cargo.toml bins/diorama-chain-engine/
COPY bins/diorama-pool-keeper/Cargo.toml bins/diorama-pool-keeper/
COPY bins/diorama-venue-service/Cargo.toml bins/diorama-venue-service/
RUN for d in crates/anvil crates/cctp crates/chain crates/config crates/devnet crates/follow crates/hyperliquid crates/lighter crates/market crates/pools crates/venues; do \
      mkdir -p "$d/src" && : > "$d/src/lib.rs"; \
    done \
    && for d in bins/diorama-ast-scope bins/diorama-cctp-bridge bins/diorama-chain-engine bins/diorama-pool-keeper bins/diorama-venue-service; do \
      mkdir -p "$d/src" && echo 'fn main() {}' > "$d/src/main.rs"; \
    done \
    && cargo build --release --locked -p ${BIN} \
    && rm -rf crates bins

# Source layer: real sources; touch them so cargo does not trust the stub
# artifacts' mtimes (COPY preserves the build context's mtimes).
COPY crates ./crates
COPY bins ./bins
# The config crate embeds the defaults layer (`include_str!`), so the image
# build needs it beside the sources (found by a local podman build: every
# image failed here — `config/defaults.toml` was never copied).
COPY config ./config
RUN find crates bins -name '*.rs' -exec touch {} + \
    && cargo build --release --locked -p ${BIN}

FROM docker.io/library/debian:13.7-slim@sha256:62bd423aeee912639ca8ee681c2b762cb3e25137e0a92b20be455898a9f034ad
ARG BIN=diorama-chain-engine
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl jq \
    && rm -rf /var/lib/apt/lists/*
COPY --from=builder /src/target/release/${BIN} /usr/local/bin/${BIN}
RUN ln -s /usr/local/bin/${BIN} /usr/local/bin/entrypoint
# JSON logs by default in-cluster (kubectl-friendly, one line per event).
ENV DIORAMA_LOG_JSON=1
ENTRYPOINT ["/usr/local/bin/entrypoint"]
