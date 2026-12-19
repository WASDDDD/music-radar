//! State, configuration, SQLite and HTTP plumbing of the legacy 音乐雷达 API (the port of
//! `server.py`'s module level: `connect`, `init_db`, `safe_url`, `fetch_json`, `cached`,
//! `quality_fields`, `error_text`, the toggleable state and the session token).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDate, Utc};
use serde_json::Value;

pub const CHART_URL: &str = "https://music.163.com/api/v6/playlist/detail?id=3778678&n=100";
pub const CHART_NAME: &str = "网易云音乐 · 热歌榜";
/// UTC+8, the timezone the chart days are counted in.
pub const BIZ_OFFSET_SECS: i64 = 8 * 3600;

#[derive(Clone, Default)]
pub struct ChartState {
    pub last_attempt: Option<String>,
    pub last_success: Option<String>,
    pub last_error: Option<String>,
    pub running: bool,
}

static STATE: Mutex<ChartState> = Mutex::new(ChartState {
    last_attempt: None,
    last_success: None,
    last_error: None,
    running: false,
});

pub fn state() -> ChartState {
    STATE.lock().map(|s| s.clone()).unwrap_or_default()
}

/// `STATE.update(...)`: run `f` with the locked state.
pub fn with_state<R>(f: impl FnOnce(&mut ChartState) -> R) -> R {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    f(&mut g)
}

static SYNC_LOCK: AtomicBool = AtomicBool::new(false);

/// `SYNC_LOCK.acquire(blocking=False)`: one chart sync at a time.
pub fn try_sync_lock() -> bool {
    SYNC_LOCK
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_ok()
}

pub fn sync_unlock() {
    SYNC_LOCK.store(false, Ordering::SeqCst);
}

static CACHE: OnceLock<Mutex<HashMap<String, (Instant, Value)>>> = OnceLock::new();

fn cache_map() -> &'static Mutex<HashMap<String, (Instant, Value)>> {
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `cached(key, builder, ttl)`: memoise a JSON value for `ttl` seconds (the cache is dropped
/// when it grows past 400 entries).
pub async fn cached<F, Fut>(key: String, ttl: Duration, build: F) -> Result<Value, FetchError>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<Value, FetchError>>,
{
    {
        let map = cache_map().lock().unwrap_or_else(|e| e.into_inner());
        if let Some((until, value)) = map.get(&key)
            && *until > Instant::now()
        {
            return Ok(value.clone());
        }
    }
    let value = build().await?;
    {
        let mut map = cache_map().lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 400 {
            map.clear();
        }
        map.insert(key, (Instant::now() + ttl, value.clone()));
    }
    Ok(value)
}

/// `now()`: `datetime.now(UTC).isoformat()`, e.g. `2026-12-19T06:12:34.123456+00:00`.
pub fn now_iso() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%S%.6f+00:00").to_string()
}

/// The current day in UTC+8 (`datetime.now(BIZ_TZ).date()`).
pub fn biz_today() -> NaiveDate {
    let shifted = Utc::now() + chrono::Duration::seconds(BIZ_OFFSET_SECS);
    shifted.date_naive()
}

/// Seconds between an isoformat timestamp (as written by `now_iso`) and now.
pub fn age_seconds(stamp: &str) -> Option<f64> {
    DateTime::parse_from_rfc3339(stamp)
        .ok()
        .map(|t| (Utc::now() - t.with_timezone(&Utc)).num_milliseconds() as f64 / 1000.0)
}

/// `secrets.token_urlsafe(32)`: 32 random bytes, base64url without padding.
static TOKEN: OnceLock<String> = OnceLock::new();

pub fn token() -> &'static str {
    TOKEN.get_or_init(|| {
        let mut bytes = [0u8; 32];
        let read = std::fs::File::open("/dev/urandom").and_then(|mut f| {
            use std::io::Read;
            f.read_exact(&mut bytes)
        });
        if read.is_err() {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            for (i, b) in bytes.iter_mut().enumerate() {
                *b = (nanos.wrapping_shr((i % 16) as u32 * 8) & 0xff) as u8;
            }
        }
        base64url(&bytes)
    })
}

