//! The search providers of the legacy API (the port of `server.py`'s `search_*` functions and of
//! `commons_provider.py`): ccMixter, NetEase (FLAC confirmed), 1Music, iTunes, Internet Archive,
//! Audius, MusicBrainz and Wikimedia Commons, and the `search()` aggregator.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};

use crate::core::{
    Fetch, FetchError, audio_ext, cached, client, quality_fields, quote, safe_url, truthy,
    urlencode,
};

// ---------------------------------------------------------------------------------------------
// Licenses and shared helpers
// ---------------------------------------------------------------------------------------------

fn cc_license_ok(v: &str) -> bool {
    // ^https?://creativecommons\.org/(?:(licenses/(by|by-sa|by-nc|by-nc-sa|by-nd|by-nc-nd)/[1-4]\.0)|(publicdomain/(zero/1\.0|mark/1\.0)))/?(?:[?#].*)?$
    let low = v.to_ascii_lowercase();
    let rest = low
        .strip_prefix("https://creativecommons.org/")
        .or_else(|| low.strip_prefix("http://creativecommons.org/"));
    let Some(mut rest) = rest else { return false };
    if let Some(i) = rest.find(['?', '#']) {
        rest = &rest[..i];
    }
    let rest = rest.strip_suffix('/').unwrap_or(rest);
    if let Some(r) = rest.strip_prefix("licenses/") {
        let mut parts = r.split('/');
        let kind = parts.next().unwrap_or("");
        let version = parts.next().unwrap_or("");
        let tail = parts.next();
        if tail.is_some() && !tail.unwrap_or("").is_empty() {
            return false;
        }
        let kind_ok = matches!(
            kind,
            "by" | "by-sa" | "by-nc" | "by-nc-sa" | "by-nd" | "by-nc-nd"
        );
        let version_ok = matches!(version, "1.0" | "2.0" | "3.0" | "4.0");
        return kind_ok && version_ok;
    }
    if let Some(r) = rest.strip_prefix("publicdomain/") {
        return matches!(r, "zero/1.0" | "mark/1.0");
    }
    false
}

/// `licenses_of(meta)`: the Creative Commons license URLs of an Archive/Commons metadata record.
pub fn licenses_of(meta: &Value) -> Vec<String> {
    let values: Vec<&Value> = match meta.get("licenseurl") {
        Some(Value::Array(a)) => a.iter().collect(),
        Some(v) => vec![v],
        None => Vec::new(),
    };
    values
        .into_iter()
        .filter_map(|v| v.as_str().map(|s| (s, cc_license_ok(s))))
        .filter(|(_, ok)| *ok)
        .map(|(s, _)| s.to_string())
        .collect()
}

/// `is_restricted(metadata)`: Archive's access-restriction flags.
pub fn is_restricted(metadata: &Value) -> bool {
    const FLAGS: [&str; 4] = [
        "is_dark",
        "access-restricted-item",
        "is_access_restricted",
        "restricted",
    ];
    FLAGS.iter().any(|k| match metadata.get(*k) {
        None => false,
        Some(Value::Null) => false,
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_f64().is_some_and(|f| f == 1.0),
        Some(Value::String(s)) => matches!(s.to_ascii_lowercase().as_str(), "true" | "1" | "yes"),
        Some(_) => false,
    })
}

fn py_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        Value::Bool(b) => {
            if *b {
                "True".to_string()
            } else {
                "False".to_string()
            }
        }
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// `as_text(v)`: a list joined with `; `, anything else as text (empty for null).
pub fn as_text(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => String::new(),
        Some(Value::Array(a)) => a.iter().map(py_text).collect::<Vec<_>>().join("; "),
        Some(other) => py_text(other),
    }
}

fn s(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(x)) => x.clone(),
        _ => String::new(),
    }
}

fn s_or(v: Option<&Value>, fallback: &str) -> String {
    match v {
        Some(Value::String(x)) if !x.is_empty() => x.clone(),
        _ => fallback.to_string(),
    }
}

fn str_field(v: &Value, key: &str) -> String {
    s(v.get(key))
}

// ---------------------------------------------------------------------------------------------
// ccMixter
// ---------------------------------------------------------------------------------------------

const CCMIX_API: &str = "https://ccmixter.org/api/query";
const CCMIX_REF: &str = "https://ccmixter.org/";

fn ccmix_pref(ext: &str) -> Option<u8> {
    match ext {
        "flac" => Some(0),
        "wav" => Some(1),
        "aif" | "aiff" => Some(2),
        "ogg" | "oga" | "opus" => Some(3),
        "m4a" => Some(4),
        "mp3" => Some(5),
        _ => None,
    }
}

/// `_ccmixter_pick(files, want)`: `(rank, ext, download_url, file_name)` of the best playable file
/// (FLAC/WAV win; only ccmixter.org downloads are accepted).
pub fn ccmixter_pick(
    files: Option<&Value>,
    want: Option<&str>,
) -> Option<(u8, String, String, String)> {
    let list = files?.as_array()?;
    let mut cands: Vec<(u8, String, String, String)> = Vec::new();
    for f in list {
        let Some(o) = f.as_object() else { continue };
        let u = str_field(f, "download_url");
        if !safe_url(&u, Some(&["ccmixter.org"])) {
            continue;
        }
        let ext = audio_ext(&u);
        let Some(pref) = ccmix_pref(&ext) else {
            continue;
        };
        let fname = match o.get("file_name").and_then(|v| v.as_str()) {
            Some(n) if !n.is_empty() => n.to_string(),
            _ => u.rsplit('/').next().unwrap_or("").to_string(),
        };
        cands.push((pref, ext, u, fname));
    }
    if cands.is_empty() {
        return None;
    }
    if let Some(w) = want
        && let Some(c) = cands.iter().find(|c| c.1 == w)
    {
        return Some(c.clone());
    }
    cands.sort_by_key(|c| c.0);
    Some(cands[0].clone())
}

