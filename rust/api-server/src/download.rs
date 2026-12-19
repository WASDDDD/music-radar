//! `authorize_download(track_id)`: the per-source download authorization of the legacy API
//! (Commons file page, Audius creator flag, NetEase personal use, ccMixter open license, 1Music
//! direct link, Archive.org open license) and the `audit` row every call writes.

use std::path::Path;

use serde_json::{Value, json};

use crate::core::{Fetch, FetchError, connect, now_iso, quote, safe_url, truthy};
use crate::providers::{
    AUDIUS_APP, archive_detail, as_text, ccmixter_info, ccmixter_pick, choose_archive_file,
    commons_details, commons_normalize, licenses_of,
};

#[derive(Debug)]
pub enum AuthError {
    /// `PermissionError`: 403 with the message.
    Permission(String),
    /// `ValueError` / `TypeError` / `AttributeError`: 400 "请求格式无效".
    BadRequest,
    /// Any other failure: 502 with `error_text`.
    Upstream(FetchError),
}

impl From<FetchError> for AuthError {
    fn from(e: FetchError) -> Self {
        AuthError::Upstream(e)
    }
}

fn s(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(x)) => x.clone(),
        _ => String::new(),
    }
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(x) => x.clone(),
        other => other.to_string(),
    }
}

fn is_alnum(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.chars().count()) && s.chars().all(|c| c.is_ascii_alphanumeric())
}

fn is_hex(s: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&s.len()) && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The authorized download, or the error class the endpoint maps (403 / 400 / 502). Every call
/// also appends the `audit` row (the original's `finally`).
pub async fn authorize_download(
    db: &Path,
    track_id: &str,
    f: &dyn Fetch,
) -> Result<Value, AuthError> {
    let mut allowed = false;
    let mut license_url: Option<String> = None;
    let mut reason = "此来源不提供下载授权".to_string();
    let result = authorize_inner(&mut allowed, &mut license_url, &mut reason, track_id, f).await;
    if let Ok(conn) = connect(db) {
        let track: String = track_id.chars().take(240).collect();
        let _ = conn.execute(
            "INSERT INTO audit(at, track, allowed, license, reason) VALUES (?1, ?2, ?3, ?4, ?5)",
            rusqlite::params![now_iso(), track, i64::from(allowed), license_url, reason],
        );
    }
    result
}

