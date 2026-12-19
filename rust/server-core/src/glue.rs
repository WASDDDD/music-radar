//! Every route of the original `server.mjs`, answered in Rust (plus the iOS server's `/img`
//! cover proxy when asked for): one `handle(request)` shared by the desktop binary and the iOS
//! static library.

use std::sync::OnceLock;

use axum::body::Body;
use axum::extract::Request;
use axum::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use axum::http::{Method, StatusCode};
use axum::response::Response;
use serde_json::{Value, json};
use url::Url;

const PLAYLIST_UPSTREAM: &str =
    "https://peaceful-horse-1c53e3.netlify.app/.netlify/functions/playlist";
/// The user agent of the iOS server (`Http.UA` in the Swift core) for the `/img` proxy.
const IMG_UA: &str = "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120 Mobile Safari/537.36";

// ---------------------------------------------------------------------------------------------
// Small JavaScript helpers
// ---------------------------------------------------------------------------------------------

fn is_js_ws(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// JavaScript `.slice(0, n)` on UTF-16 code units.
fn slice_utf16(s: &str, n: usize) -> String {
    let units: Vec<u16> = s.encode_utf16().take(n).collect();
    String::from_utf16_lossy(&units)
}

/// JavaScript `Number(string)` (null/undefined become NaN here, as `Number(null)` is 0 only when
/// the header was absent: callers pass `0` for a missing query parameter).
fn string_to_number(s: &str) -> f64 {
    let t = s.trim_matches(is_js_ws);
    if t.is_empty() {
        return 0.0;
    }
    if let Some(h) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
        return u128::from_str_radix(h, 16).map_or(f64::NAN, |n| n as f64);
    }
    t.parse::<f64>().unwrap_or(f64::NAN)
}

fn is_digits_1_to(s: &str, max: usize) -> bool {
    !s.is_empty() && s.len() <= max && s.bytes().all(|b| b.is_ascii_digit())
}

fn valid_kuwo_id(s: &str) -> bool {
    let body = s.trim_end_matches(['\n', '\r', '\u{2028}', '\u{2029}']);
    let tail = &s[body.len()..];
    let tail_ok = tail.is_empty()
        || tail == "\r\n"
        || (tail.chars().count() == 1
            && matches!(
                tail.chars().next(),
                Some('\n' | '\r' | '\u{2028}' | '\u{2029}')
            ));
    tail_ok && is_digits_1_to(body, 15)
}

// ---------------------------------------------------------------------------------------------
// Responses
// ---------------------------------------------------------------------------------------------

fn header_value(s: &str) -> HeaderValue {
    HeaderValue::from_str(s)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
}

fn respond(
    status: StatusCode,
    content_type: &str,
    extra: &[(&str, String)],
    body: Vec<u8>,
) -> Response {
    let mut res = Response::new(Body::from(body));
    *res.status_mut() = status;
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, header_value(content_type));
    for (k, v) in extra {
        if let Ok(name) = HeaderName::from_bytes(k.as_bytes()) {
            h.insert(name, header_value(v));
        }
    }
    res
}

/// `send(res, status, data)`: JSON with the original's headers; a HEAD answer keeps the headers
/// and drops the body.
fn send_json(status: StatusCode, data: &Value, head: bool) -> Response {
    let body = serde_json::to_string(data).unwrap_or_else(|_| "null".to_string());
    let len = body.len();
    let extra = [
        ("Cache-Control", "no-store".to_string()),
        ("X-Content-Type-Options", "nosniff".to_string()),
        ("Content-Length", len.to_string()),
    ];
    respond(
        status,
        "application/json; charset=utf-8",
        &extra,
        if head { Vec::new() } else { body.into_bytes() },
    )
}

/// The message a JavaScript caller reads from `e.message` for an error string of the port.
fn error_message(err: &str) -> String {
    if let Some(rest) = err.strip_prefix("PlaybackError:") {
        if let Some((_, msg)) = rest.split_once(':') {
            return msg.to_string();
        }
        return rest.to_string();
    }
    for class in [
        "TypeError",
        "RangeError",
        "SyntaxError",
        "ReferenceError",
        "URIError",
        "Error",
        "TimeoutError",
    ] {
        if let Some(rest) = err.strip_prefix(class)
            && let Some(msg) = rest.strip_prefix(": ")
        {
            return msg.to_string();
        }
    }
    err.to_string()
}

