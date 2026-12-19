# Glossary — original term → Rust name

| Original (JS) | Meaning | Rust |
| --- | --- | --- |
| `PlaybackError` + `code` | error with a stable `code` (`PARAM`, `UPSTREAM`, `UNAVAILABLE`, `INVALID_AUDIO`, `SIZE`, `DURATION_MISMATCH`, `RIGHTS_REQUIRED`) | `Error { message, code }` inside `port.rs`; over HTTP: `{"error": message, "code": code}` |
| `official(source, id)` | official platform metadata + playable URL for `tencent`/`kugou`/`netease`/`kuwo` | `port::official` |
| `kuwoLyric(id)` | LRC text for a Kuwo track | `port::kuwo_lyric` |
| `kuwoSearch(name, artist, pagesize, pn)` | Kuwo search rows (`id`, `name`, `artist`, `album`, `dur`, `pic`) | `port::kuwo_search` |
| `resolve(input)` | resolve an input `{source, id, name, artist}` to a verified cached audio, with cross-source fallback | `port::resolve` |
| `getMedia(token)` | look up a served media entry by its 36-hex token | `port::get_media` |
| `media` Map | token → `{file, size, mime}` for `/media/<token>` | `Engine::media` |
| `manifest` (`manifest.json`) | canonical `name::artist` key → cached file entry, persisted in `MUSIC_CACHE` | `Manifest` (`manifest.json`) |
| `results` Map | `source:id` → resolved result memo | `Engine::results` |
| `pending` Map | `source:id` → in-flight resolve promise | `Engine::pending` |
| `CACHE` | `MUSIC_CACHE` directory (default `/root/workspace/run/music-playback-research/verified-cache`) | `cache_dir` |
| `download(meta)` | fetch whole file, verify with ffprobe + full/tail ffmpeg decode, store to cache | `download` |
| `command(program, args, timeout)` | spawn ffprobe/ffmpeg with 30 s kill timeout | `command` |
| `allowedAudio(url)` | http/https scheme check | `allowed_audio` |
| `normalize(x)` | NFKC, lowercase, strip `[\s·.,，。!?！？、_-]` | `normalize` |
| `artistSet(x)` | split artists on `/、&,，`, normalize, sort, join with `\|` | `artist_set` |
| `fold(x)` | normalize, drop bracketed suffixes `()（）【】[]` | `fold` |
| `toSimp(x)` | traditional→simplified map `T2S` | `to_simp` |
| `looseName(a, b)` | fold, simplified-fold and containment comparison of titles | `loose_name` |
| `canonKey(name, artist)` | `toSimp(fold(name)) + "::" + artistSet(artist)` | `canon_key` |
| `KUWO_BAD` | regex of karaoke/live/cover/remix title markers | `KUWO_BAD` |
| `KUWO_UA` | `okhttp/3.10.0` | `KUWO_UA` |
| `gd(params)` | GD Studio music API (`music-api.gdstudio.xyz/api.php`), 4 tries, 1.5 s gaps | `gd` |
| `alternative(meta, input)` | cross-source fallback: netease → tencent/kugou → joox → kuwo | `alternative` |
| `durationHint(name, artist)` | longest matching Kuwo candidate duration as a target | `duration_hint` |
| `kuwoUrl(rid)` | `mobi.kuwo.cn` `convert_url2` with DES-encrypted query | `kuwo_url` |
| `kwEncrypt` (`kwDES.mjs`) | DES-CBC-like Kuwo query encryption (key `ylzsxkwm`, base64) | `kwdes_rs::port::encrypt_query` |
| `subKeys` / `DES64` / `bitTransform` | Kuwo DES key schedule, block transform, bit permutation | same names in `kwdes-rs/src/port.rs` |
| `verifiedFull` / `fullDecoded` / `tailDecoded` | the three verification flags of a resolved track | same JSON keys |
| `substituted` | result came from a same-name/same-artist fallback source | same JSON key |
| `server.mjs` routes | `/`, `/index.html`, `/api/health`, `/.netlify/functions/{playback,search,lyric,playlist}`, `/media/{token}` | `rust/app` router and `rust/app/src/units/playback.rs` |
| `send(res, status, data)` | JSON reply with `Cache-Control: no-store`, `X-Content-Type-Options: nosniff` | `send_json` |
| `tokens` (`randomBytes(18).toString('hex')`) | 36 hex chars media token | `new_token` |
