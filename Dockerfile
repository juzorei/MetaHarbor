# syntax=docker/dockerfile:1

# ---- Build stage -----------------------------------------------------------
FROM rust:1-bookworm AS builder

WORKDIR /build
COPY Cargo.toml Cargo.lock README.md ./
COPY src ./src
RUN cargo build --release --locked

# ---- Runtime stage ---------------------------------------------------------
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --system --gid 10001 metaharbor \
    && useradd --system --uid 10001 --gid metaharbor --home-dir /home/metaharbor \
       --create-home --shell /usr/sbin/nologin metaharbor

COPY --from=builder /build/target/release/metaharbor /usr/local/bin/metaharbor

USER metaharbor

# Inside the container the server must listen on all interfaces.
ENV METAHARBOR_LISTEN=0.0.0.0:8080
EXPOSE 8080

HEALTHCHECK --interval=30s --timeout=3s --start-period=5s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8080/health || exit 1

ENTRYPOINT ["metaharbor"]
CMD ["serve"]
