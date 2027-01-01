# music-radar — Rust port (rust-anything)

The Node playback server (`server.mjs` + `playback.mjs` + `kwDES.mjs`, the "音乐雷达：完整音频核验
本地版" backend on http://127.0.0.1:18772/) rewritten in Rust with the `rust-anything`
whole-app workflow. The original files stay in the repository as reference; the Rust app is
`rust/app`.

## Layout

| Path | What it is |
| --- | --- |
| `DECISIONS.md` | ADRs: scope, equivalence bar, dependencies, units, recording bar, targets, cut-over |
| `GLOSSARY.md` | Original terms → Rust names |
| `MAP.md` / `PORT_MAP.md` | The plan, claims and (generated) the measured state per unit |
| `HANDOFF.md` | State at the last checkpoint, next steps |
| `RULES.md` | Behavior corrections the port must keep (`rust-anything rules`) |
| `research/` | Primary-source notes (dependencies, Kuwo DES) |
| `app-cases/` | Whole-app HTTP recording: `inputs.jsonl`, `http/<case>.toml` + `.body`, `replay-report.md` |
| `kwdes-rs/` | Unit crate for `kwDES.mjs` (napi bridge): `src/port.rs`, `cases.jsonl` (151 cases) |
| `playback-rs/` | Unit crate for `playback.mjs` (napi bridge): `src/port.rs`, `cases.jsonl` |
| `app/` | Front door → lifted pure Rust app: `src/units/playback.rs` is the HTTP glue, `index.html` is embedded |
| `cutover.sh` | Interactive cut-over / rollback helper |

## Build and run (pure Rust app)

```sh
cargo build --release --manifest-path rust/app/Cargo.toml
PORT=18772 MUSIC_CACHE=/root/workspace/run/music-playback-research/verified-cache \
  rust/app/target/release/server
```

Environment (same as the Node server, ADR-004): `PORT` (default `18772`), `HOST` (default
`0.0.0.0`), `MUSIC_CACHE` (default `/root/workspace/run/music-playback-research/verified-cache`).
`ffprobe` and `ffmpeg` must be on `PATH` (ADR-005) — the audio verification is the original's
external-tool pipeline, not reimplemented.

## Proof

- `rust-anything app replay .` — the deterministic HTTP surface (47 cases) against the original
  or the build (`--build rust/app/target/release/server`).
- `rust-anything gate rust/kwdes-rs` / `rust-anything gate rust/playback-rs` — recorded unit
  cases, fmt, clippy, tests, size, held-out inputs.
- `cargo test --manifest-path rust/playback-rs/Cargo.toml` — mock-upstream tests for the network
  paths (official metadata, Kuwo search/lyric, cache hit, `getMedia`).

### Toolchain note (iSH / Alpine musl)

The unit test harness loads the napi module (`<crate>.node`) into Node. On a musl host the
`cdylib` crate type is dropped unless the static C runtime is turned off, so builds of the bridge
crates run with:

```sh
RUSTFLAGS="-C target-feature=-crt-static" CARGO_PROFILE_RELEASE_LTO=off rust-anything build rust/kwdes-rs
```

The app crate itself builds as an ordinary (static) musl binary.

## iOS (since 2026-12-19, ADR-027)

The iOS app (`ios-standalone/App`) links `rust/musicradar-ios` (`libmusicradar_ios.a`, static
library for `aarch64-apple-ios`) and starts the same HTTP backend in-process:
`mradar_start(18772, cache_dir)`; AVFoundation is installed as the audio probe
(`mradar_set_probe`) because iOS has no ffprobe/ffmpeg. `rust/server-core` holds the shared
router (also the iOS server's `/img` proxy). Build: `.github/workflows/ios-standalone.yml`
(workflow_dispatch) builds the Rust library, then the IPA.
