FROM rust:1-alpine AS builder

ARG QBRIDGE_VERSION=0.0.0-dev
ENV QBRIDGE_VERSION=${QBRIDGE_VERSION}

WORKDIR /build

RUN apk add --no-cache build-base pkgconf tzdata

COPY Cargo.toml Cargo.lock qbridge.example.toml ./
COPY crates/ crates/

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    TARGET="$(rustc -vV | awk '/^host:/{print $2}')" \
    && RUSTFLAGS="-C target-feature=+crt-static" \
       cargo build --release --locked --target "${TARGET}" -p qbridge \
    && strip --strip-all "target/${TARGET}/release/qbridge" \
    && cp "target/${TARGET}/release/qbridge" /usr/local/bin/qbridge

FROM scratch AS runtime

ARG QBRIDGE_VERSION=0.0.0-dev

LABEL org.opencontainers.image.title="QBridge" \
      org.opencontainers.image.description="QQ Official Bot <-> OneBot v11 protocol bridge" \
      org.opencontainers.image.source="https://github.com/MisakaTAT/QBridge" \
      org.opencontainers.image.licenses="AGPL-3.0-only" \
      org.opencontainers.image.version="${QBRIDGE_VERSION}"

ENV QBRIDGE_WEB_ENABLED=true \
    QBRIDGE_WEB_BIND=0.0.0.0:5780

COPY --from=builder --chmod=0755 /usr/local/bin/qbridge /usr/local/bin/qbridge
COPY --from=builder /build/qbridge.example.toml /app/qbridge.example.toml
COPY --from=builder /usr/share/zoneinfo /usr/share/zoneinfo

WORKDIR /app

EXPOSE 5700 5780 8080

HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/qbridge", "--healthcheck", "--config", "/app/data/qbridge.toml"]

ENTRYPOINT ["/usr/local/bin/qbridge"]
CMD ["--config", "/app/data/qbridge.toml"]
