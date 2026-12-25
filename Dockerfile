# Multi-stage Dockerfile for the muundo code-analysis engine.
#
# TOOLCHAIN POLICY — read before bumping.
#
# The image tag is PINNED, and pinned to the same Rust the CI workflow resolves
# (`dtolnay/rust-toolchain@stable`) at the time of the bump. `rust:latest`
# floats: the image a build pulls today is not the one it pulled last week, so
# a green build proves nothing about the next one and a toolchain regression
# arrives unannounced, in a run nobody changed.
#
# To bump: pick the new version deliberately, change RUST_VERSION here AND the
# `image:` in docker-compose.test.yml, run the full suite, and say in the commit
# why the bump was wanted. The same applies to CARGO_WATCH_VERSION below.
ARG RUST_VERSION=1.97.1
ARG CARGO_WATCH_VERSION=8.5.3

# Stage 1: Builder
FROM rust:${RUST_VERSION} AS builder

WORKDIR /workspace

# Install build dependencies
RUN apt-get update && apt-get install -y \
    pkg-config \
    libssl-dev \
    && rm -rf /var/lib/apt/lists/*

# Copy workspace files
COPY Cargo.toml Cargo.lock ./
COPY core ./core
COPY cli ./cli
COPY server ./server
COPY mcp ./mcp
COPY python ./python

# Build the project (with PyO3 ABI3 compatibility)
RUN PYO3_USE_ABI3_FORWARD_COMPATIBILITY=1 cargo build --release --workspace

# Stage 2: Development/Testing
FROM rust:${RUST_VERSION}

# Re-declared: an ARG before the first FROM is out of scope inside a stage.
ARG CARGO_WATCH_VERSION

WORKDIR /workspace

# Install development dependencies
RUN apt-get update && apt-get install -y \
    pkg-config \
    libssl-dev \
    curl \
    && rm -rf /var/lib/apt/lists/* \
    && cargo install cargo-watch --version ${CARGO_WATCH_VERSION} --locked

# Set PyO3 environment for ABI3 forward compatibility
ENV PYO3_USE_ABI3_FORWARD_COMPATIBILITY=1

# Copy built artifacts from builder
COPY --from=builder /workspace/target ./target
COPY --from=builder /workspace/Cargo.toml Cargo.lock ./
COPY --from=builder /workspace/core ./core
COPY --from=builder /workspace/cli ./cli
COPY --from=builder /workspace/server ./server
COPY --from=builder /workspace/mcp ./mcp
COPY --from=builder /workspace/python ./python

# Default command: sleep for exec mode
CMD ["sleep", "infinity"]
