# Handoff — music-radar Rust port

Where the port stands (2026-12-19 ~09:30 L+08):

- **Units**: `rust/kwdes-rs` gate passed (151/151 cases, 100% V8 coverage, held-out ok);
  `rust/playback-rs` gate passed (30/30 cases, held-out 42/42 in domain, mock-upstream tests in
  `tests/unit/port_tests.rs`).
- **App**: 47 deterministic HTTP cases recorded in `rust/app-cases/http` (original passes 47/47);
  `rust/app` front door builds and replays 47/47 at 0.0% fallback (`app replay
  --build rust/app/target/debug/server`).
- **Obligations**: `rust-anything obligations . --check` → "nothing blocks `app lift`" (23
  waived, 6 families attested, 8 bindings in `rust/obligations-bindings.toml`; all written by
  this session on 2026-12-19, see the ADRs in `DECISIONS.md`: ADR-016 … ADR-025).
- **Lift**: `rust-anything app lift .` was started 2026-12-19 09:16. It runs its checks on a
  copy (fmt, clippy `-D warnings`, cargo test on kwdes-rs, playback-rs and rust/app, the lint
  scan, a pure replay) and only then writes back; its output goes to `/tmp/lift2.log`. If the
  app was suspended before it finished, run `rust-anything app lift .` again (it refuses to
  write back a partial result).

## Next steps after a successful lift

1. `cargo test --manifest-path rust/app/Cargo.toml` and `cargo build --release --manifest-path
   rust/app/Cargo.toml`; `rust-anything app replay . --build rust/app/target/release/server`.
2. Live smoke check against the original (`node server.mjs` on one port, the released binary on
   another): `GET /api/health`, `/`, `/.netlify/functions/search?source=kuwo&keyword=有何不可`,
   `/.netlify/functions/lyric?source=kuwo&id=455880`,
   `/.netlify/functions/playlist?server=netease&id=3778678&offset=0`,
   `/.netlify/functions/playback?source=kuwo&id=455880&name=有何不可&artist=许嵩` then
   `GET /media/<token>` with a `Range:` header.
3. `rust-anything app drift .` to confirm the recording still matches the original.
4. Review the obligations decisions written on 2026-12-19 (DECISIONS.md ADR-016 … ADR-025) and
   the local rust-anything patches (ADR-013) — both are reversible.
5. Commit on branch `rust-rewrite`, push, open a PR; `rust/cutover.sh` walks through the cut-over
   and rollback on the host.

## rust-anything patches in use (ADR-013)

`/usr/local/bin/rust-anything` is a locally built `rust-anything 6.2.0` from `/tmp/ra-git`
(commit c5d82f1) with:

1. `src/analyze.rs` `unit_id`: no panic for files outside a package folder (mixed-language repo).
2. `src/gate.rs` `runtime_findings`: a `// SPAWNS:` marked line is not reported again as
   `starts a program` (`spawns` still checks the mark), plus a unit test.
3. `src/http.rs`, `src/app_capture.rs`, `src/app_shadow.rs`, `src/client_check.rs`: socket
   read/write timeouts are best effort (iSH returns ENOPROTOOPT), so HTTP record/replay works on
   iSH. The glibc shim wrapper was kept aside as `/usr/local/bin/rust-anything-glibc.bak`.

## Toolchain notes

- napi bridge crates need `RUSTFLAGS="-C target-feature=-crt-static"` on musl (cdylib is
  dropped otherwise); `CARGO_PROFILE_RELEASE_LTO=off CARGO_PROFILE_RELEASE_OPT_LEVEL=1` keeps the
  unit builds fast. The app crate builds as a normal static musl binary.
- `MUSIC_CACHE` default is the original's
  `/root/workspace/run/music-playback-research/verified-cache`; the Rust app reads the same
  variable and manifest.