/// The server's catch block: `PlaybackError` → 400 for `PARAM`, 422 otherwise; anything else 502.
fn port_error(err: &str, head: bool) -> Response {
    if let Some(rest) = err.strip_prefix("PlaybackError:") {
        let (code, msg) = rest.split_once(':').unwrap_or((rest, ""));
        let status = if code == "PARAM" {
            StatusCode::BAD_REQUEST
        } else {
            StatusCode::UNPROCESSABLE_ENTITY
        };
        return send_json(status, &json!({"error": msg, "code": code}), head);
    }
    send_json(
        StatusCode::BAD_GATEWAY,
        &json!({"error": error_message(err), "code": "UPSTREAM"}),
        head,
    )
}

// ---------------------------------------------------------------------------------------------
// Request handling
// ---------------------------------------------------------------------------------------------

pub async fn handle(assets: crate::Assets, req: Request) -> Response {
    let method = req.method().clone();
    let head = method == Method::HEAD;
    let headers = req.headers().clone();
    let uri = req.uri().clone();

    if method != Method::GET && method != Method::HEAD {
        return send_json(
            StatusCode::METHOD_NOT_ALLOWED,
            &json!({"error": "Method not allowed"}),
            false,
        );
    }

    // `new URL(req.url, 'http://127.0.0.1:' + port)`: the WHATWG URL parser's pathname and query.
    let raw = uri.path_and_query().map(|p| p.as_str()).unwrap_or("/");
    let Ok(base) = Url::parse("http://127.0.0.1") else {
        return send_json(
            StatusCode::BAD_REQUEST,
            &json!({"error": "Bad Request"}),
            head,
        );
    };
    let Ok(url) = base.join(raw) else {
        return send_json(
            StatusCode::BAD_REQUEST,
            &json!({"error": "Bad Request"}),
            head,
        );
    };
    let path = url.path().to_string();
    let q = |k: &str| -> Option<String> {
        url.query_pairs()
            .find(|(key, _)| key == k)
            .map(|(_, v)| v.into_owned())
    };

    if path == "/" || path == "/index.html" {
        let body = assets.index_html.as_bytes().to_vec();
        let len = body.len();
        let extra = [
            ("Cache-Control", "no-store".to_string()),
            ("Content-Length", len.to_string()),
        ];
        return respond(
            StatusCode::OK,
            "text/html; charset=utf-8",
            &extra,
            if head { Vec::new() } else { body },
        );
    }

    if path == "/api/health" {
        let health = json!({
            "ready": true,
            "mode": "verified-full-audio",
            "sources": ["netease", "tencent", "kugou", "joox", "kuwo"],
            "checks": ["duration", "audio-codec", "full-decode", "tail-decode"],
        });
        return send_json(StatusCode::OK, &health, head);
    }

    if path == "/.netlify/functions/playback" {
        if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) {
            let oh = Url::parse(origin)
                .ok()
                .and_then(|u| {
                    let host = u.host_str()?.to_string();
                    Some(match u.port() {
                        Some(p) => format!("{host}:{p}"),
                        None => host,
                    })
                })
                .unwrap_or_default();
            let req_host = headers
                .get("host")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if !oh.is_empty() && oh != req_host {
                return send_json(
                    StatusCode::FORBIDDEN,
                    &json!({"error": "Origin not allowed"}),
                    head,
                );
            }
        }
        let slice160 =
            |v: Option<String>| -> String { v.map(|s| slice_utf16(&s, 160)).unwrap_or_default() };
        let input = json!({
            "source": q("source").map(Value::String).unwrap_or(Value::Null),
            "id": q("id").map(Value::String).unwrap_or(Value::Null),
            "name": slice160(q("name")),
            "artist": slice160(q("artist")),
        });
        return match playback_rs::port::resolve(input).await {
            Ok(v) => send_json(StatusCode::OK, &v, head),
            Err(err) => port_error(&err, head),
        };
    }

    if assets.image_proxy && path == "/img" {
        return img_response(q("url").unwrap_or_default(), head).await;
    }

    if let Some(token) = path.strip_prefix("/media/") {
        return media_response(token, &headers, head).await;
    }

    if path == "/.netlify/functions/search" {
        let source = q("source")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "kuwo".to_string());
        let kw_raw = q("keyword")
            .filter(|s| !s.is_empty())
            .or_else(|| q("q"))
            .unwrap_or_default();
        let kw = slice_utf16(kw_raw.trim_matches(is_js_ws), 80);
        if kw.is_empty() {
            return send_json(
                StatusCode::BAD_REQUEST,
                &json!({"error": "缺少搜索关键词"}),
                head,
            );
        }
        if source != "kuwo" {
            return send_json(
                StatusCode::BAD_REQUEST,
                &json!({"error": "该搜索接口目前仅支持 kuwo"}),
                head,
            );
        }
        let num = |v: Option<String>| -> f64 { v.map(|s| string_to_number(&s)).unwrap_or(0.0) };
        let limit = {
            let n = num(q("limit"));
            let n = if n == 0.0 || n.is_nan() { 30.0 } else { n };
            n.clamp(1.0, 60.0)
        };
        let page = {
            let n = num(q("page"));
            let n = if n == 0.0 || n.is_nan() { 0.0 } else { n };
            n.clamp(0.0, 50.0)
        };
        let rows = playback_rs::port::kuwo_search(
            Value::String(kw),
            Value::String(String::new()),
            Some(limit),
            Some(page * limit),
        )
        .await;
        return match rows {
            Ok(Value::Array(items)) => {
                let out: Vec<Value> = items
                    .iter()
                    .map(|r| {
                        let id = r.get("id").cloned().unwrap_or(Value::Null);
                        let ids = id.as_str().map(str::to_string).unwrap_or_default();
                        json!({
                            "id": id,
                            "name": r.get("name").cloned().unwrap_or(Value::Null),
                            "artist": r.get("artist").cloned().unwrap_or(Value::Null),
                            "album": r.get("album").cloned().unwrap_or(Value::Null),
                            "pic": r.get("pic").cloned().unwrap_or(Value::Null),
                            "url": format!("kuwo://track?id={ids}"),
                            "lrc": format!("/.netlify/functions/lyric?source=kuwo&id={}", encode_uri_component(&ids)),
                            "server": "kuwo",
                            "duration": r.get("dur").cloned().unwrap_or(Value::Null),
                        })
                    })
                    .collect();
                send_json(StatusCode::OK, &Value::Array(out), head)
            }
            Ok(v) => send_json(StatusCode::OK, &v, head),
            Err(err) => port_error(&err, head),
        };
    }

    if path == "/.netlify/functions/lyric" {
        if q("source").unwrap_or_default() != "kuwo" {
            return send_json(
                StatusCode::BAD_REQUEST,
                &json!({"error": "仅支持 kuwo"}),
                head,
            );
        }
        let id = q("id").unwrap_or_default();
        if !valid_kuwo_id(&id) {
            return send_json(
                StatusCode::BAD_REQUEST,
                &json!({"error": "无效的歌曲标识"}),
                head,
            );
        }
        let lrc = match playback_rs::port::kuwo_lyric(Value::String(id)).await {
            Ok(Value::String(s)) => s,
            _ => String::new(),
        };
        let len = lrc.len();
        let extra = [
            ("Cache-Control", "private, max-age=3600".to_string()),
            ("Access-Control-Allow-Origin", "*".to_string()),
            ("Content-Length", len.to_string()),
        ];
        return respond(
            StatusCode::OK,
            "text/plain; charset=utf-8",
            &extra,
            if head { Vec::new() } else { lrc.into_bytes() },
        );
    }

    if path == "/.netlify/functions/playlist" {
        let server = q("server").unwrap_or_default();
        let id = q("id").unwrap_or_default();
        let offset = q("offset")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "0".to_string());
        let valid = (server == "netease" || server == "tencent")
            && is_digits_1_to(&id, 16)
            && is_digits_1_to(&offset, 7);
        if !valid {
            return send_json(
                StatusCode::BAD_REQUEST,
                &json!({"error": "无效的歌单参数"}),
                head,
            );
        }
        let upstream = format!("{PLAYLIST_UPSTREAM}?{}", url.query().unwrap_or(""));
        return match playlist_fetch(&upstream).await {
            Ok((status, text)) => {
                let extra = [("Cache-Control", "no-store".to_string())];
                respond(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                    "application/json",
                    &extra,
                    if head { Vec::new() } else { text.into_bytes() },
                )
            }
            Err(err) => send_json(
                StatusCode::BAD_GATEWAY,
                &json!({"error": err, "code": "UPSTREAM"}),
                head,
            ),
        };
    }

    send_json(StatusCode::NOT_FOUND, &json!({"error": "Not found"}), head)
}