fn ccmixter_cache_key(uid: &str) -> String {
    format!("ccmix:{uid}")
}

/// `ccmixter_info(upload_id)`: the upload's file list (cached 900 s), `Value::Null` if the API
/// answered an empty list.
pub async fn ccmixter_info(f: &dyn Fetch, upload_id: &str) -> Result<Value, FetchError> {
    let uid = upload_id.to_string();
    if !(1..=12).contains(&uid.len()) || !uid.bytes().all(|b| b.is_ascii_digit()) {
        return Err(FetchError::Other("作品标识无效".into()));
    }
    cached(
        ccmixter_cache_key(&uid),
        Duration::from_secs(900),
        || async {
            let q = urlencode(&[("f", "json"), ("ids", &uid), ("limit", "1")]);
            let data = f.fetch_json(&format!("{CCMIX_API}?{q}"), 6000, 1).await?;
            let Some(first) = data
                .as_array()
                .and_then(|a| a.first())
                .filter(|x| x.is_object())
            else {
                return Ok(Value::Null);
            };
            let files = first.get("files").cloned().unwrap_or_else(|| json!([]));
            Ok(json!({
                "title": first.get("upload_name").cloned().unwrap_or(Value::Null),
                "page": first.get("file_page_url").cloned().unwrap_or(Value::Null),
                "license_name": first.get("license_name").cloned().unwrap_or(Value::Null),
                "license_url": first.get("license_url").cloned().unwrap_or(Value::Null),
                "files": if truthy(&files) { files } else { json!([]) },
            }))
        },
    )
    .await
}

