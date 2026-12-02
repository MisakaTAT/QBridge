# syntax=docker/dockerfile:1

# CI 发布专用：直接打包 release.yml 产出的 amd64 / arm64 静态 musl 二进制
FROM alpine:3.21

ARG TARGETARCH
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

RUN apk add --no-cache ca-certificates tzdata \
    && mkdir -p /app/data

COPY ${TARGETARCH}/qbridge /usr/local/bin/qbridge
COPY qbridge.example.toml /app/qbridge.example.toml

RUN chmod +x /usr/local/bin/qbridge

EXPOSE 5700 5780 8080

ENTRYPOINT ["/usr/local/bin/qbridge"]
CMD ["--config", "/app/data/qbridge.toml"]
