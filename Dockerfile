# 音乐雷达 · 可直接云端部署的容器镜像
# 后端是 Rust 重写版（rust/api-server，二进制 musicradar-api），SQLite 内置（bundled）。
FROM rust:1-bookworm AS build
WORKDIR /src
COPY rust/api-server/Cargo.toml rust/api-server/Cargo.lock rust/api-server/
COPY rust/api-server/src rust/api-server/src
COPY index.html manifest.webmanifest icon.svg /src/
RUN cargo build --release --manifest-path rust/api-server/Cargo.toml

FROM debian:bookworm-slim
WORKDIR /app
COPY --from=build /src/rust/api-server/target/release/musicradar-api /app/musicradar-api
COPY index.html manifest.webmanifest icon.svg /app/
RUN mkdir -p /data
ENV HOST=0.0.0.0 \
    PORT=8080 \
    MUSICRADAR_DB=/data/music.sqlite3
EXPOSE 8080
CMD ["/app/musicradar-api"]
