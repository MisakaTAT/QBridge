# syntax=docker/dockerfile:1

FROM --platform=$BUILDPLATFORM alpine:3.21 AS prep

RUN apk add --no-cache ca-certificates tzdata \
    && mkdir -p /rootfs/app/data /rootfs/tmp /rootfs/etc/ssl/certs /rootfs/usr/share \
    && chmod 1777 /rootfs/tmp \
    && cp /etc/ssl/certs/ca-certificates.crt /rootfs/etc/ssl/certs/ca-certificates.crt \
    && cp -r /usr/share/zoneinfo /rootfs/usr/share/zoneinfo

FROM scratch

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

COPY --from=prep /rootfs/ /
COPY --chmod=0755 ${TARGETARCH}/qbridge /usr/local/bin/qbridge
COPY qbridge.example.toml /app/qbridge.example.toml

WORKDIR /app

EXPOSE 5700 5780 8080

ENTRYPOINT ["/usr/local/bin/qbridge"]
CMD ["--config", "/app/data/qbridge.toml"]
