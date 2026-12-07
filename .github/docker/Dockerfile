FROM --platform=$BUILDPLATFORM alpine:3 AS tzdata

RUN apk add --no-cache tzdata

FROM scratch

ARG TARGETARCH
ARG QBRIDGE_VERSION=0.0.0-dev

LABEL org.opencontainers.image.title="QBridge" \
      org.opencontainers.image.description="QQ Official Bot <-> OneBot v11 protocol bridge" \
      org.opencontainers.image.source="https://github.com/MisakaTAT/QBridge" \
      org.opencontainers.image.licenses="AGPL-3.0-only" \
      org.opencontainers.image.version="${QBRIDGE_VERSION}"

ENV QBRIDGE_WEB_ENABLED=true \
    QBRIDGE_WEB_BIND=0.0.0.0:5780

COPY --chmod=0755 ${TARGETARCH}/qbridge /usr/local/bin/qbridge
COPY qbridge.example.toml /app/qbridge.example.toml
COPY --from=tzdata /usr/share/zoneinfo /usr/share/zoneinfo

WORKDIR /app

EXPOSE 5700 5780 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/qbridge", "--healthcheck", "--config", "/app/data/qbridge.toml"]

ENTRYPOINT ["/usr/local/bin/qbridge"]
CMD ["--config", "/app/data/qbridge.toml"]
