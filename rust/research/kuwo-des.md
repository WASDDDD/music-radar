# Research: Kuwo `convert_url2` DES (kwDES.mjs)

Primary sources named by `kwDES.mjs` itself (file header):

- https://github.com/XuShaohua/kwplayer/blob/master/kuwo/DES.py — Python reference
- https://github.com/Levi233/MusicPlayer/blob/master/app/src/main/java/com/chenhao/musicplayer/utils/crypt/KuwoDES.java
  — Java reference

and the JavaScript file `kwDES.mjs` (transcribed from the Java one: `Long`, `arrayE`, `arrayIP`,
`arrayIP_1`, `arrayP`, `arrayPC_1`, `arrayPC_2`, `matrixNSBox`, `arrayLs`, `arrayLsMask`).

## What the original does

- `Long(n)` wraps a `BigInt`; masks are 64-bit constants (`0xffffffff`, `-4294967296`,
  `-2^63` as `arrayMask[63]`) and `not()` is BigInt `~` (infinite two's complement).
- `crypt(msg, key, mode)`:
  - key block `l` = 8 little-endian key bytes (`ylzsxkwm`).
  - `j = Math.floor(msg.length / 8)`; full 8-byte blocks run through `DES64`, then the tail
    (`msg.length % 8` bytes) is packed into `l2` and — when the tail is non-empty **or** mode is
    encrypt (0) — run through `DES64` as one more block. Output is 8 bytes per block, little
    endian. So encrypt("") returns one block (`[106,99,72,136,83,228,29,209]`) and decrypt of a
    block-aligned buffer does not append a block.
  - `subKeys` rotates a 28-bit split by `arrayLs` and applies PC-2; for mode 1 the 16 subkeys are
    reversed (the pair swap loop in the source).
- Non-obvious JavaScript behaviour the port reproduces (`src/port.rs` `JsVal`):
  - `msg.length` on `null`/`undefined` throws `TypeError: Cannot read properties of null
    (reading 'length')`;
  - a plain object has `length === undefined`, so `Math.floor(undefined / 8)` is `NaN` and
    `new Array(NaN)` throws `RangeError: Invalid array length` (`range` in the source);
  - `BigInt(char)` on a string's UTF-16 code units: digits parse, other text throws
    `SyntaxError: Cannot convert a to a BigInt`, missing elements throw `TypeError: Cannot convert
    undefined to a BigInt`;
  - `msg.slice` on an object that is not a Buffer/string/array throws
    `TypeError: msg.slice is not a function`.
- `encryptQuery(q)` is `encrypt(Buffer.from(q)).toString('base64')`. The Kuwo URL embeds the
  base64 through `encodeURIComponent` (`+`, `/`, `=` → `%2B`, `%2F`, `%3D`).

## Port

- `Long` = `i128` (values stay within 64 bits; two's-complement ops match BigInt for these
  masks; arithmetic `>>` matches BigInt shiftRight on negatives).
- Tables copied verbatim; verified against Node 22 vectors (`encryptQuery` of the
  `user=0&corp=kuwo&...&rid=455880` query, `encrypt([])`, `encrypt([1..8])`, `encrypt("hello
  world")`).
