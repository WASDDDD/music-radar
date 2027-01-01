//! 音乐雷达 · the legacy Python deployment API (`server.py` + `commons_provider.py`), rewritten in
//! Rust route by route: `/api/session`, `/api/search`, `/api/stream`, `/api/charts`,
//! `/api/status`, `/api/refresh`, `/api/download`, the manifest / icon / page assets, the same
//! JSON bodies, status codes and error texts, the SQLite chart history and audit log, and the
//! chart scheduler. Debug logging is not reproduced.

mod charts;
mod core;
mod download;
mod providers;

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderMap, Method, StatusCode, header};
use axum::response::Response;
use serde_json::{Value, json};

use crate::core::{
    CHART_NAME, Fetch, FetchError, HttpFetch, age_seconds, client, db_path, error_text, init_db,
    safe_url, state, token,
};
use crate::download::{AuthError, authorize_download};
use crate::providers::{
    METING_HOSTS, OneMusicError, ccmixter_info, ccmixter_pick, meting_url, onemusic_resolve,
};

const INDEX_HTML: &str = include_str!("../../../index.html");
const MANIFEST: &str = include_str!("../../../manifest.webmanifest");
const ICON_SVG: &[u8] = include_bytes!("../../../icon.svg");
const CSP: &str = "default-src 'self'; script-src 'self' 'unsafe-inline'; style-src 'self' 'unsafe-inline'; img-src 'self' https: data:; media-src 'self' https:; connect-src 'self'; frame-ancestors 'none'; base-uri 'none'";

fn hv(s: &str) -> header::HeaderValue {
    header::HeaderValue::from_str(s)
        .unwrap_or_else(|_| header::HeaderValue::from_static("application/octet-stream"))
}

/// A response with explicit headers and a body.
fn respond(status: u16, headers: &[(&str, String)], body: Vec<u8>) -> Response {
    let mut res = Response::new(Body::from(body));
    *res.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
    let h = res.headers_mut();
    for (k, v) in headers {
        if let Ok(name) = header::HeaderName::from_bytes(k.as_bytes()) {
            h.insert(name, hv(v));
        }
    }
    res
}

/// `send_json(status, data)`: the JSON envelope every API route answers in.
fn send_json(status: u16, data: &Value) -> Response {
    let body = serde_json::to_string(data).unwrap_or_else(|_| "null".to_string());
    respond(
        status,
        &[
            (
                "Content-Type",
                "application/json; charset=utf-8".to_string(),
            ),
            ("Content-Length", body.len().to_string()),
            ("Cache-Control", "no-store".to_string()),
            ("X-Content-Type-Options", "nosniff".to_string()),
        ],
        body.into_bytes(),
    )
}

fn send_err(status: u16, message: &str) -> Response {
    send_json(status, &json!({"error": message}))
}

/// `urllib.parse.parse_qs` + `arg(k, default)`: the first non-empty value of a query key.
fn query_args(uri: &axum::http::Uri) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for (k, v) in url::form_urlencoded::parse(uri.query().unwrap_or("").as_bytes()) {
        if v.is_empty() {
            continue;
        }
        out.push((k.into_owned(), v.into_owned()));
    }
    out
}

fn arg(args: &[(String, String)], key: &str, default: &str) -> String {
    args.iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .unwrap_or_else(|| default.to_string())
}

// ---------------------------------------------------------------------------------------------
// /api/stream proxies
// ---------------------------------------------------------------------------------------------

enum MediaErr {
    Http(u16),
    Unreachable,
}

fn media_error_response(err: MediaErr) -> Response {
    match err {
        MediaErr::Http(code) => send_err(502, &format!("来源返回 HTTP {code}")),
        MediaErr::Unreachable => send_err(502, "来源暂不可达"),
    }
}

/// `_open_media(url, referer)`: GET with `MusicRadar/1.0`, the referer and the client's Range
/// header; a non-2xx answer is `MediaErr::Http(status)`.
async fn open_media(
    url: &str,
    referer: Option<&str>,
    range: Option<&str>,
) -> Result<httpc::Response, MediaErr> {
    if !safe_url(url, None) {
        return Err(MediaErr::Unreachable);
    }
    let c = client().map_err(|_| MediaErr::Unreachable)?;
    let mut rb = c
        .get(url)
        .header("User-Agent", "MusicRadar/1.0")
        .header("Accept", "*/*")
        .timeout(Duration::from_secs(30));
    if let Some(r) = referer {
        rb = rb.header("Referer", r);
    }
    if let Some(r) = range {
        rb = rb.header("Range", r);
    }
    let resp = rb.send().await.map_err(|_| MediaErr::Unreachable)?;
    let status = resp.status().as_u16();
    if (200..300).contains(&status) {
        Ok(resp)
    } else {
        Err(MediaErr::Http(status))
    }
}

