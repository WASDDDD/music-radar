# Port map — music-radar → Rust

Goal: a pure Rust HTTP server (`rust/app`, binary `server`) that replaces `node server.mjs`
(port 18772) and behaves like it on every route, with the original kept as reference. **Done**
(2026-12-19).

Read with: `DECISIONS.md` (ADRs — source of truth), `GLOSSARY.md`, `research/`, `HANDOFF.md`,
`RULES.md` (no corrections recorded: `rust-anything rules .` → none). `rust-anything map`
regenerates the measured state (`rust/PORT_MAP.md`); `rust-anything obligations . --check` →
nothing blocks `app lift`.

## Units

| Unit | Crate | Wave | State | Cases | Gate |
| --- | --- | ---: | --- | --- | --- |
| `kwDES.mjs` | `rust/kwdes-rs` (was napi bridge; lifted to plain lib) | 0 | done | 151 recorded (100% V8 coverage) | passed before lift |
| `playback.mjs` | `rust/playback-rs` (was napi bridge; lifted to plain lib) | 1 | done | 30 recorded; mock-upstream tests in `tests/unit/port_tests.rs` | passed before lift (held-out 42/42 in domain) |
| `server.mjs` (entry, no exports) | glue `rust/app/src/units/playback.rs`, wired `*` → `playback` | 2 | done | 47 deterministic HTTP cases | `app replay` 47/47 after lift |

Out of scope (ADR-002): Python `server.py` + `commons_provider.py`, Netlify function source (the
server proxies the deployed function), iOS apps (`ios/`, `ios-standalone/`).

## Waves

1. `kwdes-rs` — DONE (gate passed 2026-12-19 00:0x).
2. `playback-rs` — DONE (gate passed 2026-12-19 08:29).
3. Front door + glue — DONE: 47/47 HTTP cases, fallback 0% (`app wire` 09:04).
4. Obligations — DONE: 23 waived, 6 families attested, 8 bindings (ADR-016…025);
   `obligations --check` clean.
5. Lift — DONE by hand (ADR-026) after the automated `app lift` was killed three times by app
   suspension; checks re-run afterwards (cargo fmt/clippy/test, replay 47/47, live smoke —
   HANDOFF.md).
6. Package — commit on branch `rust-rewrite`; release build and `app drift` left for the host
   (HANDOFF.md).

## Open questions

- None blocking. Operator may review the waive/attest/bind decisions (ADR-016…025) and the local
  rust-anything patches (ADR-013); both reversible.
