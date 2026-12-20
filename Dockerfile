# syntax=docker/dockerfile:1
FROM rust:1.100.1-trixie@sha256:a3425cc9e3be1e8aca3742fa9d3e149779c8c53f444da067f6747d5d0d6af882 AS builder
WORKDIR /app
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY db ./db
COPY ob_common ./ob_common
COPY ob_lib ./ob_lib
COPY ob_core ./ob_core
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked -p ob_core && cp target/release/ob_core /ob_core

FROM debian:trixie-slim@sha256:353279db7fe205451ab3aaf24621c31ce51c344b72fc8a1e9e8003dc03833747
RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --system --no-create-home --shell /usr/sbin/nologin obscape \
    && install -d -o obscape -g obscape /home/obscape
COPY --from=builder /ob_core /usr/local/bin/ob_core
ENV OBSISTENT_CONFIG=/home/obscape
USER obscape
EXPOSE 11080
ENTRYPOINT ["/usr/local/bin/ob_core"]
