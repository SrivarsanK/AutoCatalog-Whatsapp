# Multi-stage lean production Docker build for AutoCatalog-Whatsapp
FROM rust:slim-bookworm AS builder

WORKDIR /app

# Cache dependencies cleanly across builds
COPY Cargo.toml Cargo.lock ./
RUN mkdir -p src assets \
    && printf 'fn main() {}\n' > src/main.rs \
    && printf '' > src/lib.rs \
    && cargo build --release --locked \
    && rm -rf src target/release/autocatalog target/release/deps/autocatalog*

# Build final release binary with embedded simulator assets
COPY src ./src
COPY assets ./assets
RUN touch src/main.rs src/lib.rs \
    && cargo build --release --locked --bin autocatalog

FROM debian:bookworm-slim AS runtime

RUN groupadd --system app && useradd --system --gid app --home-dir /data --create-home app

WORKDIR /data
COPY --from=builder /app/target/release/autocatalog /usr/local/bin/autocatalog

USER app

ENV HOST=0.0.0.0 \
    PORT=3000 \
    DB_PATH=/data/autocatalog.db \
    LOG_FORMAT=json

EXPOSE 3000

ENTRYPOINT ["/usr/local/bin/autocatalog"]