/// `_relay(r, dl, filename)`: copy the upstream's status (200/206), content type, length and
/// range headers; `Accept-Ranges`, `Cache-Control: no-store` and the attachment name when `dl`.
async fn relay(resp: httpc::Response, dl: bool, filename: &str) -> Response {
    let status = resp.status().as_u16();
    let status = if status == 200 || status == 206 {
        status
    } else {
        200
    };
    let get = |name: &str| {
        resp.headers()
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(String::from)
    };
    let ct = get("content-type").unwrap_or_else(|| "application/octet-stream".to_string());
    let cl = get("content-length");
    let cr = get("content-range");
    let body = resp.bytes().await.map(|b| b.to_vec()).unwrap_or_default();
    let mut headers: Vec<(&str, String)> = vec![
        ("Content-Type", ct),
        ("Accept-Ranges", "bytes".to_string()),
        ("Cache-Control", "no-store".to_string()),
    ];
    if let Some(v) = cl {
        headers.push(("Content-Length", v));
    }
    if let Some(v) = cr {
        headers.push(("Content-Range", v));
    }
    if dl {
        headers.push((
            "Content-Disposition",
            format!("attachment; filename=\"{filename}\""),
        ));
    }
    respond(status, &headers, body)
}

async fn proxy_audio(range: Option<&str>, url: &str, dl: bool) -> Response {
    match open_media(url, Some("https://ccmixter.org/"), range).await {
        Ok(resp) => {
            let e = core::audio_ext(url);
            let ext = if e.is_empty() { "audio".to_string() } else { e };
            relay(resp, dl, &format!("ccmixter.{ext}")).await
        }
        Err(err) => media_error_response(err),
    }
}

async fn proxy_netease(range: Option<&str>, sid: &str, dl: bool) -> Response {
    if sid.is_empty() || sid.len() > 12 || !sid.bytes().all(|b| b.is_ascii_digit()) {
        return send_err(400, "歌曲标识无效");
    }
    let mut last = "来源暂不可达".to_string();
    for host in METING_HOSTS {
        let url = meting_url(host, sid, "999000");
        match open_media(&url, Some("https://music.163.com/"), range).await {
            Ok(resp) => return relay(resp, dl, &format!("netease-{sid}.flac")).await,
            Err(MediaErr::Http(code)) => last = format!("来源返回 HTTP {code}"),
            Err(MediaErr::Unreachable) => last = "来源暂不可达".to_string(),
        }
    }
    send_err(502, &last)
}

fn one_music_name(meta: &Value, h: &str) -> String {
    let text = |key: &str| -> String {
        match meta.get(key) {
            Some(Value::String(s)) => s.clone(),
            Some(v) if !v.is_null() => v.to_string(),
            _ => String::new(),
        }
    };
    let joined = format!("{} - {}", text("artist"), text("title"));
    let trimmed = joined.trim_matches(|c| c == ' ' || c == '-');
    let base = if trimmed.is_empty() {
        format!("1music-{h}")
    } else {
        trimmed.to_string()
    };
    let cleaned: String = base
        .chars()
        .map(|c| if "\\/:*?\"<>|".contains(c) { '_' } else { c })
        .collect();
    let short: String = cleaned.chars().take(80).collect();
    format!("{short}.webm")
}

async fn proxy_1music(range: Option<&str>, h: &str, dl: bool) -> Response {
    if !(16..=64).contains(&h.len()) || !h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return send_err(400, "曲目标识无效");
    }
    let (url, meta) = match onemusic_resolve(h).await {
        Ok(v) => v,
        Err(OneMusicError::Value(msg)) => return send_err(404, &msg),
        Err(OneMusicError::Http(code)) => return send_err(502, &format!("来源返回 HTTP {code}")),
        Err(OneMusicError::Other) => return send_err(502, "来源暂不可达"),
    };
    match open_media(&url, Some("https://1music.cc/"), range).await {
        Ok(resp) => relay(resp, dl, &one_music_name(&meta, h)).await,
        Err(err) => media_error_response(err),
    }
}

// ---------------------------------------------------------------------------------------------
// GET routes
// ---------------------------------------------------------------------------------------------