async fn authorize_inner(
    allowed: &mut bool,
    license_url: &mut Option<String>,
    reason: &mut String,
    track_id: &str,
    f: &dyn Fetch,
) -> Result<Value, AuthError> {
    if let Some(title) = track_id.strip_prefix("commons:") {
        if !title.starts_with("File:") || title.chars().count() > 220 {
            return Err(AuthError::Permission("文件标识无效".into()));
        }
        let pages = commons_details(f, title).await?;
        let row = pages
            .first()
            .map(commons_normalize)
            .unwrap_or_else(|| json!({}));
        if !row.get("downloadable").is_some_and(truthy) {
            return Err(AuthError::Permission("文件当前未明确允许下载".into()));
        }
        let lic = s(row.get("_licenseUrl"));
        *license_url = Some(lic.clone());
        *allowed = true;
        *reason = "Commons 文件页开放许可，下载后须遵守署名等适用条件".to_string();
        return Ok(json!({
            "url": row.get("_downloadUrl").cloned().unwrap_or(Value::Null),
            "license": lic,
            "title": row.get("title").cloned().unwrap_or(Value::Null),
            "notice": reason.clone(),
        }));
    }
    if let Some(tid) = track_id.strip_prefix("audius:") {
        if !is_alnum(tid, 1, 30) {
            return Err(AuthError::Permission("音频标识无效".into()));
        }
        let url = format!(
            "https://api.audius.co/v1/tracks/{}?app_name={AUDIUS_APP}",
            quote(tid)
        );
        let data = f.fetch_json(&url, 6000, 0).await?;
        let t = data.get("data").cloned().unwrap_or_else(|| json!({}));
        let downloadable = t.get("is_downloadable").is_some_and(truthy)
            && !t.get("is_download_gated").is_some_and(truthy);
        if !downloadable {
            return Err(AuthError::Permission("该曲目未开启下载授权".into()));
        }
        let dl = format!(
            "https://api.audius.co/v1/tracks/{}/download?app_name={AUDIUS_APP}",
            quote(tid)
        );
        let lic = match t.get("license") {
            Some(v) if truthy(v) => py_str(v),
            _ => "创作者授权下载".to_string(),
        };
        *license_url = Some(lic.clone());
        *allowed = true;
        *reason = "创作者在 Audius 开启下载；请遵守平台与创作者条款".to_string();
        let title = match t.get("title") {
            Some(v) => as_text(Some(v)),
            None => tid.to_string(),
        };
        return Ok(json!({"url": dl, "license": lic, "title": title, "notice": reason.clone()}));
    }
    if let Some(sid) = track_id.strip_prefix("netease:") {
        if !(1..=12).contains(&sid.len()) || !sid.bytes().all(|b| b.is_ascii_digit()) {
            return Err(AuthError::Permission("歌曲标识无效".into()));
        }
        *allowed = true;
        *reason = "第三方无损解析，仅供个人试听与离线自用；请支持正版".to_string();
        return Ok(json!({
            "url": format!("/api/stream?id=netease:{}&dl=1", quote(sid)),
            "license": "个人使用（第三方解析）",
            "title": format!("网易云歌曲 {sid}"),
            "notice": reason.clone(),
        }));
    }
    if let Some(uid) = track_id.strip_prefix("ccmixter:") {
        let info = match ccmixter_info(f, uid).await {
            Ok(v) => v,
            Err(FetchError::Other(m)) if m == "作品标识无效" => {
                return Err(AuthError::BadRequest);
            }
            Err(e) => return Err(AuthError::Upstream(e)),
        };
        let valid = info.is_object() && ccmixter_pick(info.get("files"), None).is_some();
        if !valid {
            return Err(AuthError::Permission("该作品暂无可下载音频".into()));
        }
        let lic = match info.get("license_name") {
            Some(v) if truthy(v) => py_str(v),
            _ => "Creative Commons".to_string(),
        };
        let lurl = s(info.get("license_url"));
        let license = if lurl.is_empty() {
            lic
        } else {
            format!("{lic} · {lurl}")
        };
        *allowed = true;
        *reason = "ccMixter 开放许可作品；下载后请遵守署名/非商业等适用条款".to_string();
        let title = match info.get("title") {
            Some(v) if truthy(v) => as_text(Some(v)),
            _ => uid.to_string(),
        };
        return Ok(json!({
            "url": format!("/api/stream?id=ccmixter:{}&dl=1", quote(uid)),
            "license": license,
            "title": title,
            "notice": reason.clone(),
        }));
    }
    if let Some(h) = track_id.strip_prefix("1music:") {
        if !is_hex(h, 16, 64) {
            return Err(AuthError::Permission("曲目标识无效".into()));
        }
        *allowed = true;
        *reason = "第三方站点直链（WebM/Opus 有损），仅供个人试听与自用".to_string();
        return Ok(json!({
            "url": format!("/api/stream?id=1music:{}&dl=1", quote(h)),
            "license": "个人使用（第三方直链）",
            "title": format!("1Music {}", &h[..h.len().min(8)]),
            "notice": reason.clone(),
        }));
    }
    let Some(identifier) = track_id.strip_prefix("archive:") else {
        return Err(AuthError::Permission(reason.clone()));
    };
    let data = match archive_detail(f, identifier).await {
        Ok(v) => v,
        Err(FetchError::Other(m)) if m == "条目标识无效" => {
            return Err(AuthError::BadRequest);
        }
        Err(e) => return Err(AuthError::Upstream(e)),
    };
    let Some(file) = choose_archive_file(&data) else {
        return Err(AuthError::Permission(
            "未找到明确开放许可证下的公开音频文件".into(),
        ));
    };
    let meta = data.get("metadata").cloned().unwrap_or_else(|| json!({}));
    let lic = licenses_of(&meta).into_iter().next().unwrap_or_default();
    let name = s(file.get("name"));
    let url = format!(
        "https://archive.org/download/{}/{}",
        quote(identifier),
        quote(&name)
    );
    if !safe_url(&url, Some(&["archive.org"])) {
        return Err(AuthError::Permission("下载地址未通过校验".into()));
    }
    *license_url = Some(lic.clone());
    *allowed = true;
    *reason = "来源当前声明为开放许可；请保留署名并遵守非商业/禁止演绎等适用条件".to_string();
    let title = match meta.get("title") {
        Some(v) => as_text(Some(v)),
        None => identifier.to_string(),
    };
    Ok(json!({"url": url, "license": lic, "title": title, "notice": reason.clone()}))
}