fn base64url(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = ((b[0] as u32) << 16) | ((b[1] as u32) << 8) | b[2] as u32;
        out.push(TABLE[(n >> 18) as usize & 63] as char);
        out.push(TABLE[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(TABLE[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(TABLE[n as usize & 63] as char);
        }
    }
    out
}

/// `DB`: `MUSICRADAR_DB` or `music.sqlite3` in the working directory.
pub fn db_path() -> PathBuf {
    std::env::var("MUSICRADAR_DB")
        .ok()
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("music.sqlite3"))
}

pub fn connect(db: &Path) -> rusqlite::Result<rusqlite::Connection> {
    let conn = rusqlite::Connection::open(db)?;
    let _ = conn.busy_timeout(Duration::from_secs(15));
    Ok(conn)
}

/// `init_db()`: the two tables of the original (`chart_days`, `audit`).
pub fn init_db(db: &Path) -> rusqlite::Result<()> {
    let conn = connect(db)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
        CREATE TABLE IF NOT EXISTS chart_days (
          day TEXT PRIMARY KEY, collected TEXT NOT NULL, updated TEXT,
          payload TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS audit (
          id INTEGER PRIMARY KEY, at TEXT NOT NULL, track TEXT NOT NULL,
          allowed INTEGER NOT NULL, license TEXT, reason TEXT);",
    )
}

/// `safe_url(url, hosts)`: HTTPS only, no credentials, default port, a host, and in `hosts`
/// when one is given.
pub fn safe_url(url: &str, hosts: Option<&[&str]>) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if u.scheme() != "https" || !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    if !matches!(u.port(), None | Some(443)) || host.is_empty() {
        return false;
    }
    match hosts {
        Some(list) => list.contains(&host.as_str()),
        None => true,
    }
}

#[derive(Debug, Clone)]
pub enum FetchError {
    /// An HTTP answer with a non-2xx status (`urllib.error.HTTPError`).
    Http(u16),
    /// `HTTPError` that also carried a Retry-After (only used inside fetch_json's retry loop).
    HttpRetry(u16, f64),
    /// Anything else: unreachable, timeout, bad JSON, blocked redirect (`URLError`, `ValueError`).
    Other(String),
}

/// `error_text(exc)`: how API answers describe a failed upstream call.
pub fn error_text(err: &FetchError) -> String {
    match err {
        FetchError::Http(code) | FetchError::HttpRetry(code, _) => format!("来源返回 HTTP {code}"),
        FetchError::Other(_) => "来源暂不可达或响应无效，请稍后重试".to_string(),
    }
}

/// The providers' HTTP client (`fetch_json` and the friends): trait so tests can hand in canned
/// JSON (the Python tests patch `fetch_json`).
#[async_trait::async_trait]
pub trait Fetch: Send + Sync {
    /// `fetch_json(url, timeout, retries)`
    async fn fetch_json(
        &self,
        url: &str,
        timeout_ms: u64,
        retries: u32,
    ) -> Result<Value, FetchError>;
}

pub struct HttpFetch;

static CLIENT: OnceLock<Result<httpc::Client, String>> = OnceLock::new();

pub fn client() -> Result<&'static httpc::Client, String> {
    CLIENT
        .get_or_init(|| {
            httpc::Client::builder()
                .redirect(httpc::redirect::Policy::limited(10))
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|e| e.clone())
}

fn pseudo_random() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| (d.subsec_nanos() % 1_000_000) as f64 / 1_000_000.0)
        .unwrap_or(0.0)
}