pub async fn search_ccmixter(f: &dyn Fetch, q: &str, kind: &str) -> Result<Vec<Value>, FetchError> {
    if kind != "track" {
        return Ok(Vec::new());
    }
    let params = urlencode(&[("f", "json"), ("search", q), ("limit", "8")]);
    let data = f
        .fetch_json(&format!("{CCMIX_API}?{params}"), 6000, 1)
        .await?;
    let Some(items) = data.as_array() else {
        return Ok(Vec::new());
    };
    let mut rows = Vec::new();
    for it in items {
        if !it.is_object() {
            continue;
        }
        let uid = it.get("upload_id").cloned().unwrap_or(Value::Null);
        let Some(pick) = ccmixter_pick(it.get("files"), None) else {
            continue;
        };
        if !truthy(&uid) {
            continue;
        }
        let uid_text = py_text(&uid);
        let qf = quality_fields(&pick.1);
        let lic = s_or(it.get("license_name"), "Creative Commons");
        let lurl = str_field(it, "license_url");
        let license = if lurl.is_empty() {
            lic
        } else {
            format!("{lic} · {lurl}")
        };
        let artist = {
            let r = str_field(it, "user_real_name");
            if r.is_empty() {
                s_or(it.get("user_name"), "未知创作人")
            } else {
                r
            }
        };
        rows.push(json!({
            "id": format!("ccmixter:{uid_text}"),
            "title": s_or(it.get("upload_name"), "未命名作品"),
            "artist": artist,
            "album": "",
            "cover": "",
            "url": s_or(it.get("file_page_url"), CCMIX_REF),
            "preview": format!("/api/stream?id=ccmixter:{uid_text}"),
            "source": "ccMixter",
            "downloadable": true,
            "license": license,
            "format": qf["format"], "lossless": qf["lossless"], "quality": qf["quality"],
            "_downloadUrl": pick.2, "_licenseUrl": lurl,
        }));
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------------------------
// NetEase Cloud Music (lossless FLAC rows; each row's FLAC stream is confirmed)
// ---------------------------------------------------------------------------------------------

const NETEASE_SEARCH: &str = "https://music.163.com/api/cloudsearch/pc";
const NETEASE_REF: &str = "https://music.163.com/";
pub const METING_HOSTS: [&str; 2] = [
    "https://api.qijieya.cn/meting/",
    "https://api.injahow.cn/meting/",
];

/// `_netease_fetch(url)`: the NetEase API client (its own UA / Referer / Cookie, 8 s, 2 MB).
pub async fn netease_fetch(url: &str) -> Result<Value, FetchError> {
    if !safe_url(url, None) {
        return Err(FetchError::Other("来源地址无效".into()));
    }
    let c = client().map_err(|_| FetchError::Other("client".into()))?;
    let resp = c
        .get(url)
        .header(
            "User-Agent",
            "Mozilla/5.0 (Linux; Android 12) AppleWebKit/537.36",
        )
        .header("Referer", NETEASE_REF)
        .header("Accept", "application/json")
        .header("Cookie", "appver=2.0.2")
        .timeout(Duration::from_secs(8))
        .send()
        .await
        .map_err(|_| FetchError::Other("network".into()))?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(FetchError::Http(status));
    }
    let body = resp
        .bytes()
        .await
        .map_err(|_| FetchError::Other("network".into()))?;
    if body.len() > 2_000_000 {
        return Err(FetchError::Other("来源数据过大".into()));
    }
    serde_json::from_slice::<Value>(&body).map_err(|_| FetchError::Other("bad json".into()))
}

/// `_meting_url(host, sid, br)`.
pub fn meting_url(host: &str, sid: &str, br: &str) -> String {
    format!(
        "{host}?{}",
        urlencode(&[
            ("server", "netease"),
            ("type", "url"),
            ("id", sid),
            ("br", br)
        ])
    )
}

fn normalize_netease_song(song: &Value) -> Option<Value> {
    let sid = song.get("id").cloned().unwrap_or(Value::Null);
    if !truthy(&sid) {
        return None;
    }
    let sid_text = py_text(&sid);
    let artists: Vec<String> = song
        .get("ar")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    x.get("name")
                        .and_then(|n| n.as_str())
                        .filter(|n| !n.is_empty())
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();
    let artists = if artists.is_empty() {
        "未知艺人".to_string()
    } else {
        artists.join(" / ")
    };
    let album = song.get("al");
    let album_name = album
        .and_then(|a| a.get("name"))
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    let mut pic = album
        .and_then(|a| a.get("picUrl"))
        .and_then(|n| n.as_str())
        .unwrap_or("")
        .to_string();
    if pic.starts_with("http://") {
        pic = format!("https://{}", &pic[7..]);
    }
    Some(json!({
        "id": format!("netease:{sid_text}"),
        "title": s_or(song.get("name"), "未命名"),
        "artist": artists,
        "album": album_name,
        "cover": pic,
        "url": format!("https://music.163.com/#/song?id={sid_text}"),
        "preview": format!("/api/stream?id=netease:{sid_text}"),
        "source": "网易云音乐 · FLAC",
        "downloadable": true,
        "license": "第三方无损解析 · 仅供个人试听，请支持正版",
        "format": "FLAC", "lossless": true, "quality": "无损 FLAC",
    }))
}

/// `_netease_flac_ok(sid)`: confirm a track really resolves to a FLAC stream (checked with a
/// 4-byte Range probe against the Meting hosts; cached 900 s).
pub async fn netease_flac_ok(sid: &str) -> bool {
    let key = format!("nflac:{sid}");
    let res = cached(key, Duration::from_secs(900), || async {
        for host in METING_HOSTS {
            let url = meting_url(host, sid, "999000");
            if let Ok(c) = client()
                && let Ok(resp) = c
                    .get(&url)
                    .header("User-Agent", "Mozilla/5.0")
                    .header("Range", "bytes=0-3")
                    .timeout(Duration::from_secs(5))
                    .send()
                    .await
                && let Ok(body) = resp.bytes().await
            {
                return Ok(Value::Bool(body.get(..4) == Some(&b"fLaC"[..])));
            }
        }
        Ok(Value::Bool(false))
    })
    .await;
    matches!(res, Ok(Value::Bool(true)))
}

pub async fn search_netease(f: &dyn Fetch, q: &str, kind: &str) -> Result<Vec<Value>, FetchError> {
    if kind != "track" {
        return Ok(Vec::new());
    }
    let _ = f;
    let params = urlencode(&[("s", q), ("type", "1"), ("offset", "0"), ("limit", "15")]);
    let data = netease_fetch(&format!("{NETEASE_SEARCH}?{params}")).await?;
    let songs: Vec<Value> = data
        .get("result")
        .and_then(|r| r.get("songs"))
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();
    let mut rows: Vec<Value> = songs.iter().filter_map(normalize_netease_song).collect();
    if !rows.is_empty() {
        let ids: Vec<String> = rows
            .iter()
            .map(|r| {
                r["id"]
                    .as_str()
                    .unwrap_or("")
                    .split_once(':')
                    .map(|x| x.1.to_string())
                    .unwrap_or_default()
            })
            .collect();
        let mut set = tokio::task::JoinSet::new();
        for (i, id) in ids.into_iter().enumerate() {
            set.spawn(async move { (i, netease_flac_ok(&id).await) });
        }
        let mut flags = vec![false; rows.len()];
        while let Some(res) = set.join_next().await {
            if let Ok((i, ok)) = res {
                flags[i] = ok;
            }
        }
        rows = rows
            .into_iter()
            .enumerate()
            .filter(|(i, _)| flags[*i])
            .map(|(_, r)| r)
            .collect();
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------------------------
// 1Music (lossy WebM list)
// ---------------------------------------------------------------------------------------------

const ONEMUSIC_BASE: &str = "https://backend.1music.cc/";
const ONEMUSIC_REF: &str = "https://1music.cc/zh-CN";

fn onemusic_meta() -> &'static Mutex<HashMap<String, Value>> {
    static META: OnceLock<Mutex<HashMap<String, Value>>> = OnceLock::new();
    META.get_or_init(|| Mutex::new(HashMap::new()))
}

#[derive(Debug)]
pub enum OneMusicError {
    Value(String),
    Http(u16),
    Other,
}

/// `_1music_call(path, payload, timeout)`: JSON GET (or POST when a payload is given).
async fn onemusic_call(
    path: &str,
    payload: Option<&Value>,
    timeout: Duration,
) -> Result<Value, OneMusicError> {
    if !safe_url(ONEMUSIC_BASE, None) {
        return Err(OneMusicError::Value("来源地址无效".into()));
    }
    let c = client().map_err(|_| OneMusicError::Other)?;
    let url = format!("{ONEMUSIC_BASE}{path}");
    let mut req = c
        .request(
            if payload.is_some() {
                httpc::Method::POST
            } else {
                httpc::Method::GET
            },
            &url,
        )
        .header(
            "User-Agent",
            "Mozilla/5.0 (Linux; Android 12) AppleWebKit/537.36",
        )
        .header("Accept", "application/json")
        .header("Origin", "https://1music.cc")
        .header("Referer", ONEMUSIC_REF)
        .header("Content-Type", "application/json")
        .timeout(timeout);
    if let Some(p) = payload {
        req = req.body(serde_json::to_string(p).unwrap_or_default());
    }
    let resp = req.send().await.map_err(|_| OneMusicError::Other)?;
    let status = resp.status().as_u16();
    if !(200..300).contains(&status) {
        return Err(OneMusicError::Http(status));
    }
    let body = resp.bytes().await.map_err(|_| OneMusicError::Other)?;
    if body.len() > 4_000_000 {
        return Err(OneMusicError::Other);
    }
    serde_json::from_slice::<Value>(&body).map_err(|_| OneMusicError::Other)
}

/// `_1music_list()`: the rotating public list (cached 60 s).
async fn onemusic_list() -> Result<Vec<Value>, OneMusicError> {
    let key = "1music_list".to_string();
    let res = cached(key, Duration::from_secs(60), || async {
        match onemusic_call("", None, Duration::from_secs(20)).await {
            Ok(data) => Ok(data),
            Err(OneMusicError::Http(c)) => Err(FetchError::Http(c)),
            Err(OneMusicError::Value(_)) => Err(FetchError::Other("value".into())),
            Err(OneMusicError::Other) => Err(FetchError::Other("other".into())),
        }
    })
    .await
    .map_err(|e| match e {
        FetchError::Http(c) => OneMusicError::Http(c),
        _ => OneMusicError::Other,
    })?;
    let list: Vec<Value> = res
        .get("music_list")
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default();
    if let Ok(mut meta) = onemusic_meta().lock() {
        for it in &list {
            if let Some(h) = it.get("hash").and_then(|h| h.as_str())
                && it.get("song_hash").is_some_and(truthy)
            {
                meta.insert(h.to_string(), it.clone());
            }
        }
    }
    Ok(list)
}

pub async fn search_1music(_q: &str, kind: &str) -> Result<Vec<Value>, FetchError> {
    let _ = kind;
    let q = _q;
    let items = onemusic_list().await.map_err(|e| match e {
        OneMusicError::Http(c) => FetchError::Http(c),
        OneMusicError::Value(v) => FetchError::Other(v),
        OneMusicError::Other => FetchError::Other("other".into()),
    })?;
    let ql = q.trim().to_lowercase();
    let mut rows = Vec::new();
    for it in &items {
        let Some(h) = it
            .get("hash")
            .and_then(|h| h.as_str())
            .filter(|h| !h.is_empty())
        else {
            continue;
        };
        let title = s_or(it.get("title"), "未命名");
        let artist = str_field(it, "artist");
        let album = str_field(it, "album");
        if !ql.is_empty()
            && !format!("{title} {artist} {album}")
                .to_lowercase()
                .contains(&ql)
        {
            continue;
        }
        rows.push(json!({
            "id": format!("1music:{h}"),
            "title": title,
            "artist": if artist.is_empty() { "未知艺人".to_string() } else { artist },
            "album": album,
            "cover": s_or(it.get("thumbnail"), ""),
            "url": "https://1music.cc/zh-CN",
            "preview": format!("/api/stream?id=1music:{h}"),
            "source": "1Music · 有损(WebM)",
            "downloadable": true,
            "license": "第三方站点直链 · 仅供个人试听",
            "format": "WebM", "lossless": false, "quality": "WebM/Opus 有损",
        }));
    }
    Ok(rows)
}

/// `_1music_resolve(h)`: `(download_url, meta)` for a track hash.
pub async fn onemusic_resolve(h: &str) -> Result<(String, Value), OneMusicError> {
    let mut meta = onemusic_meta().lock().ok().and_then(|m| m.get(h).cloned());
    if meta.is_none() {
        if let Ok(list) = onemusic_list().await
            && let Some(found) = list
                .iter()
                .find(|it| it.get("hash").and_then(|x| x.as_str()) == Some(h))
        {
            meta = Some(found.clone());
        }
    }
    let Some(meta) = meta else {
        return Err(OneMusicError::Value("曲目不存在".into()));
    };
    let payload = json!({
        "title": str_field(&meta, "title"),
        "album": str_field(&meta, "album"),
        "artist": str_field(&meta, "artist"),
        "videoId": meta.get("videoId").cloned().unwrap_or(Value::Null),
        "song_hash": str_field(&meta, "song_hash"),
        "exp": meta.get("exp").cloned().unwrap_or(json!(0)),
        "request_format": "webm",
        "thumbnail": str_field(&meta, "thumbnail"),
    });
    let data = onemusic_call("download/", Some(&payload), Duration::from_secs(30)).await?;
    let url = s(data.get("download_url"));
    if url.is_empty() || !safe_url(&url, None) {
        return Err(OneMusicError::Value("未取得下载直链".into()));
    }
    Ok((url, meta))
}

// ---------------------------------------------------------------------------------------------
// Apple / iTunes preview search
// ---------------------------------------------------------------------------------------------

fn normalize_apple(row: &Value) -> Value {
    json!({
        "id": format!("itunes:{}", py_text(row.get("trackId").unwrap_or(&Value::Null))),
        "title": str_field(row, "trackName"),
        "artist": str_field(row, "artistName"),
        "album": str_field(row, "collectionName"),
        "cover": str_field(row, "artworkUrl100"),
        "url": str_field(row, "trackViewUrl"),
        "preview": str_field(row, "previewUrl"),
        "source": "Apple / iTunes",
        "downloadable": false,
        "license": "官方试听 / 平台播放，不提供音频下载",
        "format": "AAC", "lossless": false, "quality": "官方试听 · 完整无损需平台会员",
    })
}

async fn itunes_storefront(
    f: &dyn Fetch,
    q: &str,
    kind: &str,
    country: &str,
) -> Result<Vec<Value>, FetchError> {
    let attr = match kind {
        "artist" => "artistTerm",
        "album" => "albumTerm",
        _ => "songTerm",
    };
    let params = urlencode(&[
        ("term", q),
        ("entity", "song"),
        ("attribute", attr),
        ("country", country),
        ("limit", "30"),
        ("lang", "zh_tw"),
    ]);
    let data = f
        .fetch_json(
            &format!("https://itunes.apple.com/search?{params}"),
            5000,
            0,
        )
        .await?;
    let results = data
        .get("results")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default();
    Ok(results
        .iter()
        .filter(|x| x.get("trackId").is_some_and(truthy))
        .map(normalize_apple)
        .collect())
}

pub async fn search_itunes(f: &dyn Fetch, q: &str, kind: &str) -> Result<Vec<Value>, FetchError> {
    // The three storefronts are queried concurrently (their latency overlaps), then folded in
    // submission order (tw, hk, cn) — exactly the order the original's futures complete in.
    let (tw, hk, cn) = tokio::join!(
        itunes_storefront(f, q, kind, "tw"),
        itunes_storefront(f, q, kind, "hk"),
        itunes_storefront(f, q, kind, "cn"),
    );
    let mut rows: Vec<Value> = Vec::new();
    let mut seen: HashSet<(String, String, String)> = HashSet::new();
    for res in [tw, hk, cn] {
        let Ok(found) = res else { continue };
        for r in found {
            let key = (s(r.get("title")), s(r.get("artist")), s(r.get("album")));
            if seen.insert(key) {
                rows.push(r);
            }
        }
        if rows.len() >= 35 {
            break;
        }
    }
    rows.truncate(35);
    Ok(rows)
}

// ---------------------------------------------------------------------------------------------
// Internet Archive
// ---------------------------------------------------------------------------------------------

fn archive_term_clean(q: &str) -> String {
    let cleaned: String = q
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '_' || c.is_whitespace() || c == '-' {
                c
            } else {
                ' '
            }
        })
        .collect();
    cleaned.trim().to_string()
}

