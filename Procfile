release: cargo build --release --manifest-path rust/api-server/Cargo.toml && cp rust/api-server/target/release/musicradar-api .
web: ./musicradar-api --host 0.0.0.0 --port ${PORT:-8080}
