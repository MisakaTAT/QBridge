# syntax=docker/dockerfile:1

# ---- 编译阶段（用于本地从源码构建：docker build -t qbridge .）----
FROM rust:1-bookworm AS builder

ARG QBRIDGE_VERSION=0.0.0-dev
ENV QBRIDGE_VERSION=${QBRIDGE_VERSION}

WORKDIR /build

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        pkg-config \
    && rm -rf /var/lib/apt/lists/*

COPY Cargo.toml Cargo.lock qbridge.example.toml ./
COPY crates/ crates/

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked -p qbridge \
    && strip --strip-all target/release/qbridge \
    && cp target/release/qbridge /usr/local/bin/qbridge

# ---- 运行阶段 ----
FROM debian:bookworm-slim AS runtime

ARG QBRIDGE_VERSION=0.0.0-dev

LABEL org.opencontainers.image.title="QBridge" \
      org.opencontainers.image.description="QQ Official Bot <-> OneBot v11 protocol bridge" \
      org.opencontainers.image.source="https://github.com/MisakaTAT/QBridge" \
      org.opencontainers.image.licenses="AGPL-3.0-only" \
      org.opencontainers.image.version="${QBRIDGE_VERSION}"

ENV TZ=Asia/Shanghai \
    RUST_LOG=info \
    QBRIDGE_WEB_ENABLED=true \
    QBRIDGE_WEB_BIND=0.0.0.0:5780

WORKDIR /app

RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        tzdata \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /app/data

COPY --from=builder /usr/local/bin/qbridge /usr/local/bin/qbridge
COPY --from=builder /build/qbridge.example.toml /app/qbridge.example.toml

EXPOSE 5700 5780 8080

ENTRYPOINT ["/usr/local/bin/qbridge"]
CMD ["--config", "/app/data/qbridge.toml"]