/// `archive_detail(identifier)`: the metadata document of one item (identifier validated first).
pub async fn archive_detail(f: &dyn Fetch, identifier: &str) -> Result<Value, FetchError> {
    let ok = (1..=200).contains(&identifier.len())
        && identifier
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
    if !ok {
        return Err(FetchError::Other("条目标识无效".into()));
    }
    f.fetch_json(
        &format!("https://archive.org/metadata/{}", quote(identifier)),
        6000,
        0,
    )
    .await
}

/// `choose_archive_file(data)`: the best open-licensed, public audio file of an item (FLAC, WAV,
/// M4A, OGG, MP3 in that order), or `None` when the item is restricted / has no open license.
pub fn choose_archive_file(data: &Value) -> Option<Value> {
    let meta = data.get("metadata").cloned().unwrap_or(json!({}));
    if is_restricted(&meta) || licenses_of(&meta).is_empty() {
        return None;
    }
    let pref = |ext: &str| -> Option<u8> {
        match ext {
            ".flac" => Some(0),
            ".wav" => Some(1),
            ".m4a" => Some(2),
            ".ogg" => Some(3),
            ".mp3" => Some(4),
            _ => None,
        }
    };
    let files = data
        .get("files")
        .and_then(|f| f.as_array())
        .cloned()
        .unwrap_or_default();
    let mut candidates: Vec<(u8, Value)> = Vec::new();
    for f in files {
        let name = str_field(&f, "name");
        let ext = match name.rsplit_once('.') {
            Some((_, e)) => format!(".{}", e.to_ascii_lowercase()),
            None => String::new(),
        };
        let Some(rank) = pref(&ext) else { continue };
        if is_restricted(&f) {
            continue;
        }
        if matches!(f.get("private"), Some(v) if py_text(v).to_ascii_lowercase().as_str() == "true" || py_text(v).to_ascii_lowercase() == "1")
        {
            continue;
        }
        if name.starts_with('/') || name.split('/').any(|p| p == "..") {
            continue;
        }
        candidates.push((rank, f));
    }
    candidates.sort_by_key(|c| c.0);
    candidates.into_iter().next().map(|c| c.1)
}

