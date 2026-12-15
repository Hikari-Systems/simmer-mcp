FROM rust:1-bookworm AS builder

WORKDIR /app

# Dependency cache: a stub crate builds every dependency, then the real source.
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src && \
    echo 'fn main() {}' > src/main.rs && \
    echo '' > src/lib.rs && \
    cargo build --release --locked && \
    cargo test --release --locked --no-run && \
    rm -rf src

COPY src ./src
COPY static ./static
# COPY keeps the build context's mtimes, older than the stub build, so cargo
# would ship the stub. Touch the sources.
RUN find src -name '*.rs' -exec touch {} +
COPY tests ./tests
COPY config.json ./config.json
RUN cargo build --release --locked
# Architecture guards: a violation fails the image build.
RUN cargo test --release --locked --test architecture

FROM debian:bookworm-slim

WORKDIR /app

RUN apt-get update && \
    apt-get install -y --no-install-recommends ca-certificates && \
    rm -rf /var/lib/apt/lists/*

COPY --from=builder /app/target/release/simmer-mcp /app/simmer-mcp
RUN test "$(stat -c %s /app/simmer-mcp)" -gt 1000000 || { echo "/app/simmer-mcp is stub-sized" >&2; exit 1; }
COPY config.json /app/config.json

USER nobody
EXPOSE 3000

HEALTHCHECK --interval=10s --timeout=5s --start-period=15s --retries=3 \
    CMD ["/app/simmer-mcp", "healthcheck"]

CMD ["/app/simmer-mcp"]