fn status_json() -> Value {
    let st = state();
    json!({
        "sources": [
            {"name": CHART_NAME, "capabilities": ["中文热歌榜榜单数据", "日/周/月热度榜"]},
            {"name": "网易云音乐 · FLAC", "capabilities": ["中文歌曲搜索", "无损 FLAC 在线播放", "第三方解析"]},
            {"name": "Wikimedia Commons", "capabilities": ["开放音频搜索", "无损在线播放", "逐文件许可复核下载"]},
            {"name": "Internet Archive", "capabilities": ["开放音频检索", "逐条授权检查", "公开原文件下载"]},
            {"name": "ccMixter", "capabilities": ["CC 授权创作音乐", "FLAC/WAV 无损在线播放", "开放下载"]},
            {"name": "1Music（有损）", "capabilities": ["第三方站点直链", "WebM/Opus 有损在线播放", "公开列表（搜索需验证码）"]}
        ],
        "scheduler": {
            "lastAttempt": st.last_attempt,
            "lastSuccess": st.last_success,
            "lastError": st.last_error,
            "running": st.running,
            "intervalSeconds": 7200,
            "timezone": "Asia/Shanghai",
        },
        "notice": "来源可达性与地区有关；官方平台播放仍遵循平台自身的地区、账号及订阅要求。",
    })
}

async fn handle_get(uri: &axum::http::Uri, headers: &HeaderMap) -> Response {
    let path = uri.path();
    let args = query_args(uri);
    let range = headers
        .get("range")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    let f: &dyn Fetch = &HttpFetch;
    match path {
        "/api/session" => send_json(200, &json!({"token": token()})),
        "/api/search" => {
            let q = arg(&args, "q", "").trim().to_string();
            let kind = arg(&args, "type", "track");
            let source = arg(&args, "source", "all");
            let n = q.chars().count();
            let ok = (1..=160).contains(&n)
                && matches!(kind.as_str(), "track" | "artist" | "album")
                && matches!(
                    source.as_str(),
                    "all" | "netease" | "commons" | "ccmixter" | "archive" | "1music"
                );
            if !ok {
                return send_err(400, "搜索条件无效");
            }
            let res = providers::search(
                f,
                &q,
                &kind,
                &source,
                arg(&args, "downloadable", "") == "1",
                arg(&args, "lossless", "") == "1",
            )
            .await;
            send_json(200, &res)
        }
        "/api/stream" => {
            let tid = arg(&args, "id", "");
            let dl = arg(&args, "dl", "") == "1";
            if let Some(sid) = tid.strip_prefix("netease:") {
                return proxy_netease(range.as_deref(), sid, dl).await;
            }
            if let Some(h) = tid.strip_prefix("1music:") {
                return proxy_1music(range.as_deref(), h, dl).await;
            }
            let Some(uid) = tid.strip_prefix("ccmixter:") else {
                return send_err(400, "不支持的音源");
            };
            let info = match ccmixter_info(f, uid).await {
                Ok(v) => v,
                Err(FetchError::Other(m)) if m == "作品标识无效" => {
                    return send_err(400, "作品标识无效");
                }
                Err(_) => return send_err(502, "来源暂不可达"),
            };
            let pick = if info.is_object() {
                ccmixter_pick(info.get("files"), None)
            } else {
                None
            };
            match pick {
                Some((_, _, url, _)) => proxy_audio(range.as_deref(), &url, dl).await,
                None => send_err(404, "未找到可播放音频"),
            }
        }
        "/api/charts" => {
            let period = arg(&args, "period", "daily");
            if !matches!(period.as_str(), "daily" | "weekly" | "monthly") {
                return send_err(400, "榜单周期无效");
            }
            send_json(200, &charts::charts(&db_path(), &period))
        }
        "/api/status" => send_json(200, &status_json()),
        "/manifest.webmanifest" | "/manifest.json" => respond(
            200,
            &[
                (
                    "Content-Type",
                    "application/manifest+json; charset=utf-8".to_string(),
                ),
                ("Content-Length", MANIFEST.len().to_string()),
                ("Cache-Control", "public, max-age=3600".to_string()),
            ],
            MANIFEST.as_bytes().to_vec(),
        ),
        "/icon.svg" | "/favicon.ico" => respond(
            200,
            &[
                ("Content-Type", "image/svg+xml".to_string()),
                ("Content-Length", ICON_SVG.len().to_string()),
                ("Cache-Control", "public, max-age=86400".to_string()),
            ],
            ICON_SVG.to_vec(),
        ),
        "/" | "/index.html" => respond(
            200,
            &[
                ("Content-Type", "text/html; charset=utf-8".to_string()),
                ("Content-Length", INDEX_HTML.len().to_string()),
                ("X-Content-Type-Options", "nosniff".to_string()),
                ("Referrer-Policy", "no-referrer".to_string()),
                ("Content-Security-Policy", CSP.to_string()),
            ],
            INDEX_HTML.as_bytes().to_vec(),
        ),
        _ => send_err(404, "未找到页面"),
    }
}

// ---------------------------------------------------------------------------------------------
// POST routes
// ---------------------------------------------------------------------------------------------

