# syntax=docker/dockerfile:1.7

ARG DEBIAN_VERSION=bookworm
ARG RUST_VERSION=1.100.1

# --- Stage 1: Base build environment & compilation ---
FROM rust:${RUST_VERSION}-slim-${DEBIAN_VERSION} AS builder

# Install build dependencies
RUN apt-get update && apt-get install -y --no-install-recommends \
        musl-tools \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

# Add x86_64 musl target plus fmt/clippy for tester stage
RUN rustup target add x86_64-unknown-linux-musl && \
    rustup component add rustfmt clippy

ARG VERGEN_GIT_SHA=unknown
ARG VERGEN_GIT_BRANCH=unknown
ARG VERGEN_GIT_COMMIT_DATE=unknown
ARG VERGEN_GIT_DIRTY=false

ENV VERGEN_GIT_SHA=${VERGEN_GIT_SHA}
ENV VERGEN_GIT_BRANCH=${VERGEN_GIT_BRANCH}
ENV VERGEN_GIT_COMMIT_DATE=${VERGEN_GIT_COMMIT_DATE}
ENV VERGEN_GIT_DIRTY=${VERGEN_GIT_DIRTY}

WORKDIR /app

# Copy configuration, assets, and source files
COPY .cargo/ /app/.cargo/
COPY assets/ /app/assets/
COPY --from=libghostty / /app/assets/libghostty/
COPY examples/ /app/examples/
COPY src/ /app/src/
COPY evp_helper_tool/ /app/evp_helper_tool/
COPY xtask/ /app/xtask/
COPY Cargo.toml Cargo.lock build.rs README.md /app/

# Build release binaries (using cache mounts for cargo registries and build directories to speed up compiles)
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    set -eux; \
    cargo build --workspace --release --target x86_64-unknown-linux-musl && \
    mkdir -p /out && \
    cp target/x86_64-unknown-linux-musl/release/evp /out/evp && \
    cp target/x86_64-unknown-linux-musl/release/evp_helper_tool /out/evp_helper_tool && \
    cp target/x86_64-unknown-linux-musl/release/xtask /out/xtask

# --- Stage 2: Export final compiled binaries ---
FROM scratch AS export
COPY --from=builder /out/evp /
COPY --from=builder /out/evp_helper_tool /
COPY --from=builder /out/xtask /


# --- Stage 3: Test runner ---
FROM builder AS tester
# Copy the integration tests
COPY tests/ /app/tests/
ENV PATH="/out:${PATH}"

# Check formatting, clippy, and run tests (reusing the target cache mount)
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    set -eux; \
    cargo fmt --check && \
    cargo clippy --workspace --all-targets --target x86_64-unknown-linux-musl -- -D warnings && \
    cargo test --workspace --release --target x86_64-unknown-linux-musl --lib --bins -- --test-threads=1 && \
    cargo test --workspace --release --target x86_64-unknown-linux-musl --tests -- --test-threads=1

# Verify print-ref-script and rendering
RUN set -eux; /out/evp print-ref-script > /tmp/test.tape && /out/evp /tmp/test.tape --output /tmp/test-ci.gif
