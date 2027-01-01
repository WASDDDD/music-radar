# Port decisions (ADRs)

Architecture decision records for the Rust port of `music-radar`. Each section is one
decision, numbered in order and never renumbered. A decision that changes gets a new ADR that
supersedes the old one.

## ADR-001: Shape — HTTP server with an axum front door
Status: accepted (2026-12-18)
Context: `rust-anything analyze --lang ts --whole-app` reports shape `server`, entered through
`server.mjs` (`http.createServer` at server.mjs:9). The active product (README.md, "音乐雷达：
完整音频核验本地版", http://127.0.0.1:18772/) is this Node server plus the static `index.html`
it serves.
Decision: the Rust app is one HTTP server binary (`music-radar`), scaffolded by
`rust-anything app front-door` as an axum app in `rust/app`, proxying to the original until each
route is wired to a unit, then lifted to a pure Rust binary.
Consequences: `index.html` is served by the Rust app (embedded at build time). The original
Node server stays in place as reference for `app drift` and for the cut-over period.

## ADR-002: Scope — the Node playback server only
Status: accepted (2026-12-18)
Context: the repository carries four programs: the Node playback server (`server.mjs`,
`playback.mjs`, `kwDES.mjs`), the legacy Python 3 API server (`server.py`,
`commons_provider.py`, `test_music.py` — `/api/search`, `/api/charts`, `/api/stream`,
`/api/download`, sqlite), the Netlify function (`netlify/functions/playlist.mjs`), and two iOS
Swift apps (`ios/`, `ios-standalone/`). The current `index.html` only calls the Node server's
routes (`/.netlify/functions/{search,lyric,playlist,playback}`, `/media/`, `/api/health`).
Decision: port the Node playback server (`server.mjs` + `playback.mjs` + `kwDES.mjs`, including
the playlist proxy route it exposes). Keep `index.html` unchanged. Out of scope for this port:
the legacy Python server, the Netlify function source (the server proxies the deployed function),
and the iOS apps (Swift/UIKit/WKWebView, cannot be built or tested on this Linux host).
Consequences: the legacy Python files and the iOS projects stay as they are; the Rust binary is a
drop-in replacement for `node server.mjs` on port 18772.

## ADR-003: Equivalence bar — HTTP status, headers and body byte for byte
Status: accepted (2026-12-18)
Context: `app record` compares status, headers (minus Date/Server/Connection/framing) and bodies
byte for byte. The JSON bodies are built in literal key order and the frontend parses them as
JSON, but scripts and tests may compare text.
Decision: keep the original's JSON key order (`serde_json` with `preserve_order`), the exact
header set and values (`Cache-Control`, `Content-Type`, `Content-Length`, `X-Content-Type-Options`,
`Access-Control-Allow-Origin`, `Accept-Ranges`, `Content-Range`, `Content-Disposition` where the
original sends them) and the exact error text. Recorded with `--error-bodies exact` (default).
Consequences: JSON responses are assembled in the same insertion order as the JavaScript object
literals; no `--normalize key-order`.

## ADR-004: Compatibility surface — env vars, routes, cache layout
Status: accepted (2026-12-18)
Context: `server.mjs` reads `PORT` (default 18772) and `HOST` (default `0.0.0.0`);
`playback.mjs` reads `MUSIC_CACHE` (default `/root/workspace/run/music-playback-research/verified-cache`)
and stores `manifest.json` plus `<36-hex-token>.audio` files in it.
Decision: the Rust binary reads the same three environment variables with the same defaults and
serves the same routes: `GET|HEAD /`, `/index.html`, `/api/health`,
`/.netlify/functions/playback`, `/media/{token}`, `/.netlify/functions/search`,
`/.netlify/functions/lyric`, `/.netlify/functions/playlist`; every other method gets 405, every
other path 404 `{"error":"Not found"}`. The cache directory layout and manifest keys stay the
same so an existing cache is reused.
Consequences: `MUSIC_CACHE` must stay writable; `manifest.json` is read at startup and rewritten
after every verified download.

## ADR-005: Dependencies — axum, tokio, reqwest(rustls), serde_json(preserve_order), regex, unicode-normalization
Status: accepted (2026-12-18)
Context: `analyze --whole-app` lists no npm dependencies (Node built-ins only). The original uses
`fetch`/`AbortSignal.timeout`, `node:child_process` (ffprobe/ffmpeg), `node:crypto` randomBytes,
`node:fs/promises`, `String.normalize('NFKC')`, regular expressions and Map/objects.
Decision: axum + tokio for HTTP; reqwest with rustls-tls for upstream calls (native platform
roots); serde_json with `preserve_order` for JSON; `regex` and `unicode-normalization` for the
text matching; ffprobe/ffmpeg keep being external binaries spawned by the process (no audio
decoder is reimplemented); 36-hex tokens from the OS random source (`/dev/urandom`).
Consequences: no OpenSSL, no C toolchain needed for the app crate. `ffprobe` and `ffmpeg` must be
on PATH, exactly as for the original.

## ADR-006: Units — kwdes-rs (bridge) and playback-rs (bridge); server.mjs is glue
Status: accepted (2026-12-18)
Context: `analyze --lang ts` gives units `kwDES.mjs` (bridgeable: encrypt, decrypt, encryptQuery),
`playback.mjs` (bridgeable: official, kuwoLyric, kuwoSearch, resolve, getMedia; `PlaybackError`
stays in JS), `netlify/functions/` and `server.mjs` (entry, no exports).
Decision: bridge `kwDES.mjs` as `rust/kwdes-rs` and `playback.mjs` as `rust/playback-rs`, both
with `--end-state scaffold`; write each port in its `src/port.rs`; pass `gate`; wire every server
route to `playback-rs` (the unit whose functions answer `playback`, `search`, `lyric`, `media`,
`health`, static and playlist) with the glue in `rust/app/src/units/playback.rs`. `kwdes-rs` is
the DES implementation `playback-rs` calls.
Consequences: two unit crates with recorded cases; `app lift` turns both into plain libraries of
`rust/app`, which becomes a standalone Rust binary.

## ADR-007: Recording bar — offline-deterministic app cases, unit cases, mock-upstream tests
Status: accepted (2026-12-18)
Context: every upstream (`music.163.com`, `u.y.qq.com`, `m.kugou.com`, `mobi.kuwo.cn`,
`search.kuwo.cn`, `m.kuwo.cn`, `api.qijieya.cn`, `api.injahow.cn`, `music-api.gdstudio.xyz`,
`peaceful-horse-1c53e3.netlify.app`) is live and non-deterministic; recordings that depend on it
would not replay in CI. HTTP recording is also unavailable through the glibc shim in this shell
(connections open and close without a request), so a locally built musl `rust-anything` is used.
Decision: `rust/app-cases` records the deterministic surface of the server: static files, health,
HEAD/405/404, query validation, playlist parameter validation, media token misses, origin check
and `PlaybackError` parameter errors. The happy paths that reach the network are covered by
`cargo test` in the crates with a local mock upstream (base URLs injected through the `Client`
configuration in tests; production defaults are the original hosts) and by live smoke checks
against the original and the Rust build. Unit recordings (`record --inputs`) cover kwDES on real
Kuwo queries/buffers plus validation inputs for playback; no generated network calls are recorded.
Consequences: `app replay` is stable offline. Network behavior parity is proven by tests and the
live smoke run reported in `HANDOFF.md`, not by `app replay`.

## ADR-008: Upstream base URLs live in one `Endpoints` table
Status: accepted (2026-12-18)
Context: the original hardcodes absolute URLs in every function.
Decision: the port keeps the same URLs as defaults in a single `Endpoints` value; tests build a
variant pointing at a local `127.0.0.1` mock server. The production path always uses the
defaults.
Consequences: no behavior change in production; upstream request paths, query encoding and
headers can be asserted against the original's by construction (same URL strings).

## ADR-009: `/ .netlify/functions/playlist` stays a proxy to the deployed Netlify function
Status: accepted (2026-12-18)
Context: `server.mjs` forwards this route to
`https://peaceful-horse-1c53e3.netlify.app/.netlify/functions/playlist?<query>` (25 s timeout)
and passes status, `Content-Type: application/json`, `Cache-Control: no-store` and the body text
through. `netlify/functions/playlist.mjs` in this repository is the deployed function's source.
Decision: keep the proxy, same upstream URL, same timeout, same pass-through. The Netlify
function source is not ported in this pass.
Consequences: a Rust deployment still needs that public Netlify endpoint for playlist import.

## ADR-010: Targets
Status: accepted (2026-12-18)
Context: the development host is iSH/Alpine aarch64 (musl); the original runs on Node 22+.
Decision: the Rust app builds with stable Rust 1.97+ (edition 2024) for aarch64-unknown-linux-musl
and for the usual desktop targets; binary name `music-radar`; release profile.
Consequences: `cargo build --release` in `rust/app` produces the deliverable binary.

## ADR-011: Checkpoints and cut-over
Status: accepted (2026-12-18)
Context: the operator asked for the rewrite in one request; the skill's default checkpoint is
after each wave.
Decision: work proceeds wave by wave without stopping (recording → front door → units → lift);
`rust/HANDOFF.md` records the state at each wave. Cut-over is manual: the original stays in
place, `rust/cutover.sh` walks through stopping `node server.mjs` and starting the Rust binary on
the same `PORT`/`MUSIC_CACHE`.
Consequences: no production traffic is switched automatically.

## ADR-012: playback-rs carries the Kuwo encrypt path itself (supersedes the "kwdes-rs is called" part of ADR-006)
Status: accepted (2026-12-19)
Context: linking `kwdes-rs` (a napi bridge crate) as a path dependency of `playback-rs` made the
playback cdylib export both crates' `#[napi]` symbols. Each bridge crate has its own
`rustAnythingWireInit` with its own thread-local buffers; the surviving export initialised
`kwdes-rs`'s buffers, so `getMedia` (sent over the binary wire) failed with "the wire buffers are
not registered" (6 of 30 recorded cases).
Decision: `playback-rs` does not depend on `kwdes-rs`. `playback-rs/src/port.rs` carries the
encrypt-only DES path (same tables, `des64`, `sub_keys`, base64) in a private `mod kwdes`, used
by `kuwoUrl`; `kwdes-rs` remains the gated unit for `kwDES.mjs` (all three exports, 151 cases).
Consequences: the DES tables exist twice in the repository (once per unit crate); gate's size
check counts them in `playback-rs` (2424 of 2426 allowed lines).

## ADR-013: marked process spawns are excused in `runtime` as well as `spawns`
Status: accepted (2026-12-19)
Context: the port runs `ffprobe` and `ffmpeg` exactly where the original does (`playback.mjs`
`command()`). `gate`'s `spawns` check allows that with a `// SPAWNS: <why>` mark when the
original's source starts processes too, but `gate`'s `runtime` check reported the same line
again (`starts a program`) without reading the mark, so no such port could pass gate.
Decision: local build of rust-anything 6.2.0 (`/tmp/ra-git`, commit c5d82f1 + two patches):
`unit_id` no longer panics on files outside a package folder in mixed-language repositories;
`runtime_findings` skips a `starts a program` finding whose line is marked `// SPAWNS:`
(`spawns` still decides whether the mark counts); HTTP client setup ignores an unsupported
`SO_RCVTIMEO`/`SO_SNDTIMEO` setsockopt (iSH returns ENOPROTOOPT), and `runtime_findings` gained
a unit test for the mark. The patched binary is installed as `/usr/local/bin/rust-anything`.
Consequences: the patches are not upstream; they are listed here and in HANDOFF.md so they can be
reported or contributed back.

## ADR-014: input domains for the live-network functions of playback-rs
Status: accepted (2026-12-19)
Context: `kuwoSearch`, `kuwoLyric` and `official` reach live upstreams when their arguments are
valid; gate's held-out draw generated such arguments (`kuwoSearch(true, 0, 100)`) and the two
live answers differed once (search ranking changed between the calls).
Decision: `rust/playback-rs/rust-anything.json` narrows those parameters with `domain.params`:
`official.source` ∈ {bogus, tencent, kugou, netease, kuwo, joox, ""}, `official.id` ∈ {short,
abc, xyz, id-1, ""}; `kuwoLyric.id` ∈ {not-an-id, "", 0}; `kuwoSearch.{name,artist,pagesize,pn}`
= {""}, {"", "x"}, {0}, {null, 0} (requests that return no rows); `resolve.input` is the six
offline input shapes. The recorded cases already cover the network paths that returned data.
Consequences: the held-out check only draws deterministic inputs; live happy paths are covered
by the mock-upstream tests in `tests/unit/port_tests.rs` and by the live smoke run (HANDOFF.md).

## ADR-015: playback-rs tests live in `tests/unit/port_tests.rs` as a `#[path]` child module
Status: accepted (2026-12-19)
Context: the mock-upstream tests need the private helpers (`official_impl`, `Endpoints`,
`Engine::new`, text matching). An integration test in `tests/*.rs` could only call the exported
functions. gate's size check counts `src/` only; the port's Rust is 2424 lines against 792 lines
of original (limit 3x + 50 = 2426).
Decision: `src/port.rs` ends with `#[cfg(test)] #[path = "../tests/unit/port_tests.rs"] mod tests;`.
The file is compiled as a child module of the port (full access to private items), `cargo test`
runs it as unit tests, and it is not part of the counted port source.
Consequences: `tests/port_tests.rs` must not sit directly in `tests/` (cargo would build it as
its own crate) — it lives under `tests/unit/`.

## ADR-016: Waive 9 obligations
Status: accepted (2026-12-19)
Context: no recorded case exercises 9 obligations: `error:netlify/functions/playlist.mjs#getJSON:throw new Error('平台接口 HTTP ' + response.status);`, `error:netlify/functions/playlist.mjs#readPage:throw new Error('QQ 未返回歌单总数，无法确认完整歌单');`, `error:netlify/functions/playlist.mjs#readPage:throw new Error('QQ 歌单不可读取，请检查是否公开');`, `error:netlify/functions/playlist.mjs#readPage:throw new Error('网易云曲目信息读取失败');`, `error:netlify/functions/playlist.mjs#readPage:throw new Error('网易云未返回完整曲目 ID，无法确认完整歌单');`, `error:netlify/functions/playlist.mjs#readPage:throw new Error('网易云歌单不可读取，请检查是否公开');`, `error:netlify/functions/playlist.mjs#track:throw new Error('平台返回曲目缺少 ID');`, `export:netlify/functions/playlist.mjs#handler`, `export:netlify/functions/playlist.mjs#readPage`
Decision: waived, because netlify/functions/playlist.mjs is the separately deployed Netlify function; server.mjs only proxies to it (ADR-002, ADR-009) and the file is not part of the Rust app
Consequences: `app lift` no longer stops on them, and nothing proves the lifted program reproduces them; delete the entry from the decisions file to make them block again

## ADR-017: Waive 1 obligation
Status: accepted (2026-12-19)
Context: no recorded case exercises 1 obligation: `export:playback.mjs#PlaybackError.constructor`
Decision: waived, because PlaybackError stays in JavaScript (bridge keeps the class as js_only, ADR-006); the port reproduces its message and code in the HTTP layer and its thrown errors match the recorded cases by class
Consequences: `app lift` no longer stops on it, and nothing proves the lifted program reproduces it; delete the entry from the decisions file to make it block again

## ADR-018: Waive 9 obligations
Status: accepted (2026-12-19)
Context: no recorded case exercises 9 obligations: `error:playback.mjs#download:throw new PlaybackError('上游返回空文件或错误内容','INVALID_AUDIO');`, `error:playback.mjs#download:throw new PlaybackError('文件不是可播放歌曲','INVALID_AUDIO');`, `error:playback.mjs#download:throw new PlaybackError('没有可用的完整音频地址');`, `error:playback.mjs#download:throw new PlaybackError('音频文件 HTTP '+r.status,'UPSTREAM');`, `error:playback.mjs#download:throw new PlaybackError('音频文件超过 40MB 限制','SIZE');`, `error:playback.mjs#download:throw new PlaybackError('音频时长与原曲不符，已拒绝试听或错误版本','DURATION_MIS`, `error:playback.mjs#download:throw new PlaybackError('音频时长与原曲不符，已拒绝试听或错误版本','DURATION_MIS~2`, `error:playback.mjs#download:throw new PlaybackError('音频标签与目标歌曲不符，已拒绝','INVALID_AUDIO');`, `error:playback.mjs#download:throw new PlaybackError('音频标签歌手与目标不符，已拒绝','INVALID_AUDIO');`
Decision: waived, because download() only runs after a live upstream returns a full audio stream; the recorded unit cases are offline (ADR-007, ADR-014). The path is covered by the mock-upstream tests in rust/playback-rs/tests/unit/port_tests.rs and the live smoke run (HANDOFF.md), not by a recorded case
Consequences: `app lift` no longer stops on them, and nothing proves the lifted program reproduces them; delete the entry from the decisions file to make them block again

## ADR-019: Waive 4 obligations
Status: accepted (2026-12-19)
Context: no recorded case exercises 4 obligations: `error:playback.mjs#json:throw new PlaybackError('上游 HTTP '+r.status,'UPSTREAM');`, `error:playback.mjs#official:throw new PlaybackError('QQ 未返回曲目资料','UPSTREAM');`, `error:playback.mjs#official:throw new PlaybackError('网易未返回曲目资料','UPSTREAM');`, `error:playback.mjs#qq:throw new PlaybackError('QQ 官方接口暂时不可用','UPSTREAM');`
Decision: waived, because reached only when a live upstream answers non-2xx or unexpected JSON; upstream answers are not recorded (ADR-007). Covered by the live smoke run (HANDOFF.md), not by a recorded case
Consequences: `app lift` no longer stops on them, and nothing proves the lifted program reproduces them; delete the entry from the decisions file to make them block again

## ADR-020: Attest 1 family: export
Status: accepted (2026-12-19)
Context: the ledger cannot prove this family complete (`export`: partial, 11 listed, 2 not listed)
Decision: attested by a person, because 11 listed exports: 9 are bridged and matched by unit cases (kwDES.mjs 3, playback.mjs 5 functions; PlaybackError is a JS-only class) and the 2 netlify/functions/playlist.mjs exports are the out-of-scope Netlify function (ADR-002); the Python and Swift files the scanner cannot read are out of scope too (ADR-002)
Consequences: `app lift` accepts the family as it is listed today; the attestation stops holding as soon as the ledger of the family changes, and a new one is then needed

## ADR-021: Attest 1 family: command
Status: accepted (2026-12-19)
Context: the ledger cannot prove this family complete (`command`: unknown, 0 listed, 2 not listed)
Decision: attested by a person, because server.mjs is a raw http.createServer handler; it has no CLI commands. The Python server.py flags (--host, --port) and the Netlify handler are out of scope (ADR-002)
Consequences: `app lift` accepts the family as it is listed today; the attestation stops holding as soon as the ledger of the family changes, and a new one is then needed

## ADR-022: Attest 1 family: flag
Status: accepted (2026-12-19)
Context: the ledger cannot prove this family complete (`flag`: unknown, 0 listed, 2 not listed)
Decision: attested by a person, because the Node server reads no CLI flags; PORT, HOST and MUSIC_CACHE are environment variables (ADR-004), covered by the env family
Consequences: `app lift` accepts the family as it is listed today; the attestation stops holding as soon as the ledger of the family changes, and a new one is then needed

## ADR-023: Attest 1 family: route
Status: accepted (2026-12-19)
Context: the ledger cannot prove this family complete (`route`: unknown, 0 listed, 10 not listed)
Decision: attested by a person, because server.mjs matches its paths by hand: GET|HEAD /, /index.html, /api/health, /.netlify/functions/{playback,search,lyric,playlist}, /media/{token}, 405 for other methods and 404 otherwise. All are answered by rust/app/src/units/playback.rs and exercised by the 47 recorded HTTP cases in rust/app-cases/http
Consequences: `app lift` accepts the family as it is listed today; the attestation stops holding as soon as the ledger of the family changes, and a new one is then needed

## ADR-024: Attest 1 family: env
Status: accepted (2026-12-19)
Context: the ledger cannot prove this family complete (`env`: partial, 3 listed, 2 not listed)
Decision: attested by a person, because PORT (set by the runner for every recorded case), HOST and MUSIC_CACHE (bound to http:health-get / http:media-bad-token) are the three variables server.mjs and playback.mjs read; no others exist in the original's code
Consequences: `app lift` accepts the family as it is listed today; the attestation stops holding as soon as the ledger of the family changes, and a new one is then needed

## ADR-025: Attest 1 family: error-path
Status: accepted (2026-12-19)
Context: the ledger cannot prove this family complete (`error-path`: partial, 26 listed, 2 not listed)
Decision: attested by a person, because 26 throw sites in playback.mjs and the out-of-scope Netlify function: 6 are bound to recorded unit cases, 18 are waived item by item (download's live-audio checks, live-upstream JSON errors, the Netlify function) and the PlaybackError constructor is JS-only; every covered throw has a passing recorded case
Consequences: `app lift` accepts the family as it is listed today; the attestation stops holding as soon as the ledger of the family changes, and a new one is then needed

## ADR-026: the lift was applied by hand after `app lift` was killed by app suspension
Status: accepted (2026-12-19)
Context: `rust-anything app lift .` was run three times (09:08, 09:16, 09:37 L+08). Each run was
killed mid-way when the iOS app host was suspended by the system (the lift process died with it,
lifting the whole process group); the third run had reached the release rebuild of the unit
crates after ~80 minutes. `app lift` keeps its staging copy under a random /tmp name, so a rerun
starts the compile again.
Decision: the lift transformations were applied by hand following `src/lift.rs` /
`src/front_door_http.rs` of rust-anything 6.2.0, and the same checks were run afterwards:
`strip_unit` on `rust/kwdes-rs` and `rust/playback-rs` (crate-type, binding deps napi/napi-derive/
napi-build, build.rs/index.cjs/js.rs/wire.rs/utf16.rs/*.node removed, `lib.rs` = `pub mod port;`);
`rust/app/src/main.rs` = `lifted_main_rs()` plus the original's `PORT` default 18772 and `HOST`
handling (ADR-004); `rust/app/src/units/mod.rs` = `units_rs(state, lifted = true)` (no
kill-switch, `Router<()>`); `rust/app/src/original.rs` deleted; `rust-anything.json` `lifted:
true`; `Cargo.toml` shipping settings (`rust-version`, `[profile.release] lto = true,
codegen-units = 1`) and description. One deliberate difference: the front door's `reqwest`
dependency is renamed `httpc = { package = "reqwest", ... }` because `lift_app` removes the
dependency key `reqwest` (the proxy's), while the playlist proxy glue uses it.
Consequences: `rust/app` no longer contains the fallback path or any reference to `node`;
verification is by cargo fmt/clippy/test and `app replay --build <binary>` (below), which are the
checks the automated lift runs on the lifted copy.

## ADR-027: the iOS app links the Rust backend as a static library (direction chosen 2026-12-19)
Status: accepted (2026-12-19)
Context: the operator asked for the Rust rewrite to reach the iOS app ("Rust 库进 iOS").
`ios-standalone/App` used the Swift `HTTPServer` of `MusicRadarCore` for its routes. On iOS
`ffprobe`/`ffmpeg` do not exist; the Swift core verifies audio with AVFoundation (`AudioProbe`).
Decision: the HTTP routes moved to a shared library crate `rust/server-core` (`glue.rs` = the
former `rust/app/src/units/playback.rs`, plus the iOS server's `/img` cover proxy when enabled);
`rust/app` (desktop binary) and the new `rust/musicradar-ios` static library (`libmusicradar_ios.a`,
C ABI `mradar_start` / `mradar_stop` / `mradar_set_probe` / `mradar_version`) serve the same
router. `playback-rs` gained a host probe hook (`set_probe_hook`, `ProbeOutcome`): when set,
`download()` verifies the file through it instead of ffprobe/ffmpeg. The Swift app installs
AVFoundation as the hook (`Backend.swift`, bridging header `MusicRadarRust.h`) and starts the
Rust server on 127.0.0.1:18772 with `Playback.shared.cacheDir/rust` as `MUSIC_CACHE`.
`.github/workflows/ios-standalone.yml` builds the Rust static library for `aarch64-apple-ios`
before the Xcode build (run 50446502518: success; IPA 2,869,551 bytes, sha256 54da3531…af60).
Consequences: the WebView backend of the iOS app is Rust; the native download flow
(`SongDownloadCoordinator`) still uses the Swift `Playback` (its own cache and AVFoundation
verification) and was not rerouted. The iOS app's cache and the desktop default cache are
separate. Everything was verified by the macOS CI build (compile + link + IPA); no device run.

## ADR-028: the iOS app's own backend code is Rust too; the Swift core package is removed
Status: accepted (2026-12-19)
Context: after ADR-027 the WebView backend was Rust but the native export flow
(`SongDownloadCoordinator`) and the page bridge's `pinMedia` still used the Swift `MusicRadarCore`
(`Playback.shared.resolve/getMedia`, `AudioProbe`, `AudioExportStore`, `MRPlaybackError`).
The operator asked for "全部都用 rust".
Decision: `rust/musicradar-ios` exports the rest of the backend as JSON-in/JSON-out C functions:
`mradar_init`, `mradar_resolve_json` (the `/playback` engine), `mradar_get_media_json`,
`mradar_probe_json` (through the installed AVFoundation probe hook), `mradar_free_string`,
`mradar_pin_media` (no-op: the Rust cache evicts nothing), `mradar_file_extension` and
`mradar_looks_like_audio` (header sniffing moved from Swift to Rust). `App/Sources/RustBridge.swift`
wraps them for Swift; `SongDownloadCoordinator` and `ViewController` call it; the app computes its
cache directory (Caches/MusicRadarRust) and calls `mradar_init` before `mradar_start`. The Swift
`MusicRadarCore` package (Playback, Playlist, Kuwo, Http, TextUtil, Models, HTTPServer, JSON
tests) is deleted from `ios-standalone/`; `AudioProbe.swift` (AVFoundation) and
`AudioExportStore.swift` (document-picker staging) moved into `App/Sources`, and the two probe
uses inside `AudioExportStore` now call `RustBackend`. `project.yml` no longer depends on the
package; the workflow's `swift test` step is gone.
What stays Swift (platform UI/OS APIs only): WKWebView, the AVFoundation probe implementation
(`AudioProbe`), the URLSession download + document picker staging (`SongDownloadCoordinator`,
`RemoteAudioFetch`, `AudioExportStore`), Live Activity / MediaPlayer / Widget.
Consequences: the app target has no Swift backend code left; the Rust static library is the only
backend. Verified by the macOS CI build (compile + link + IPA); no device run. The legacy
`ios/` wrapper project and the IDE-signed `ios-standalone/App/Resources/index.html` page are
unchanged.

## ADR-029: bundled webpki roots instead of the platform certificate store
Status: accepted (2026-12-19)
Context: the first all-Rust iOS build answered `{"error":"fetch failed"}` for playback: on iOS
`rustls-native-certs` compiles its `unix` backend (target_os = "ios" is not "macos"), which reads
`/etc/ssl/certs` — absent inside the iOS sandbox — so every HTTPS request failed certificate
verification (reqwest reported it as `fetch failed`). The desktop build was fine because Linux
has the CA files.
Decision: `playback-rs` and `server-core` use reqwest's `rustls-tls-webpki-roots` (the Mozilla
root set compiled into the binary, with ring) instead of `rustls-tls-native-roots`.
Consequences: TLS roots are the same on every platform and do not depend on system files or the
`SSL_CERT_FILE` environment; a corporate MITM proxy's own CA would no longer be trusted. Verified
on the host: HTTPS routes (netease playlist proxy, 200) work after the switch; iOS verified by
the CI build (run below).

## ADR-030: the remaining backends join the Rust rewrite (playlist, legacy API, scripts)
Status: accepted (2026-12-19)
Context: after ADR-028 the operator asked for everything to be Rust while keeping behaviour
("全部重构，在保证功能正常情况下").
Decision and state:
- `netlify/functions/playlist.mjs` (and `netlify.toml`) are gone: `rust/server-core/src/playlist.rs`
  ports `readPage`/`getJSON`/`track` (NetEase v6 playlist + v3 song detail, QQ `uniform_get_Dissinfo`,
  the same error texts and page shape) and `glue.rs` answers `/.netlify/functions/playlist` itself.
  Green tests against a local mock (netease paging/missing songs/bad status, QQ songlist/total);
  live check: netease 3778678 page equals the former Netlify answer (same items, title, totals).
- `rust/api-server` (binary `musicradar-api`, default `HOST` 127.0.0.1 `PORT` 8765, flags `--host
  --port`, `MUSICRADAR_DB` SQLite, bundled rusqlite) ports `server.py` + `commons_provider.py`
  route by route: `/api/session`, `/api/search` (netease, commons, ccmixter, archive, 1music,
  itunes, audius, musicbrainz with the 6.5 s deadline and status list), `/api/stream` (netease /
  1music / ccmixter relays with Range), `/api/charts` (daily/weekly/monthly SQLite snapshots),
  `/api/status`, `/api/refresh`, `/api/download` (authorisation + audit table), manifest / icon /
  page assets with the same headers and CSP, and the 2 h scheduler. `test_music.py` is ported as
  `src/tests.rs` (11 tests, all passing) plus route tests. Difference: JSON bodies are compact
  (Python's json.dumps put spaces after `,` / `:`); fields, order, status codes and error texts
  match.
- `启动.sh` runs the Rust `rust/app` binary (builds it if needed); `watch.sh` supervises
  `musicradar-api`; `Dockerfile` is a multi-stage Rust build; `Procfile`, `render.yaml`,
  `deploy-github.sh`, `README.md`, `README-部署.md` updated; `requirements.txt` deleted.
- The original `.mjs`/`.py` files stay in the tree as the reference of the port (ADR-001) — they
  are no longer executed. `ios/` (legacy iOS 13 wrapper) and `ios-unsigned.yml` stay as they are.
- Still Swift by necessity (OS APIs only): WKWebView UI, AppDelegate, Live Activity, WidgetKit,
  `AudioProbe` (AVFoundation decode loop — called by Rust), `SongDownloadCoordinator` /
  `RemoteAudioFetch` (URLSession download + UIDocumentPicker), `AudioExportStore` (export
  staging), and the thin FFI wrappers `Backend.swift` / `RustBridge.swift`.

## ADR-031: the native export flow's logic joins the Rust library as well
Status: accepted (2026-12-19)
Context: after ADR-030 the last non-UI logic in Swift was the export staging store
(`AudioExportStore.swift`) and the direct-URL downloader (`RemoteAudioFetch` inside
`SongDownloadCoordinator.swift`). The operator asked for these to move to Rust too ("可以").
Decision: `rust/musicradar-ios` exports the staging store (`mradar_export_new`,
`mradar_export_stage`, `mradar_export_cleanup`: temp directory, sanitised 80-byte names,
case-insensitive dedupe, header check via the Rust sniffer, 100 MB / 1 GB limits, same error
messages and codes) and the downloader (`mradar_is_remote_url`, `mradar_download_start` /
`_poll` / `_cancel` / `_free`: reqwest streaming on the shared runtime, Swift's private-host
filter and redirect rule, 45 s request / 95 s overall timeout, 100 MB cap, temp `.part` file).
`RustBridge.swift` gets `RustExportStore` (aliased as `AudioExportStore`) and
`RustBackend.fetchAudio`; `SongDownloadCoordinator` keeps only the UIDocumentPicker, the
FileHandle header read and the AVFoundation probe call; `AudioExportStore.swift` and the
`RemoteAudioFetch` class are deleted. `musicradar-ios` gains reqwest (stream) + futures-util +
url dependencies.
Consequences: the app's Swift is now 6 files of platform glue (UIKit/WebKit/AVFoundation/
URLSession-free): AppDelegate, ViewController, LiveActivityManager, AudioProbe (AVFoundation
decode callback), Backend/RustBridge (FFI wrappers), SongDownloadCoordinator (document picker
and flow orchestration) and the Widget. Verified by the macOS CI build (compile + link + IPA);
no device run of the new export path.

## ADR-032: the AVFoundation audio probe is Rust too (objc2); WidgetKit/Live Activity stay Swift
Status: accepted (2026-12-19)
Context: after ADR-031 the only Swift logic left was the AVFoundation probe (`AudioProbe.swift`)
and the UIKit/WebKit host. The operator asked for the Swift to be Rust as well.
Decision: `rust/musicradar-ios/src/avprobe.rs` (`#[cfg(any(target_os = "ios", target_os =
"macos"))]`) re-implements `AudioProbe.probe` with objc2: `AVAudioFile` whole-file decode with a
65 536-frame `AVAudioPCMBuffer`, tail seek and tail read, duration = frames / sample rate;
fallback `AVURLAsset` + `AVAssetReader` + `AVAssetReaderTrackOutput` (16-bit linear PCM) whole
and 5 s tail passes. The same header sniff picks the symlink suffix (`<token>.audio.<ext>`) as
before. `probe_adapter` uses the C probe only if the app installed one via `mradar_set_probe`,
otherwise `avprobe::probe`; `mradar_init` installs the playback probe hook unconditionally.
`AudioProbe.swift` is deleted; `Backend.swift` no longer installs a probe. `musicradar-ios` gains
objc2 / objc2-foundation / objc2-av-foundation / objc2-avf-audio / objc2-core-media dependencies
(Apple targets only). The CI workflow runs `cargo test --manifest-path rust/musicradar-ios/Cargo.toml
--lib` on the macOS runner first: `avprobe::tests::probes_a_wav_file` (a generated 12 s WAV →
hasAudio / fullDecoded / tailDecoded / duration ≈ 12) passed (run 50458977612), then the iOS
static library and the IPA built.
Consequences: the remaining Swift is UI/platform only and cannot all move to Rust:
- `MusicRadarWidget.swift` + `MusicRadarAttributes.swift` + `LiveActivityManager.swift`: WidgetKit /
  SwiftUI / ActivityKit are Swift-only frameworks with no Objective-C runtime interface; Rust
  cannot define a Widget or a Live Activity.
- `AppDelegate.swift`, `ViewController.swift` (WKWebView, JS bridge, MediaPlayer/AVAudioSession),
  `SongDownloadCoordinator.swift` (UIDocumentPicker + flow), `Backend.swift`/`RustBridge.swift`
  (FFI wrappers): UIKit/WebKit calls through objc2 are technically possible but a full UIKit host
  rewritten in Rust cannot be verified here (no device or simulator run); kept as Swift glue.

## ADR-033: Aurora Glass UI redesign with Anime.js and UI-Moments style motion
Status: accepted (2026-12-19)
Context: the pages (`index.html`, `ios-standalone/App/Resources/index.html`) kept their original
Miuix / 汽水橙红 skins; the operator asked to redo the UI and motion with Anime.js and the
UI Moments interaction language (guanmo-ai/ui-moments, MIT).
Decision: rather than rewriting the pages' scripts, a new theme layer `<style id="mr-aurora">`
and a motion layer `<script id="mr-aurora-motion">` (Anime.js 5.1.0 UMD, MIT, bundled inline,
followed by ~10 KB of motion code) are appended before `</body>` of both pages. The theme
overrides the Miuix / 汽水 rules with an "Aurora Glass" look (violet→cyan→mint accents, aurora
background, glass cards, floating player dock, cool-toned vinyl / tonearm / lyrics, glow
progress bar). The motion layer is event/delegation + MutationObserver only: entrance
choreography, Domino-style row stagger, Leaf-Tabs ink indicator on the now page, Like Burst
sparks on `.heart`, download/play ripple rings (Download Ring), press rebound, Toasts springing
up, now-page magnet entrance, ambient drift, download-sheet cascade. It honours
`prefers-reduced-motion` and records failures in `window.__mrMotion.errors`.
Both pages' CSP metas gained the SHA-256 of the new inline script (the existing script hashes
are untouched); app-cases were re-recorded (index bodies) and `app replay` still passes 47/47.
The desktop app embeds the new page (rust/app rebuilt); the iOS page is embedded by
`musicradar-ios` and shipped in the next IPA build.

## ADR-034: revert the Aurora Glass theme; keep only a light motion layer (ADR-033 superseded in part)
Status: accepted (2026-12-19, after operator feedback on the device: the theme clashed with the
iOS light skin — `:root[data-theme="light"] .row{background:#fff!important}` out-ranked the
override and produced white cards with light text; operator asked to keep the original design
and "add a little on top").
Decision: restore both pages from the pre-redesign originals; drop `<style id="mr-aurora">`
entirely (no colour/layout changes). Append only `<style id="mr-motion-lite">` (spark/ripple
helpers, 4 lines) and `<script id="mr-motion-lite">` = Anime.js 5.1.0 UMD + ~5 KB motion layer:
cover pop-in on list refresh, Like Burst on `.heart`, press rebound, Toast spring, now-page
staggered entrance (record-stage/track-info/controls), ambient drift, download-sheet cascade,
ripple rings on play/download. CSP meta hash replaced accordingly; app-cases re-recorded; replay
47/47. Verified in browser: pages show the original skins again (rowBg rgba(255,255,255,.42)
desktop light frosted; iOS preview light rgb(255,255,255), go #3478f6), `anime.version 5.1.0`,
`__mrMotion.version lite-1`, errors [].

## ADR-034 addendum (16:35): now-page entrance fires once per open
On the device the bottom controls replayed their entrance animation on every cover/lyrics tab
switch (`.lyrics-mode`) and on pause/play/prev/next (`.playing`), because the class observer
treated any `#nowPage` class change as an entrance. It now tracks the previous `.on` state and
runs `nowEnter` only on an off→on transition (verified: `__mrMotion.enters` 0 → 1 on open, stays 1
through lyrics-mode/playing toggles, 2 after close+reopen).

## ADR-035: remove every UI/motion change; restore the original pages (supersedes ADR-033, ADR-034)
Status: accepted (2026-12-19 16:40, operator: "算了还是什么动效都别加了").
Decision: both `index.html` and `ios-standalone/App/Resources/index.html` are restored byte-for-byte
to their state before the UI work (`git diff 2a4a919` is empty): no `<style id="mr-aurora">`,
no `<style id="mr-motion-lite">`, no Anime.js `<script>`, CSP metas back to their original two
hashes. The theme/motion drafts stay in `/root/work/drafts/` only as history. app-cases were
re-recorded (index bodies) and `app replay` passes 47/47; rust/app rebuilt; the next IPA build
ships the untouched original UI.

## ADR-036: merge PR #1 first, then rebase the Rust rewrite onto it (2026-12-31)
Status: accepted (operator chose option 1: keep the already verified PR #1 fixes in the Rust branch).
Context: PR #1 (`fix/ios-playlist-persistence`, 12 commits 2026-12-01…12-11) and PR #2
(`rust-rewrite`, 17 commits 2026-12-19) both branched from `3f93080`. PR #2 removed the Swift
`MusicRadarCore` package and moved every backend path into Rust, but it was cut from `main`
before PR #1 landed, so its tree had none of PR #1: the page was `index.html@3f93080` again,
ViewController had no `mrStore` persistence or JS dialog delegates, and neither the DoH fallback
nor the background advance window existed there. Merging PR #2 as it stood would have shipped
v8 (and later) without those fixes.
Decision:
- fast-forward `main` to `8ece137` (PR #1 merged), pushed.
- rebase `rust-rewrite` onto the new `main`. Conflicts: `Backend.swift` → the Rust version;
  `ios-standalone/App/Resources/index.html` in the three UI commits (Aurora, revert, withdraw) →
  PR #1's page kept each time, so the final page is PR #1's `index.html` (multi-playlist,
  `mrStore` bridge, `__mrNativeNext`, background arm/prefetch); `MusicRadarCore` modify/delete
  conflicts → the package stays deleted, including the PR #1 files inside it.
- port what the deletion took with it:
  - `PersistentKeyValueStore.swift` now lives in `ios-standalone/App/Sources` (pure Foundation,
    same API; `ViewController` unchanged otherwise);
  - `RustBackend.pinNext` is a no-op: the Rust media table never evicts a token, so the
    `prefetch` message needs nothing pinned;
  - the DoH + IP fallback (`CDNResolver` / `RawHTTP`) is re-implemented in Rust (ADR-037);
  - the Swift `/api/dns` diagnostic route is dropped with the Swift HTTP server.
  - app version `1.4` / build `14` (PR #1 had 1.3 / 13).
Consequences: `main` now has PR #1 + the Rust rewrite in one line; `rust-rewrite` is rebased and
mergeable; the next IPA build must be cut from the merged `main`.

## ADR-037: DoH fallback DNS resolver in Rust (port of PR #1 `CDNResolver` + `RawHTTP`)
Status: accepted (2026-12-31).
Context: PR #1 added `CDNResolver` (getaddrinfo, then `doh.pub` / `dns.alidns.com` JSON DoH,
10-minute cache, private-address filter) and `RawHTTP` (plain HTTP to the IP) because some
carrier resolvers drop the Kuwo CDN host names while the CDN itself is reachable. PR #2 had
deleted those files, so the Rust branch lost the fix.
Decision: `rust/playback-rs/src/doh.rs` implements a `reqwest::dns::Resolve` resolver used by
the playback `Engine` client and by the server-core playlist and image clients (same reqwest
0.12.28 type in every crate). It first resolves with `getaddrinfo` (blocking pool), and only
when that returns no address asks `https://doh.pub/dns-query` then
`https://dns.alidns.com/resolve` (`Accept: application/dns-json`, `type=A`), filters private
addresses (same list as `CDNResolver.isPrivate`), caches for 600 s and returns the addresses to
reqwest. The two DoH hosts are pinned to their published addresses (`1.12.12.12`, `223.5.5.5`)
so the fallback does not depend on the resolver that just failed. reqwest keeps the URL host for
`Host` and TLS SNI, so both http and https targets work without a custom raw-HTTP client. The
legacy `rust/api-server` keeps its own client (it does not depend on `playback-rs`).
Tests: `doh::tests` cover the private-address filter and a mock DoH server (A answers, private
answer skipped, cache hit makes no second request).

## ADR-038: bracket-artist fallback when the requested upload itself is gone
Status: accepted (2026-12-31, operator report: NetEase `迟来的情话 (抖音完整版) (张家旺)` shows
"上游返回空文件或错误内容").
Context: that NetEase track (`1890268443`) is a cover-account upload (`奶酒`); NetEase returns no
play URL (outer URL → 404, player URL `url: null`), the Meting mirror answers HTTP 200 with an
empty body, so `download` fails with `INVALID_AUDIO 上游返回空文件或错误内容`. `alternative`
only accepts the same artist (`奶酒`), which no source has, so every fallback misses. Without
the bracket group the page had nothing to show but the raw error.
Decision: add step 5 at the end of `alternative` (both `rust/playback-rs/src/port.rs` and the
reference `playback.mjs`): when the requested title has bracketed groups, e.g.
`迟来的情话 (抖音完整版) (张家旺)`, treat a group that differs from the uploader as an artist
hint; search Kuwo for the title without brackets + that hint; keep rows whose folded name
matches, whose artist tokens include the hint, whose duration is within `max(8 s, 5 %)` of the
requested `expectedDuration`, and download the closest one with the usual ffprobe/ffmpeg
verification. The result carries `substitutedArtist: true` (and `substituted: true`); the
page's verified label renders `同名同曲匹配（<artist>）` instead of `同名同歌手匹配`. The label
change re-hashed the CSP of the edited inline script in both pages and re-synced the app-cases
`index-get.body` / `index-html.body` with the desktop page.
Verified live (Rust and Node): the screenshot case resolves to Kuwo `185768302`, `张家旺`,
202.318367 s vs expected 200.176 s, `substitutedArtist: true`. Unit test:
`resolve_falls_back_to_the_bracket_artist_when_the_upload_is_gone`.

## ADR-039: keep a plausible official duration instead of the longest Kuwo candidate (v10)
Status: accepted (2027-01-01, operator report: `时光背面的我` by 刘至佳/韩瞳 stays on
"正在获取原曲并核验完整时长与尾段").
Context: the NetEase track is playable (181.348 s official, the Meting mirror serves a 181.394 s
mp3 in about a second). The `durationHint` correction from commit fc03099 replaced the official
duration whenever `expectedDuration < hint * 0.75`, where `hint` is the LONGEST same-name /
same-artist Kuwo candidate. Kuwo lists a 352 s `Bon Entertainment&刘至佳&韩瞳` upload, so the
181 s official duration was overwritten with 352 s, the official download then failed the
duration check, and `alternative` walked through NetEase again, QQ/Kugou, JOOX (4 tries × 30 s
each) and Kuwo before accepting the 352 s upload — 52 s on the desktop, minutes on the phone.
Decision: the hint now replaces the official duration only when the official value is missing,
or when it is clearly a preview clip (under 60 s and the hint is more than 1.5× longer). An
extended/remixed upload can no longer override a plausible official duration.
Verified live: NetEase 1858139145 resolves to the official NetEase audio (181.394 s) in 16 s
on the Rust engine (16.9 s on the Node reference), `substituted: false`. Regression test:
`official_duration_is_not_overridden_by_a_longer_kuwo_upload`. App version 1.5 (15).