fn archive_row(identifier: &str, data: &Value) -> Value {
    let meta = data.get("metadata").cloned().unwrap_or(json!({}));
    let lics = licenses_of(&meta);
    let selected = choose_archive_file(data);
    let mut preview = String::new();
    let mut qf = quality_fields("");
    if let Some(sel) = &selected {
        let name = str_field(sel, "name");
        let url = format!(
            "https://archive.org/download/{}/{}",
            quote(identifier),
            quote(&name)
        );
        if safe_url(&url, Some(&["archive.org"])) {
            preview = url;
        }
        qf = quality_fields(&audio_ext(&name));
    }
    let downloadable = selected.is_some();
    json!({
        "id": format!("archive:{identifier}"),
        "title": as_text(Some(meta.get("title").unwrap_or(&Value::String(identifier.to_string())))),
        "artist": as_text(meta.get("creator").or(Some(&Value::String("未知创作者".to_string())))),
        "album": as_text(meta.get("album")),
        "cover": format!("https://archive.org/services/img/{}", quote(identifier)),
        "url": format!("https://archive.org/details/{}", quote(identifier)),
        "preview": preview,
        "source": "Internet Archive",
        "downloadable": downloadable,
        "license": if downloadable { lics.first().cloned().unwrap_or_default() } else { "授权未核实，请查看来源".to_string() },
        "format": qf["format"], "lossless": qf["lossless"], "quality": qf["quality"],
    })
}

pub async fn search_archive(f: &dyn Fetch, q: &str, kind: &str) -> Result<Vec<Value>, FetchError> {
    let term = archive_term_clean(q);
    if term.is_empty() {
        return Ok(Vec::new());
    }
    let field = match kind {
        "artist" => "creator",
        "album" => "album",
        _ => "title",
    };
    let query = format!("mediatype:audio AND {field}:\"{term}\"");
    let params = urlencode(&[
        ("q", &query),
        ("output", "json"),
        ("rows", "12"),
        ("page", "1"),
        ("fl[]", "identifier"),
    ]);
    let result = f
        .fetch_json(
            &format!("https://archive.org/advancedsearch.php?{params}"),
            8000,
            0,
        )
        .await?;
    let identifiers: Vec<String> = result
        .get("response")
        .and_then(|r| r.get("docs"))
        .and_then(|d| d.as_array())
        .map(|docs| {
            docs.iter()
                .filter_map(|x| {
                    x.get("identifier")
                        .and_then(|i| i.as_str())
                        .map(String::from)
                })
                .collect()
        })
        .unwrap_or_default();
    // Detail lookups in parallel; a failed detail becomes the "详情暂不可用" row of the original.
    let futs = identifiers.into_iter().map(|ident| async move {
        let id_for_fetch = ident.clone();
        let detail = cached(
            format!("archive-meta:{ident}"),
            Duration::from_secs(1800),
            || async { archive_detail(f, &id_for_fetch).await },
        )
        .await;
        match detail {
            Ok(data) => archive_row(&ident, &data),
            Err(_) => json!({
                "id": format!("archive:{ident}"),
                "title": ident,
                "artist": "详情暂不可用",
                "album": "",
                "cover": "",
                "url": format!("https://archive.org/details/{}", quote(&ident)),
                "preview": "",
                "source": "Internet Archive",
                "downloadable": false,
                "license": "待核实",
            }),
        }
    });
    Ok(futures::future::join_all(futs).await)
}

