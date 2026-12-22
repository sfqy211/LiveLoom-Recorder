# 阶段 1：构建内嵌静态 Web 控制台
FROM node:22-alpine AS web
WORKDIR /web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web/ ./
RUN npm run build

# 只在构建机下载模型及当前 CPU 架构的静态 FFmpeg。
FROM rust:1-bookworm AS audio
WORKDIR /assets
COPY packaging/audio/ packaging/audio/
COPY packaging/linux-assets.py packaging/
RUN python3 packaging/linux-assets.py /bundle --arch "$(uname -m)"

# 阶段 2：编译纯 Rust 后端（将 web/dist 直接嵌入二进制，运行时无需 Node 或外部 Web 服务器）
FROM rust:1-bookworm AS build
WORKDIR /src
COPY Cargo.toml Cargo.lock ./
COPY src ./src
COPY --from=web /web/dist ./web/dist
RUN cargo build --release --locked

# 阶段 3：极简运行镜像（适合 1Panel / 宝塔 / 群晖 / NAS 一键部署）
FROM debian:bookworm-slim
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates tzdata libstdc++6 \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 liveloom \
    && useradd --uid 10001 --gid 10001 --create-home --shell /usr/sbin/nologin liveloom \
    && mkdir -p /data \
    && chown -R liveloom:liveloom /data

COPY --from=audio /bundle/ /opt/liveloom/
COPY --from=build /src/target/release/liveloom-recorder /opt/liveloom/liveloom-recorder
RUN ln -s /opt/liveloom/liveloom-recorder /usr/local/bin/liveloom-recorder

USER liveloom
WORKDIR /data
VOLUME ["/data"]
EXPOSE 19610

ENV TZ=Asia/Shanghai \
    LIVELOOM_HOST=0.0.0.0 \
    LIVELOOM_PORT=19610 \
    LIVELOOM_CONTAINER=1

ENTRYPOINT ["liveloom-recorder", "--state", "/data"]
CMD ["serve", "--host", "0.0.0.0", "--port", "19610"]
