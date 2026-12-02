# syntax=docker/dockerfile:1

FROM rust:1-alpine AS builder

ARG QBRIDGE_VERSION=0.0.0-dev
ENV QBRIDGE_VERSION=${QBRIDGE_VERSION}

WORKDIR /build

RUN apk add --no-cache build-base pkgconf ca-certificates tzdata \
    && mkdir -p /rootfs/app/data /rootfs/tmp /rootfs/etc/ssl/certs /rootfs/usr/share \
    && chmod 1777 /rootfs/tmp \
    && cp /etc/ssl/certs/ca-certificates.crt /rootfs/etc/ssl/certs/ca-certificates.crt \
    && cp -r /usr/share/zoneinfo /rootfs/usr/share/zoneinfo

COPY Cargo.toml Cargo.lock qbridge.example.toml ./
COPY crates/ crates/

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    RUSTFLAGS="-C target-feature=+crt-static" \
    cargo build --release --locked -p qbridge \
    && strip --strip-all target/release/qbridge \
    && cp target/release/qbridge /usr/local/bin/qbridge

FROM scratch AS runtime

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

COPY --from=builder /rootfs/ /
COPY --from=builder --chmod=0755 /usr/local/bin/qbridge /usr/local/bin/qbridge
COPY --from=builder /build/qbridge.example.toml /app/qbridge.example.toml

WORKDIR /app

EXPOSE 5700 5780 8080

ENTRYPOINT ["/usr/local/bin/qbridge"]
CMD ["--config", "/app/data/qbridge.toml"]
