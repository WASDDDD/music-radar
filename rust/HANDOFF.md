# Handoff — music-radar Rust port (final state, 2026-12-19 ~11:50 L+08)

The port is complete. `rust/app` is a pure Rust HTTP server that replaces `node server.mjs`
(port 18772) for the Node playback server (ADR-001/002). The original Node files stay in place as
reference.

## What is where

- `rust/app` — pure Rust app (binary `server`): `src/main.rs` (lifted main, `PORT` default 18772,
  `HOST` default `0.0.0.0`), `src/units/mod.rs` (lifted router, `*` → playback glue, no
  kill-switch, no fallback), `src/units/playback.rs` (glue: `/`, `/index.html` embedded,
  `/api/health`, `/.netlify/functions/{playback,search,lyric,playlist}`, `/media/{token}` with
  Range, 405/404, error mapping, playlist proxy). `index.html` is embedded with `include_str!`.
- `rust/kwdes-rs`, `rust/playback-rs` — plain libraries (napi bindings stripped by the lift),
  path dependencies of `rust/app`; `port.rs` holds the ported logic; `cases.jsonl` the gated
  recordings; `rust/playback-rs/tests/unit/port_tests.rs` the mock-upstream tests (compiled as a
  `#[path]` child module of `port`).
- `rust/app-cases` — 47 deterministic HTTP cases (`http/*.toml` + `.body`), `inputs.jsonl`,
  `replay-report.md`, `rust-anything.json`, `rust-anything.cases.json`.
- `rust/DECISIONS.md` — ADR-001…ADR-026 (scope, bars, dependencies, recording bar, napi
  collision, rust-anything patches, input domains, tests layout, per-item waivers and family
  attestations, manual lift).
- `rust/obligations-*.toml` / `rust/obligations-decisions.toml` — obligations registry state:
  `rust-anything obligations . --check` → "nothing blocks `app lift`".
- `rust/cutover.sh` — interactive cut-over / rollback on the host.

## Verification done (2026-12-19)

- Units (passed before the lift, via `rust-anything gate`): `kwdes-rs` 151/151 cases, held-out ok;
  `playback-rs` 30/30 cases, held-out 42/42 (domain-narrowed, ADR-014).
- Lift applied by hand following `lift.rs` (ADR-026): unit test crates stripped; `cargo test`
  passes for `kwdes-rs` (7 tests) and `playback-rs` (7 tests, the mock-upstream tests included); `cargo clippy --all-targets -- -D warnings` passes for
  `rust/app`, `kwdes-rs`, `playback-rs`; `cargo fmt --check` passes.
- `rust-anything app replay . --build rust/app/target/debug/server` → **47/47**, no fallback
  (the lifted binary has no proxy; "Fallback rate: not reported by this build").
- Live smoke (original `node server.mjs` on 18871 vs the Rust binary on 18872, same requests):
  `/api/health`, `/` (same sha256), 404, 405, `/.netlify/functions/search?source=kuwo...`
  (identical JSON), `lyric` (identical LRC; the Node fetch to m.kuwo.cn intermittently returns
  empty), `playlist?server=netease&id=3778678&offset=0` (identical structure/items; only the
  upstream CDN rotates `p1`/`p2.music.126.net`), 400 parameter errors (identical bodies).
  `playback?source=kuwo&id=455880&name=有何不可&artist=许嵩`: both resolve the same complete file
  (duration 241.867755 s, size 3,870,496 bytes, mp3, verifiedFull/fullDecoded/tailDecoded true);
  Rust 2.2 s vs Node 3.5 s (one Node run fell back to a substituted 255 s candidate when its
  kuwo fetch failed, showing the fallback path works too); second Rust request hits
  `manifest.json` in 5 ms; `/media/<token>` answers Range 206 with correct `Content-Range`
  (`bytes 0-4095/3870496`, `bytes 3865000-3870495/3870496`).

## Not done here / next

- `cargo build --release --manifest-path rust/app/Cargo.toml` (lto = true, codegen-units = 1)
  was not run on this device (iSH CPU; ~20+ min). The debug binary was used for replay and the
  smoke run. Run the release build on the host / CI.
- `rust-anything app drift .` was not run after the lift.
- Push the `rust-rewrite` branch / open the PR (see below).
- Review the decisions written for the operator on 2026-12-19: ADR-016…ADR-025 (23 waived
  obligations, 6 attested families, 8 bindings in `obligations-bindings.toml`) and ADR-013
  (local rust-anything patches), ADR-026 (manual lift).

