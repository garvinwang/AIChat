# syntax=docker/dockerfile:1
FROM rust:1-slim-bookworm AS builder
WORKDIR /app
# The crate embeds the existing SQL migrations via include_str! (relative to crate source)
COPY rust ./rust
COPY infra/postgres/init ./infra/postgres/init
COPY apps/api/src/db/migrations ./apps/api/src/db/migrations
WORKDIR /app/rust
RUN cargo build --release --bin omnidesk-server

FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /app/rust/target/release/omnidesk-server /usr/local/bin/omnidesk-server
ENV API_HOST=0.0.0.0 \
    API_PORT=3100
EXPOSE 3100
CMD ["omnidesk-server", "--mode", "serve"]