// ---------------------------------------------------------------------------------------------
// The aggregator (`search(q, kind, source, downloadable, lossless)`)
// ---------------------------------------------------------------------------------------------

/// One provider call, cached like the original's `cached(('search', name, q, kind), …, 600)`.
async fn provider_rows(
    f: &dyn Fetch,
    name: &str,
    q: &str,
    kind: &str,
) -> Result<Vec<Value>, FetchError> {
    let key = format!("search:{name}:{q}:{kind}");
    let cached_val = cached(key, Duration::from_secs(600), || async {
        let rows = match name {
            "itunes" => search_itunes(f, q, kind).await?,
            "audius" => search_audius(f, q, kind).await?,
            "musicbrainz" => search_musicbrainz(f, q, kind).await?,
            "archive" => search_archive(f, q, kind).await?,
            "ccmixter" => search_ccmixter(f, q, kind).await?,
            "netease" => search_netease(f, q, kind).await?,
            "1music" => search_1music(q, kind).await?,
            "commons" => search_commons(f, q, kind).await?,
            other => {
                return Err(FetchError::Other(format!("unknown provider {other}")));
            }
        };
        Ok(Value::Array(rows))
    })
    .await?;
    Ok(cached_val.as_array().cloned().unwrap_or_default())
}

/// `search(q, kind, source, downloadable, lossless)`: the provider mix of the original with its
/// 6.5 s deadline, per-source status list (in request order), the lossless filter (skipped for
/// an explicit 1music search) and the "lossless first, then by source name" ordering.
pub async fn search(
    f: &dyn Fetch,
    q: &str,
    kind: &str,
    source: &str,
    downloadable: bool,
    _lossless: bool,
) -> Value {
    let default = ["netease", "commons", "ccmixter"];
    let mut names: Vec<String> = if source == "all" {
        default.iter().map(|s| s.to_string()).collect()
    } else {
        vec![source.to_string()]
    };
    if downloadable {
        names.retain(|n| {
            matches!(
                n.as_str(),
                "audius" | "commons" | "archive" | "ccmixter" | "netease" | "1music"
            )
        });
        if names.is_empty() {
            return json!({"items": [], "sources": [{"name": source, "status": "success", "count": 0, "message": "此来源不提供授权下载"}]});
        }
    }
    type Fut<'a> = std::pin::Pin<
        Box<dyn std::future::Future<Output = (String, Result<Vec<Value>, FetchError>)> + Send + 'a>,
    >;
    let mut futs: Vec<Fut<'_>> = names
        .iter()
        .map(|n| {
            let n = n.clone();
            Box::pin(async move {
                let res = provider_rows(f, &n, q, kind).await;
                (n, res)
            }) as Fut<'_>
        })
        .collect();
    let mut items: Vec<Value> = Vec::new();
    let mut statuses: Vec<Value> = Vec::new();
    let mut pending: HashSet<String> = names.iter().cloned().collect();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(6500);
    while !pending.is_empty() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            break;
        }
        let taken = std::mem::take(&mut futs);
        match tokio::time::timeout(left, futures::future::select_all(taken)).await {
            Err(_) => break,
            Ok(((name, res), _idx, rest)) => {
                futs = rest;
                pending.remove(&name);
                match res {
                    Ok(rows) => {
                        let count = rows.len();
                        if downloadable {
                            items.extend(
                                rows.into_iter()
                                    .filter(|x| x.get("downloadable").is_some_and(truthy)),
                            );
                        } else {
                            items.extend(rows);
                        }
                        statuses.push(json!({"name": name, "status": "success", "count": count}));
                    }
                    Err(e) => {
                        statuses.push(json!({
                            "name": name, "status": "error", "error": crate::core::error_text(&e)
                        }));
                    }
                }
            }
        }
    }
    for n in &names {
        if pending.contains(n) {
            statuses.push(json!({"name": n, "status": "timeout", "error": "响应超时，已略过"}));
        }
    }
    let order: HashMap<&str, usize> = names
        .iter()
        .enumerate()
        .map(|(i, n)| (n.as_str(), i))
        .collect();
    statuses.sort_by_key(|s| {
        order
            .get(s.get("name").and_then(|n| n.as_str()).unwrap_or(""))
            .copied()
            .unwrap_or(99)
    });
    if source != "1music" {
        items.retain(|x| x.get("lossless").is_some_and(truthy));
    }
    items.sort_by(|a, b| {
        let ka = (!a.get("lossless").is_some_and(truthy), s(a.get("source")));
        let kb = (!b.get("lossless").is_some_and(truthy), s(b.get("source")));
        ka.cmp(&kb)
    });
    json!({"items": items, "sources": statuses})
}

// ---------------------------------------------------------------------------------------------
// Audius and MusicBrainz
// ---------------------------------------------------------------------------------------------

pub const AUDIUS_APP: &str = "MusicRadar";

pub fn audius_stream(track_id: &str) -> String {
    format!(
        "https://api.audius.co/v1/tracks/{}/stream?app_name={AUDIUS_APP}",
        quote(track_id)
    )
}