fn netloc_of(origin: &str) -> String {
    match url::Url::parse(origin) {
        Ok(u) => match (u.host_str(), u.port()) {
            (Some(host), Some(port)) => format!("{host}:{port}"),
            (Some(host), None) => host.to_string(),
            _ => String::new(),
        },
        Err(_) => String::new(),
    }
}

async fn handle_post(uri: &axum::http::Uri, headers: &HeaderMap, body: Vec<u8>) -> Response {
    // Same-origin token prevents drive-by requests against the local service.
    let supplied = headers
        .get("x-music-token")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    if supplied != token() {
        return send_err(403, "页面会话已失效，请刷新页面");
    }
    if let Some(origin) = headers.get("origin").and_then(|v| v.to_str().ok()) {
        let host = headers
            .get("host")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if netloc_of(origin) != host {
            return send_err(403, "只允许同源操作");
        }
    }
    let path = uri.path();
    let db = db_path();
    match path {
        "/api/refresh" => {
            let st = state();
            let recent = st
                .last_attempt
                .as_deref()
                .and_then(age_seconds)
                .map(|a| a < 60.0)
                .unwrap_or(false);
            if st.running || recent {
                return send_json(
                    202,
                    &json!({"status": "running_or_recent", "message": "更新进行中或刚更新，请稍后查看"}),
                );
            }
            tokio::spawn(async move {
                charts::sync_chart(&db).await;
            });
            send_json(
                202,
                &json!({"status": "queued", "message": "更新已提交，请稍后刷新榜单"}),
            )
        }
        "/api/download" => {
            let size_text = headers
                .get("content-length")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("0");
            let Ok(size) = size_text.trim().parse::<i64>() else {
                return send_err(400, "请求格式无效");
            };
            if size < 1 || size > 4096 {
                return send_err(400, "请求大小无效");
            }
            let Ok(parsed) = serde_json::from_slice::<Value>(&body) else {
                return send_err(400, "请求格式无效");
            };
            let Some(obj) = parsed.as_object() else {
                return send_err(400, "请求格式无效");
            };
            let Some(Value::String(track_id)) = obj.get("id") else {
                return send_err(400, "歌曲标识无效");
            };
            if track_id.chars().count() > 240 {
                return send_err(400, "歌曲标识无效");
            }
            let f: &dyn Fetch = &HttpFetch;
            match authorize_download(&db, track_id, f).await {
                Ok(v) => send_json(200, &v),
                Err(AuthError::Permission(msg)) => send_err(403, &msg),
                Err(AuthError::BadRequest) => send_err(400, "请求格式无效"),
                Err(AuthError::Upstream(e)) => send_err(502, &error_text(&e)),
            }
        }
        _ => send_err(404, "未知接口"),
    }
}

// ---------------------------------------------------------------------------------------------
// The single fallback handler, the CLI and the server
// ---------------------------------------------------------------------------------------------

async fn handle(req: Request) -> Response {
    let method = req.method().clone();
    let uri = req.uri().clone();
    let headers = req.headers().clone();
    match method {
        Method::GET => handle_get(&uri, &headers).await,
        Method::POST => {
            let body = axum::body::to_bytes(req.into_body(), 1024 * 1024)
                .await
                .map(|b| b.to_vec())
                .unwrap_or_default();
            handle_post(&uri, &headers, body).await
        }
        other => send_err(501, &format!("Unsupported method ('{}')", other.as_str())),
    }
}

fn usage() -> ! {
    eprintln!("usage: musicradar-api [--host HOST] [--port PORT]");
    std::process::exit(2);
}

fn main() {
    let mut host = std::env::var("HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let mut port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(8765);
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--host" => host = args.next().unwrap_or_else(|| usage()),
            "--port" => {
                port = args
                    .next()
                    .and_then(|p| p.parse().ok())
                    .unwrap_or_else(|| usage())
            }
            "--help" | "-h" => usage(),
            _ => usage(),
        }
    }
    let db = db_path();
    if let Err(e) = init_db(&db) {
        eprintln!("无法初始化数据库 {}: {e}", db.display());
        std::process::exit(1);
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime");
    rt.block_on(async move {
        let db_for_scheduler = db.clone();
        tokio::spawn(async move {
            charts::scheduler(db_for_scheduler).await;
        });
        let listener = match tokio::net::TcpListener::bind((host.as_str(), port)).await {
            Ok(l) => l,
            Err(e) => {
                eprintln!("无法监听 {host}:{port}: {e}");
                std::process::exit(1);
            }
        };
        eprintln!("音乐雷达 http://{host}:{port}");
        let app = Router::new().fallback(handle);
        let _ = axum::serve(listener, app).await;
    });
}

#[cfg(test)]
#[path = "tests.rs"]
mod tests;