/// `GET /img?url=…`: the iOS server's same-origin image proxy (cover colours on the page read
/// the pixels back). `200` with the upstream content type between 64 bytes and 6 MB; otherwise
/// `502` text with the reason, as the Swift `HTTPServer.handleImage` answers.
async fn img_response(url: String, head: bool) -> Response {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return respond(
            StatusCode::BAD_REQUEST,
            "text/plain; charset=utf-8",
            &[],
            b"bad url".to_vec(),
        );
    }
    match img_fetch(&url).await {
        Ok((status, content_type, body)) => {
            if (200..300).contains(&status) && body.len() >= 64 && body.len() <= 6 * 1024 * 1024 {
                let ct = if content_type.is_empty() {
                    "image/jpeg".to_string()
                } else {
                    content_type
                };
                let extra = [
                    ("Access-Control-Allow-Origin", "*".to_string()),
                    ("Cache-Control", "public, max-age=86400".to_string()),
                ];
                return respond(
                    StatusCode::OK,
                    &ct,
                    &extra,
                    if head { Vec::new() } else { body },
                );
            }
            let msg = format!("upstream code={status} len={}", body.len());
            respond(
                StatusCode::BAD_GATEWAY,
                "text/plain; charset=utf-8",
                &[],
                msg.into_bytes(),
            )
        }
        Err(msg) => respond(
            StatusCode::BAD_GATEWAY,
            "text/plain; charset=utf-8",
            &[],
            format!("img error: {msg}").into_bytes(),
        ),
    }
}