/// `search_audius`'s row mapping (pure, for tests and the network path).
pub fn normalize_audius(data: &Value) -> Vec<Value> {
    let mut rows = Vec::new();
    for t in data
        .get("data")
        .and_then(|d| d.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let id = t.get("id").cloned().unwrap_or(Value::Null);
        let title = t.get("title").cloned().unwrap_or(Value::Null);
        if !truthy(&id) || !truthy(&title) {
            continue;
        }
        let streamable = t.get("is_streamable").is_some_and(truthy);
        let gated = t.get("is_stream_gated").is_some_and(truthy);
        if !streamable || gated {
            continue;
        }
        let user = t.get("user").cloned().unwrap_or(json!({}));
        let permalink = s(t.get("permalink"));
        let url = if permalink.starts_with('/') {
            format!("https://audius.co{permalink}")
        } else {
            "https://audius.co".to_string()
        };
        let id_text = py_text(&id);
        rows.push(json!({
            "id": format!("audius:{id_text}"),
            "title": py_text(&title),
            "artist": s_or(user.get("name"), "未知艺人"),
            "album": "",
            "cover": t.get("artwork").and_then(|a| a.get("150x150")).and_then(|c| c.as_str()).unwrap_or(""),
            "url": url,
            "preview": audius_stream(&id_text),
            "source": "Audius",
            "downloadable": t.get("is_downloadable").is_some_and(truthy) && !t.get("is_download_gated").is_some_and(truthy),
            "license": s_or(t.get("license"), "平台流媒体"),
            "format": "MP3", "lossless": false, "quality": "完整 MP3（有损）",
        }));
    }
    rows
}

pub async fn search_audius(f: &dyn Fetch, q: &str, _kind: &str) -> Result<Vec<Value>, FetchError> {
    let params = urlencode(&[("query", q), ("limit", "25"), ("app_name", AUDIUS_APP)]);
    let data = f
        .fetch_json(
            &format!("https://api.audius.co/v1/tracks/search?{params}"),
            6000,
            0,
        )
        .await?;
    Ok(normalize_audius(&data))
}