/// `fetch_json(url, timeout=6, retries=0)`: GET with the metadata client's headers, a safe URL
/// before and after redirects, at most 5 MB, retried on 429/5xx and network errors.
pub async fn fetch_json(url: &str, timeout: Duration, retries: u32) -> Result<Value, FetchError> {
    if !safe_url(url, None) {
        return Err(FetchError::Other("来源地址无效".into()));
    }
    let c = client().map_err(|_| FetchError::Other("client".into()))?;
    let mut attempt: u32 = 0;
    loop {
        let fut = async {
            let resp = c
                .get(url)
                .header("User-Agent", "MusicRadar/1.0 (public metadata client)")
                .header("Accept", "application/json")
                .timeout(timeout)
                .send()
                .await;
            match resp {
                Err(_) => Err(FetchError::Other("network".into())),
                Ok(r) => {
                    let status = r.status().as_u16();
                    if !(200..300).contains(&status) {
                        let retry_after = r
                            .headers()
                            .get("retry-after")
                            .and_then(|v| v.to_str().ok())
                            .and_then(|s| s.trim().parse::<f64>().ok());
                        return Err(match retry_after {
                            Some(v) => FetchError::HttpRetry(status, v),
                            None => FetchError::Http(status),
                        });
                    }
                    if !safe_url(r.url().as_str(), None) {
                        return Err(FetchError::Other("来源重定向无效".into()));
                    }
                    match r.bytes().await {
                        Err(_) => Err(FetchError::Other("network".into())),
                        Ok(body) => {
                            if body.len() > 5_000_000 {
                                return Err(FetchError::Other("来源数据过大".into()));
                            }
                            serde_json::from_slice::<Value>(&body)
                                .map_err(|_| FetchError::Other("bad json".into()))
                        }
                    }
                }
            }
        };
        match fut.await {
            Ok(v) => return Ok(v),
            Err(FetchError::HttpRetry(code, after)) => {
                if !(code == 429 || (500..=504).contains(&code)) || attempt >= retries {
                    return Err(FetchError::Http(code));
                }
                attempt += 1;
                let delay = after.clamp(1.0, 3.0);
                tokio::time::sleep(Duration::from_secs_f64(delay + pseudo_random() / 4.0)).await;
            }
            Err(FetchError::Http(code)) => {
                if !(code == 429 || (500..=504).contains(&code)) || attempt >= retries {
                    return Err(FetchError::Http(code));
                }
                attempt += 1;
                tokio::time::sleep(Duration::from_secs_f64(1.0 + pseudo_random() / 4.0)).await;
            }
            Err(other) => {
                if attempt >= retries {
                    return Err(other);
                }
                attempt += 1;
                tokio::time::sleep(Duration::from_secs_f64(1.0 + pseudo_random() / 4.0)).await;
            }
        }
    }
}

#[async_trait::async_trait]
impl Fetch for HttpFetch {
    async fn fetch_json(
        &self,
        url: &str,
        timeout_ms: u64,
        retries: u32,
    ) -> Result<Value, FetchError> {
        fetch_json(url, Duration::from_millis(timeout_ms), retries).await
    }
}

/// `_audio_ext(u)`: the lower-case extension of the URL path, or empty.
pub fn audio_ext(u: &str) -> String {
    let Ok(parsed) = url::Url::parse(u) else {
        return String::new();
    };
    let path = parsed.path();
    match path.rsplit_once('.') {
        Some((_, ext)) => ext.to_ascii_lowercase(),
        None => String::new(),
    }
}

/// `quality_fields(fmt)`.
pub fn quality_fields(fmt: &str) -> Value {
    let f = fmt.to_ascii_lowercase();
    let (format, lossless, quality) = match f.as_str() {
        "flac" | "wav" | "aif" | "aiff" => {
            (f.to_uppercase(), true, format!("无损 {}", f.to_uppercase()))
        }
        "m4a" | "mp4" | "aac" => ("AAC".to_string(), false, "高音质 AAC".to_string()),
        "ogg" | "oga" | "opus" => (
            f.to_uppercase(),
            false,
            format!("高音质 {}", f.to_uppercase()),
        ),
        "mp3" => ("MP3".to_string(), false, "高音质 MP3".to_string()),
        _ => (
            if f.is_empty() {
                "音频".to_string()
            } else {
                f.to_uppercase()
            },
            false,
            "音频".to_string(),
        ),
    };
    serde_json::json!({"format": format, "lossless": lossless, "quality": quality})
}

/// JavaScript truthiness of a JSON value.
pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

/// `urllib.parse.quote(s, safe='')`: percent-encode everything but RFC 3986 unreserved.
pub fn quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn quote_plus(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `urllib.parse.urlencode` for string pairs: quote_plus (space → `+`).
pub fn urlencode(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", quote_plus(k), quote_plus(v)))
        .collect::<Vec<_>>()
        .join("&")
}
