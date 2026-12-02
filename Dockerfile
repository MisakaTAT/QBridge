
# syntax=docker/dockerfile:1

# ==================== 编译阶段 ====================
FROM rust:bookworm AS builder

WORKDIR /build

# 安装编译依赖
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        build-essential \
        pkg-config \
        ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# 复制项目源码
COPY . .

# 编译 Release 版本，利用 BuildKit 缓存加速后续构建
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/usr/local/cargo/git \
    --mount=type=cache,target=/build/target \
    cargo build --release --locked -p qbridge \
    && cp target/release/qbridge /usr/local/bin/qbridge

# ==================== 运行阶段 ====================
FROM debian:bookworm-slim AS runtime

LABEL org.opencontainers.image.title="QBridge" \
      org.opencontainers.image.source="https://github.com/MisakaTAT/QBridge" \
      org.opencontainers.image.licenses="AGPL-3.0-only"

ENV TZ=Asia/Shanghai \
    RUST_LOG=info

WORKDIR /app

# 安装运行依赖
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        ca-certificates \
        tzdata \
    && rm -rf /var/lib/apt/lists/*

# 复制编译产物
COPY --from=builder /usr/local/bin/qbridge /usr/local/bin/qbridge

# 保留一份默认配置模板
COPY --from=builder /build/qbridge.example.toml /app/qbridge.example.toml

# 创建数据库目录
RUN mkdir -p /app/data

# OneBot HTTP / WebSocket
EXPOSE 5700

# QQ Webhook
EXPOSE 8080

ENTRYPOINT ["/usr/local/bin/qbridge"]

CMD ["--config", "/app/qbridge.toml"]