fn mb_escape(q: &str) -> String {
    let mut out = String::new();
    for c in q.chars() {
        if "+-&|!(){}[]^\"~*?:\\/".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// `search_musicbrainz`'s row mapping.
pub fn normalize_musicbrainz(data: &Value) -> Vec<Value> {
    let mut rows = Vec::new();
    for r in data
        .get("recordings")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let id = r.get("id").cloned().unwrap_or(Value::Null);
        let title = r.get("title").cloned().unwrap_or(Value::Null);
        if !truthy(&id) || !truthy(&title) {
            continue;
        }
        let names: Vec<String> = r
            .get("artist-credit")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter(|x| x.is_object())
                    .filter_map(|x| {
                        x.get("name")
                            .and_then(|n| n.as_str())
                            .filter(|n| !n.is_empty())
                            .map(String::from)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let artist = if names.is_empty() {
            "未知艺人".to_string()
        } else {
            names.join(" / ")
        };
        let album = r
            .get("releases")
            .and_then(|x| x.as_array())
            .and_then(|a| a.first())
            .filter(|x| x.is_object())
            .and_then(|x| x.get("title"))
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        let id_text = py_text(&id);
        rows.push(json!({
            "id": format!("musicbrainz:{id_text}"),
            "title": py_text(&title),
            "artist": artist,
            "album": album,
            "cover": "",
            "url": format!("https://musicbrainz.org/recording/{id_text}"),
            "preview": "",
            "source": "MusicBrainz",
            "downloadable": false,
            "license": "目录元数据 · 播放请到官方平台",
            "format": "—", "lossless": false, "quality": "仅目录",
        }));
    }
    rows
}

static MB_LAST: Mutex<Option<std::time::Instant>> = Mutex::new(None);

async fn mb_pace() {
    let wait = {
        let mut last = MB_LAST.lock().unwrap_or_else(|e| e.into_inner());
        let wait = match *last {
            Some(t) => (Duration::from_millis(1100).saturating_sub(t.elapsed())).as_secs_f64(),
            None => 0.0,
        };
        *last = Some(std::time::Instant::now() + Duration::from_secs_f64(wait));
        wait
    };
    if wait > 0.0 {
        tokio::time::sleep(Duration::from_secs_f64(wait)).await;
    }
}

pub async fn search_musicbrainz(
    f: &dyn Fetch,
    q: &str,
    kind: &str,
) -> Result<Vec<Value>, FetchError> {
    let field = match kind {
        "artist" => "artist",
        "album" => "release",
        _ => "recording",
    };
    let query = format!("{field}:{}", mb_escape(q));
    let params = urlencode(&[("query", &query), ("fmt", "json"), ("limit", "15")]);
    mb_pace().await;
    let data = f
        .fetch_json(
            &format!("https://musicbrainz.org/ws/2/recording/?{params}"),
            6000,
            2,
        )
        .await?;
    Ok(normalize_musicbrainz(&data))
}

// ---------------------------------------------------------------------------------------------
// Wikimedia Commons (commons_provider.py)
// ---------------------------------------------------------------------------------------------

const COMMONS_API: &str = "https://commons.wikimedia.org/w/api.php";

fn html_unescape(v: &str) -> String {
    let mut out = String::with_capacity(v.len());
    let mut chars = v.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '&' {
            out.push(c);
            continue;
        }
        let mut entity = String::new();
        while let Some(&n) = chars.peek() {
            if n == ';' || entity.len() > 10 {
                break;
            }
            entity.push(n);
            chars.next();
        }
        if chars.peek() == Some(&';') {
            chars.next();
            let decoded = match entity.as_str() {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => {
                    if let Some(hex) = entity
                        .strip_prefix("#x")
                        .or_else(|| entity.strip_prefix("#X"))
                    {
                        u32::from_str_radix(hex, 16).ok().and_then(char::from_u32)
                    } else if let Some(dec) = entity.strip_prefix('#') {
                        dec.parse::<u32>().ok().and_then(char::from_u32)
                    } else {
                        None
                    }
                }
            };
            match decoded {
                Some(d) => out.push(d),
                None => {
                    out.push('&');
                    out.push_str(&entity);
                    out.push(';');
                }
            }
        } else {
            out.push('&');
            out.push_str(&entity);
        }
    }
    out
}

fn strip_tags(v: &str) -> String {
    let mut out = String::new();
    let mut in_tag = false;
    for c in v.chars() {
        match c {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => out.push(c),
            _ => {}
        }
    }
    out
}

/// `commons_provider.clean(value)`: strip tags, unescape HTML entities, trim, at most 1200 chars.
pub fn commons_clean(value: &str) -> String {
    let text = html_unescape(&strip_tags(value)).trim().to_string();
    text.chars().take(1200).collect()
}

/// `commons_provider.details(fetch, title)` → the `pages` list of one title.
pub async fn commons_details(f: &dyn Fetch, title: &str) -> Result<Vec<Value>, FetchError> {
    let params = urlencode(&[
        ("action", "query"),
        ("format", "json"),
        ("titles", title),
        ("prop", "imageinfo"),
        ("iiprop", "url|extmetadata|mime"),
    ]);
    let data = f
        .fetch_json(&format!("{COMMONS_API}?{params}"), 6000, 0)
        .await?;
    let pages: Vec<Value> = data
        .get("query")
        .and_then(|q| q.get("pages"))
        .and_then(|p| p.as_object())
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    Ok(pages)
}

/// `commons_provider.normalize(page, safe_url, licenses_of)`.
pub fn commons_normalize(page: &Value) -> Value {
    let page = if page.is_object() {
        page.clone()
    } else {
        json!({})
    };
    let info_list = page.get("imageinfo").and_then(|i| i.as_array()).cloned();
    let info = match info_list {
        Some(list) if !list.is_empty() && list[0].is_object() => list[0].clone(),
        _ => json!({}),
    };
    let ext = info
        .get("extmetadata")
        .and_then(|e| e.as_object())
        .cloned()
        .unwrap_or_default();
    let val = |k: &str| -> String {
        match ext.get(k) {
            Some(Value::Object(o)) => commons_clean(
                o.get("value")
                    .map(|v| {
                        if let Value::String(s) = v {
                            s.clone()
                        } else {
                            v.to_string()
                        }
                    })
                    .unwrap_or_default()
                    .as_str(),
            ),
            Some(Value::String(s)) => commons_clean(s),
            _ => String::new(),
        }
    };
    let url = str_field(&info, "url");
    let mut license_url = val("LicenseUrl");
    if license_url.starts_with("//") {
        license_url = format!("https:{license_url}");
    }
    let lics = licenses_of(&json!({"licenseurl": license_url}));
    let mime_ok = s(info.get("mime")).starts_with("audio/");
    let valid = !lics.is_empty() && safe_url(&url, Some(&["upload.wikimedia.org"])) && mime_ok;
    let title = str_field(&page, "title");
    let path = url::Url::parse(&url)
        .map(|u| u.path().to_string())
        .unwrap_or_default();
    let suffix = match path.rsplit_once('.') {
        Some((_, e)) => e.to_ascii_lowercase(),
        None => String::new(),
    };
    let fmt = if suffix.is_empty() {
        "音频".to_string()
    } else {
        suffix.to_uppercase()
    };
    let lossless = matches!(suffix.as_str(), "flac" | "wav" | "aif" | "aiff");
    let quality = if lossless {
        format!("无损 {fmt}")
    } else if valid {
        format!("高音质 {fmt}")
    } else {
        "许可待核实".to_string()
    };
    let obj_name = val("ObjectName");
    let display_title = if obj_name.is_empty() {
        title.strip_prefix("File:").unwrap_or(&title).to_string()
    } else {
        obj_name
    };
    let artist = {
        let a = val("Artist");
        if a.is_empty() {
            "查看文件页署名".to_string()
        } else {
            a
        }
    };
    let desc_url = {
        let d = str_field(&info, "descriptionurl");
        if d.is_empty() {
            format!("https://commons.wikimedia.org/wiki/{}", quote(&title))
        } else {
            d
        }
    };
    let lic_short = val("LicenseShortName");
    json!({
        "id": format!("commons:{title}"),
        "title": display_title,
        "artist": artist,
        "album": "",
        "cover": "",
        "url": desc_url,
        "preview": if valid { url.clone() } else { String::new() },
        "source": "Wikimedia Commons",
        "downloadable": valid,
        "license": if valid { format!("{lic_short} · {license_url}") } else { "许可待核实".to_string() },
        "format": fmt,
        "lossless": valid && lossless,
        "quality": if valid { quality } else { "许可待核实".to_string() },
        "_downloadUrl": url,
        "_licenseUrl": license_url,
    })
}

pub async fn search_commons(f: &dyn Fetch, q: &str, _kind: &str) -> Result<Vec<Value>, FetchError> {
    let term = archive_term_clean(q);
    let gsr = format!("filetype:audio {term}");
    let params = urlencode(&[
        ("action", "query"),
        ("format", "json"),
        ("generator", "search"),
        ("gsrsearch", &gsr),
        ("gsrnamespace", "6"),
        ("gsrlimit", "20"),
        ("prop", "imageinfo"),
        ("iiprop", "url|extmetadata|mime"),
    ]);
    let data = f
        .fetch_json(&format!("{COMMONS_API}?{params}"), 6000, 0)
        .await?;
    let pages: Vec<Value> = data
        .get("query")
        .and_then(|q| q.get("pages"))
        .and_then(|p| p.as_object())
        .map(|m| m.values().cloned().collect())
        .unwrap_or_default();
    Ok(pages.iter().map(commons_normalize).collect())
}
