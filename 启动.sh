#!/usr/bin/env bash
# 音乐雷达 · Rust 版启动脚本（原来的 Node 版已由 rust/app 重写，见 rust/README.md）。
# 需要：ffmpeg、ffprobe（音频核验）与 cargo（首次会构建 release 二进制）。
set -euo pipefail
cd "$(dirname "$0")"
for tool in ffmpeg ffprobe cargo; do
  if ! command -v "$tool" >/dev/null 2>&1; then
    printf '缺少依赖：%s。需要 Rust(cargo) 与 ffmpeg/ffprobe。\n' "$tool" >&2
    exit 1
  fi
done
BIN="${MUSICRADAR_BIN:-rust/app/target/release/server}"
if [ ! -x "$BIN" ]; then
  cargo build --release --manifest-path rust/app/Cargo.toml
fi
exec "$BIN"
