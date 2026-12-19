# Research: Rust dependencies for the server port

Sources: docs.rs pages and the crates' own `Cargo.toml`/README as published on crates.io
(fetched through https://rsproxy.cn index, 2026-12-18); the JavaScript semantics from ECMA-262
(and Node 22 / undici behaviour) for the parts the port emulates.

## axum 0.8 + hyper 1 + tokio 1

- `axum::serve(listener, app)` serves HTTP/1.1; a handler returning `Response` is the transport
  for every route the glue answers. HEAD is handled by `MethodRouter` for `get(..)` handlers, but
  our glue is reached through the `*` fallback, so it sees HEAD itself and must return no body
  (the original Node server suppresses the body for HEAD in `res.end`).
- `Request` exposes `method()`, `uri()`, `headers()`; `uri().path_and_query()` gives the raw
  request target for the WHATWG URL parse the original does with `new URL(req.url, base)`.
- Framing headers (`Content-Length`, `Transfer-Encoding`) are not compared by `app replay`
  (`src/http.rs` `SKIP_HEADERS`), so hyper setting `Content-Length` where Node uses chunked is
  not a difference.

## reqwest 0.12.28 (default-features = false, rustls-tls-native-roots, http2, charset)

- Cargo.toml features (crates.io index): `rustls-tls-native-roots` →
  `__rustls-tls-native-roots` → `dep:rustls-native-certs`, `__rustls`, `__rustls-ring`. The crypto
  provider is **ring** (not aws-lc-rs), so no cmake is needed on musl/aarch64; `ring` builds with
  cc + the assembly for aarch64.
- Timeouts: the original uses `AbortSignal.timeout(ms)` over the whole fetch (connect, headers and
  body). The port wraps the whole send+body future in `tokio::time::timeout`; `reqwest`'s
  `TimeoutError` is mapped to the DOMException message Node reports, other transport errors to
  `TypeError: fetch failed` (undici's message).
- Redirects: undici follows up to 20; reqwest `Policy::limited(10)` is used (no upstream in this
  app redirects more than once).
- `resp.text()` decodes according to `Content-Type` charset exactly like undici's `r.text()`
  (default UTF-8).
- Headers the original sets per call: `json()` sends `User-Agent: Mozilla/5.0` and
  `Referer: https://y.qq.com/`; Kuwo calls send `User-Agent: okhttp/3.10.0` (and the Kuwo web
  Referer for `m.kuwo.cn`); `gd()` sends `User-Agent: Mozilla/5.0`; downloads use `meta.headers`
  or the QQ pair.

## tokio 1 (rt-multi-thread, process, time, fs, sync, macros, io-util)

- `tokio::process::Command` with `kill_on_drop(true)` replaces `node:child_process.spawn` +
  `setTimeout(kill, 30000)`; the 30 s timeout is a `tokio::time::timeout` around the joined
  stdout/stderr/wait futures. A killed or failing child becomes
  `PlaybackError('INVALID_AUDIO', '<program> 音频核验失败: ' + stderr tail 180)`.
- `tokio::sync::watch` carries a shared `pending` outcome to callers that join an in-flight
  `resolve` of the same `source:id`; `tokio::sync::Mutex` guards `results` and `pending`.

## serde_json 1 (preserve_order, float_roundtrip)

- `preserve_order` makes objects `IndexMap`: insertion order is the JavaScript object literal
  order the original's JSON bodies have. `json!` inserts keys in written order.
- `Number::from_f64` rejects NaN/Infinity — those become `null` as `JSON.stringify` does;
  integral floats in `|x| < 2^53` are stored as integers so they serialize without `.0`.

## unicode-normalization 0.1

- `UnicodeNormalization::nfkc` implements `String.prototype.normalize('NFKC')`.

## url 2

- `Url::join(raw)` applies the WHATWG URL parser like `new URL(req.url, base)` (dot-segment
  normalisation, backslashes, percent-encoding kept). `query_pairs()` decodes like
  `URLSearchParams` (`+` is a space).

## napi-rs 3.17 (bridge crates)

- Features in the crates.io index include `async`, `tokio_rt`, `tokio_process`, `tokio_fs`,
  `tokio_sync`, `tokio_time`. Async `#[napi]` functions run on napi's tokio runtime only with
  `tokio_rt`; the generated `playback-rs` gets `features = ["async", "tokio_rt"]` added by hand
  because `port.rs` calls tokio APIs. `kwdes-rs` is synchronous and needs no runtime.

## JavaScript semantics the port reproduces (traps)

- `\s` in JS regexes is `[\t\n\v\f\r \u00a0\u1680\u2000-\u200a\u2028\u2029\u202f\u205f\u3000\ufeff]`
  — Unicode-aware, but *not* `\p{White_Space}` (no U+0085). String helpers take the explicit set.
- `\b` in JS is an **ASCII** word boundary (`[A-Za-z0-9_]`); Rust `regex` `\b` is Unicode-aware
  and would not split `dj伴奏`. `kuwo_bad` checks ASCII word boundaries by hand.
- `$` (no `m` flag) matches at the end or before a final line terminator, so
  `/^\d{1,15}$/.test("123\n")` is true. Validators accept one trailing line terminator.
- `String.length`, indexing and `.slice` count UTF-16 code units.
- `String.prototype.replace('&nbsp;', ' ')` without `/g` replaces only the first occurrence;
  `/&nbsp;/g` all. JS `split(regex)` with a character class splits on single characters.
- `Array.prototype.sort()` without comparator sorts by UTF-16 code units.
- `URLSearchParams` serialises `application/x-www-form-urlencoded` (space → `+`, `*` kept, `~`
  escaped), `encodeURIComponent` keeps `A-Za-z0-9-_.!~*'()`.
- `Number(x)||default`: `0`, `NaN` and `""` fall back; `Number(null)` is 0; `Number(" 42 ")`
  parses after trim; `Number("0x10")` is 16.
- `a || b` returns the first truthy value (`""`, `0`, `NaN`, `null`, `undefined` are falsy).
- `BigInt(x)` accepts integers, bools, decimal/`0x`/`0o`/`0b` strings, arrays via `toString`
  join; rejects null/undefined (TypeError), fractions/NaN (RangeError), bad text (SyntaxError).
- `Buffer.from(string)` is UTF-8 (lone surrogates → U+FFFD); `Buffer.from(non-buffer)` throws the
  TypeError with "The first argument must be of type string or an instance of Buffer...".
- `new Array(n)` throws `RangeError: Invalid array length` unless n is an integer in [0, 2^32).
