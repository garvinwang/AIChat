# syntax=docker/dockerfile:1
FROM rust:1-slim-bookworm AS builder
WORKDIR /app
# The crate embeds SQL migrations (`rust/migrations`) and the base schema via include_str!
COPY rust ./rust
COPY infra/postgres/init ./infra/postgres/init
WORKDIR /app/rust
RUN cargo build --release --bin smart-server

FROM rust:1-slim-bookworm
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*
WORKDIR /app
COPY --from=builder /app/rust/target/release/smart-server /usr/local/bin/smart-server
ENV API_HOST=0.0.0.0 \
    API_PORT=3100 \
    SMART_DRAIN_TIMEOUT_SEC=120 \
    SMART_ROLLOUT_TIMEOUT_SEC=45
EXPOSE 3100
CMD ["smart-server", "--mode", "supervisor"]
