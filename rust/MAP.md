# Port map — music-radar → Rust

Goal: a pure Rust HTTP server (`rust/app`) that replaces `node server.mjs` (port 18772) and
behaves like it on every route, with the original kept as reference.

Read with: `DECISIONS.md` (ADRs, source of truth), `GLOSSARY.md` (terms), `research/` (primary
sources), `HANDOFF.md` (state at the last checkpoint), `RULES.md` (corrections the port must
keep). `rust-anything map` regenerates the measured state (`rust/PORT_MAP.md`).

## Units

| Unit | Crate | Wave | State | Cases | Gate |
| --- | --- | ---: | --- | --- | --- |
| `kwDES.mjs` | `rust/kwdes-rs` (bridge, napi) | 0 | done | 151 recorded (100% V8 coverage) | passed (`rust-anything gate rust/kwdes-rs`) |
| `playback.mjs` | `rust/playback-rs` (bridge, napi) | 1 | done | 30 recorded, 68% coverage; mock-upstream unit tests in `tests/unit/port_tests.rs` | passed (`rust-anything gate rust/playback-rs`, held-out 42/42 in domain) |
| `server.mjs` (entry, no exports) | glue `rust/app/src/units/playback.rs`, wired as `*` → unit `playback` | 2 | in progress (wire build running) | 47 deterministic HTTP cases in `app-cases/` | app replay pending |

Claims: `playback-rs` — session 2026-12-18 15:20, renewed 2026-12-19 08:30 (this session) — cases:
playback validation, getMedia, resolve errors; paths: `rust/playback-rs/`,
`rust/app/src/units/playback.rs`.

`kwdes-rs` — session 2026-12-18 15:20 — done (gate passed 2026-12-19 00:0x): encrypt/decrypt/
encryptQuery on real Kuwo queries, buffers of lengths 0–100, strings, arrays, array-like objects,
odd values.

Out of scope (ADR-002): Python `server.py` + `commons_provider.py` (legacy API), Netlify function
source (the server proxies the deployed function), iOS apps (`ios/`, `ios-standalone/`).

## Waves

1. Wave 0 — `kwdes-rs` — DONE: gate passed, 151/151 cases, held-out ok.
2. Wave 1 — `playback-rs` — DONE: gate passed, 30/30 cases, held-out 42/42 (domain-narrowed
   for the live-network functions), mock-upstream tests green.
3. Wave 2 — front door — routing wired (`*` → glue `rust/app/src/units/playback.rs`); glue
   written; build + replay running; then `obligations --check`; then lift.
4. Lift — pure Rust binary, obligations closed, drift check, cut-over script + live smoke.

## Open questions

- Route obligations cannot be enumerated by the scanner for a raw `http.createServer` handler
  (`server.mjs:9`); `obligations --check` lists the families that need the operator's
  attestation/waiver item by item (see HANDOFF.md for the exact list).
- `/api/health`, `/` and the playlist proxy have no unit export behind them; they are answered
  in the glue of the wired unit (ADR-006/ADR-013).