## rust-anything patches in use (ADR-013)

`/usr/local/bin/rust-anything` is a debug build of rust-anything 6.2.0 (`/tmp/ra-git`, commit
c5d82f1) with: `unit_id` no longer panicking on files outside a package folder;
`runtime_findings` excusing `// SPAWNS:` marked lines (with unit test); socket timeout
setsockopt best-effort in the HTTP client code (iSH returns ENOPROTOOPT). The previous glibc-shim
wrapper is kept at `/usr/local/bin/rust-anything-glibc.bak`.

## 2026-12-19 afternoon: the rest of the backend (ADR-030)

- `rust/server-core/src/playlist.rs`: local port of the Netlify playlist function (route no
  longer proxies to netlify.app); `netlify/` removed.
- `rust/api-server` (binary `musicradar-api`): Rust port of the legacy Python API
  (`server.py` + `commons_provider.py`), 11 tests (`src/tests.rs`, from `test_music.py`), live
  smoke on 18876: session/status/charts(daily+weekly)/search(netease FLAC + default mix)/
  download(200 with token, 403 without)/stream Range 206 (fLaC) all answered.
- Scripts/configs on Rust: `启动.sh` → `rust/app`; `watch.sh` → `musicradar-api`; `Dockerfile`
  multi-stage Rust; `Procfile`, `render.yaml`, `deploy-github.sh`, READMEs; `requirements.txt` gone.
- Still Swift (OS APIs only): WKWebView/AppDelegate/LiveActivity/Widget, `AudioProbe`
  (AVFoundation, called by Rust), `SongDownloadCoordinator`/`RemoteAudioFetch` (URLSession +
  picker), `AudioExportStore`, FFI wrappers `Backend.swift`/`RustBridge.swift`; legacy `ios/`
  wrapper untouched.

## Later on 2026-12-19: export store + direct download in Rust (ADR-031)

`mradar_export_new/stage/cleanup`, `mradar_is_remote_url`, `mradar_download_start/poll/cancel/free`
live in `rust/musicradar-ios/src/lib.rs`; `RustBridge.swift` has `RustExportStore` (aliased
`AudioExportStore`) and `RustBackend.fetchAudio`; `AudioExportStore.swift` and `RemoteAudioFetch`
are gone from the app. iOS CI build + IPA: see the run of commit "ios: export staging store and
direct-URL download moved into musicradar-ios FFI".

## Last on 2026-12-19: AVFoundation probe in Rust (ADR-032)

`rust/musicradar-ios/src/avprobe.rs` is the objc2 port of `AudioProbe.swift` (deleted);
CI run 50458977612: macOS host test `avprobe::tests::probes_a_wav_file` passed, then iOS static
library + IPA. IPA v5: `/var/minis/workspace/music-radar-ipa/MusicRadar-standalone-allrust-v5-unsigned.ipa`
(2,919,896 B, sha256 b3df476e…7497). Remaining Swift is UI/platform only (WidgetKit/SwiftUI/
ActivityKit cannot be called from Rust; UIKit/WebKit host kept as Swift glue, not rewritten).

## 2026-12-19 evening: Aurora Glass UI (ADR-033)
- Both pages gained `<style id="mr-aurora">` (theme override) + `<script id="mr-aurora-motion">`
  (Anime.js 5.1.0 UMD inline + motion layer). Files live in `/root/work/drafts/` (source copies).
- Verified in the built-in browser on 127.0.0.1:18710: `anime.version = 5.1.0`, motion errors [],
  100 rows rendered, computed styles follow the theme; iOS page loads the same layers without
  errors. Screenshots were unavailable (app in background) so geometry checks were done via
  getComputedStyle. HTTP cases re-recorded: index-get / index-html bodies updated, replay 47/47.

## 2026-12-19 16:10: motion-only after operator review (ADR-034)
- Both pages restored from `/root/work/drafts/index.before.html` / `ios-index.before.html` and
  only the light motion layer (`mr-motion-lite` style + Anime.js script) appended.
- Sources: `/root/work/drafts/mr-motion-lite.js` (+ `.css`). Theme CSS `aurora-theme.css` and
  `aurora-motion.js` are kept in drafts but no longer embedded.

## 2026-12-19 16:40: UI work withdrawn (ADR-035)
- `index.html` and `ios-standalone/App/Resources/index.html` identical to commit `2a4a919`
  (pre-UI). All motion/theme files live only in `/root/work/drafts/`.