/// The `/img` proxy fetch: `Http.get(url, ua: Http.UA, referer: "https://y.qq.com/", timeoutMs: 12000)`.
async fn img_fetch(url: &str) -> Result<(u16, String, Vec<u8>), String> {
    static CLIENT: OnceLock<Result<httpc::Client, String>> = OnceLock::new();
    let client = CLIENT
        .get_or_init(|| httpc::Client::builder().build().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|_| "fetch failed".to_string())?;
    let fut = async {
        let resp = client
            .get(url)
            .header("User-Agent", IMG_UA)
            .header("Referer", "https://y.qq.com/")
            .send()
            .await
            .map_err(|_| "fetch failed".to_string())?;
        let status = resp.status().as_u16();
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        let body = resp
            .bytes()
            .await
            .map_err(|_| "fetch failed".to_string())?
            .to_vec();
        Ok::<(u16, String, Vec<u8>), String>((status, content_type, body))
    };
    match tokio::time::timeout(std::time::Duration::from_millis(12000), fut).await {
        Ok(r) => r,
        Err(_) => Err("请求超时".to_string()),
    }
}

fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        let c = b as char;
        if c.is_ascii_alphanumeric()
            || matches!(c, '-' | '_' | '.' | '!' | '~' | '*' | '\'' | '(' | ')')
        {
            out.push(c);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The playlist proxy: `fetch(url, {signal: AbortSignal.timeout(25000)})` then status + text.
async fn playlist_fetch(url: &str) -> Result<(u16, String), String> {
    static CLIENT: OnceLock<Result<httpc::Client, String>> = OnceLock::new();
    let client = CLIENT
        .get_or_init(|| httpc::Client::builder().build().map_err(|e| e.to_string()))
        .as_ref()
        .map_err(|_| "fetch failed".to_string())?;
    let fut = async {
        let resp = client
            .get(url)
            .send()
            .await
            .map_err(|_| "fetch failed".to_string())?;
        let status = resp.status().as_u16();
        let text = resp.text().await.map_err(|_| "fetch failed".to_string())?;
        Ok::<(u16, String), String>((status, text))
    };
    match tokio::time::timeout(std::time::Duration::from_millis(25000), fut).await {
        Ok(r) => r,
        Err(_) => Err("The operation was aborted due to timeout".to_string()),
    }
}

fn parse_range(value: &str) -> Option<(String, String)> {
    let rest = value.strip_prefix("bytes=")?;
    let (a, b) = rest.split_once('-')?;
    if !a.bytes().all(|c| c.is_ascii_digit()) || !b.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    if a.is_empty() && b.is_empty() {
        return None;
    }
    Some((a.to_string(), b.to_string()))
}

fn is_safe_integer(n: f64) -> bool {
    n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0
}

async fn media_response(token: &str, headers: &HeaderMap, head: bool) -> Response {
    // `getMedia` answers null for a malformed token and undefined for a token it has never
    // served; only an entry with a file is a cache hit.
    let media = match playback_rs::port::get_media(Value::String(token.to_string())) {
        Ok(v) if v.get("file").is_some() => v,
        _ => {
            return send_json(
                StatusCode::NOT_FOUND,
                &json!({"error": "音频缓存已失效，请重新选择歌曲"}),
                head,
            );
        }
    };
    let file = media
        .get("file")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let size = media.get("size").and_then(Value::as_f64).unwrap_or(0.0);
    let mime = media
        .get("mime")
        .and_then(Value::as_str)
        .unwrap_or("application/octet-stream")
        .to_string();

    let mut start = 0.0_f64;
    let mut end = size - 1.0;
    let mut partial = false;
    if let Some(rng) = headers.get("range").and_then(|v| v.to_str().ok()) {
        let Some((a, b)) = parse_range(rng) else {
            return send_json(
                StatusCode::RANGE_NOT_SATISFIABLE,
                &json!({"error": "Invalid Range"}),
                head,
            );
        };
        if a.is_empty() {
            let n = b.parse::<f64>().unwrap_or(f64::NAN);
            start = (size - n).max(0.0);
        } else {
            start = a.parse::<f64>().unwrap_or(f64::NAN);
            if !b.is_empty() {
                let n = b.parse::<f64>().unwrap_or(f64::NAN);
                end = n.min(end);
            }
        }
        if !is_safe_integer(start)
            || !is_safe_integer(end)
            || start < 0.0
            || start > end
            || start >= size
        {
            let mut res = Response::new(Body::empty());
            *res.status_mut() = StatusCode::RANGE_NOT_SATISFIABLE;
            res.headers_mut().insert(
                header::CONTENT_RANGE,
                header_value(&format!("bytes */{size}")),
            );
            return res;
        }
        partial = true;
    }

    let len = end - start + 1.0;
    let mut extra: Vec<(&str, String)> = vec![
        ("Content-Length", format!("{len:.0}")),
        ("Accept-Ranges", "bytes".to_string()),
        ("Cache-Control", "private, max-age=600".to_string()),
        ("X-Content-Type-Options", "nosniff".to_string()),
    ];
    if partial {
        extra.push((
            "Content-Range",
            format!("bytes {start:.0}-{end:.0}/{size:.0}"),
        ));
    }
    let status = if partial {
        StatusCode::PARTIAL_CONTENT
    } else {
        StatusCode::OK
    };
    let body = if head {
        Vec::new()
    } else {
        match tokio::fs::read(&file).await {
            Ok(all) => all
                .get(start as usize..=end as usize)
                .map(|s| s.to_vec())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        }
    };
    respond(status, &mime, &extra, body)
}
