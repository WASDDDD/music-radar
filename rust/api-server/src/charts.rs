//! The chart side of the legacy API (port of `server.py`'s `sync_chart`, `charts` and the
//! `chart_days` table): one NetEase 热歌榜 snapshot per day, daily = the latest snapshot,
//! weekly/monthly = rank points accumulated over the last 7/30 days of snapshots.

use std::collections::HashMap;
use std::path::Path;
use std::time::Duration;

use serde_json::{Map, Value, json};

use crate::core::{
    CHART_NAME, CHART_URL, FetchError, age_seconds, biz_today, connect, error_text, now_iso, state,
    sync_unlock, try_sync_lock, with_state,
};
use crate::providers::netease_fetch;

fn artist_names(row: &Value) -> String {
    row.get("ar")
        .and_then(|a| a.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| {
                    x.get("name")
                        .and_then(|n| n.as_str())
                        .filter(|n| !n.is_empty())
                        .map(String::from)
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default()
        .join(" / ")
}

fn py_str(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        other => other.to_string(),
    }
}

/// The `items` of one snapshot, from the NetEase playlist response (`sync_chart`'s mapping).
pub fn chart_items_from_feed(data: &Value) -> Result<Vec<Value>, String> {
    let pl = data.get("playlist").cloned().unwrap_or(json!({}));
    let raw = pl
        .get("tracks")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();
    if raw.is_empty() {
        return Err("来源未返回榜单，保留旧数据".to_string());
    }
    let total = raw.len();
    let mut items = Vec::with_capacity(total);
    for (i, row) in raw.iter().enumerate() {
        let rank = i + 1;
        let id = row.get("id").cloned().unwrap_or(Value::Null);
        let name = row.get("name").cloned().unwrap_or(Value::Null);
        if !crate::core::truthy(&id) || !crate::core::truthy(&name) {
            return Err("榜单字段缺失".to_string());
        }
        let sid = py_str(&id);
        let al = row.get("al").cloned().unwrap_or(json!({}));
        items.push(json!({
            "id": format!("netease:{sid}"),
            "title": name,
            "artist": artist_names(row),
            "album": al.get("name").and_then(|n| n.as_str()).unwrap_or(""),
            "cover": al.get("picUrl").and_then(|n| n.as_str()).unwrap_or(""),
            "url": format!("https://music.163.com/song?id={sid}"),
            "preview": format!("/api/stream?id=netease:{sid}"),
            "source": CHART_NAME,
            "downloadable": true,
            "license": "第三方解析 · 个人使用",
            "lossless": true,
            "format": "FLAC",
            "quality": "无损 FLAC",
            "rank": rank,
            "score": total - rank + 1,
        }));
    }
    Ok(items)
}

/// `sync_chart()` given an already fetched (or failed) feed: stores the snapshot for the day in
/// UTC+8 and records the attempt in the shared state. Returns `false` when a sync is running or
/// the feed is invalid.
pub fn sync_chart_with(db: &Path, feed: Result<Value, FetchError>) -> bool {
    if !try_sync_lock() {
        return false;
    }
    with_state(|s| {
        s.running = true;
        s.last_attempt = Some(now_iso());
    });
    let outcome: Result<(), String> = (|| {
        let data = feed.map_err(|e| error_text(&e))?;
        let items = chart_items_from_feed(&data)?;
        let stamp = now_iso();
        let day = biz_today().format("%Y-%m-%d").to_string();
        let payload = serde_json::to_string(&Value::Array(items)).map_err(|e| e.to_string())?;
        let conn = connect(db).map_err(|e| e.to_string())?;
        conn.execute(
            "INSERT INTO chart_days VALUES (?1, ?2, ?3, ?4) ON CONFLICT(day) DO UPDATE SET collected=excluded.collected, updated=excluded.updated, payload=excluded.payload",
            rusqlite::params![day, stamp, stamp, payload],
        )
        .map_err(|e| e.to_string())?;
        with_state(|s| {
            s.last_success = Some(stamp);
            s.last_error = None;
        });
        Ok(())
    })();
    with_state(|s| s.running = false);
    sync_unlock();
    match outcome {
        Ok(()) => true,
        Err(message) => {
            with_state(|s| s.last_error = Some(message));
            false
        }
    }
}

/// `sync_chart()`: fetch the NetEase 热歌榜 and store the snapshot.
pub async fn sync_chart(db: &Path) -> bool {
    let feed = netease_fetch(CHART_URL).await;
    sync_chart_with(db, feed)
}

/// `charts(period)`: the chart document for `daily`, `weekly` or `monthly`.
pub fn charts(db: &Path, period: &str) -> Value {
    let days: i64 = match period {
        "weekly" => 7,
        "monthly" => 30,
        _ => 1,
    };
    let today = biz_today();
    let from = (today - chrono::Duration::days(days - 1))
        .format("%Y-%m-%d")
        .to_string();
    let to = today.format("%Y-%m-%d").to_string();
    let (latest, rows): (
        Option<(String, String, String, String)>,
        Vec<(String, String)>,
    ) = (|| {
        let conn = connect(db).ok()?;
        let latest = conn
            .query_row(
                "SELECT day, collected, updated, payload FROM chart_days ORDER BY day DESC LIMIT 1",
                [],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                },
            )
            .ok();
        let mut stmt = conn
            .prepare("SELECT day, payload FROM chart_days WHERE day>=?1 AND day<=?2 ORDER BY day")
            .ok()?;
        let rows = stmt
            .query_map(rusqlite::params![from, to], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .ok()?
            .filter_map(Result::ok)
            .collect::<Vec<_>>();
        Some((latest, rows))
    })()
    .unwrap_or((None, Vec::new()));
    let st = state();
    let stale = match &latest {
        None => true,
        Some((day, collected, _, _)) => {
            *day != to
                || age_seconds(collected)
                    .map(|age| age > 10800.0)
                    .unwrap_or(true)
        }
    };
    let label = match period {
        "weekly" => "网易云热歌榜·近7天热度榜",
        "monthly" => "网易云热歌榜·近30天热度榜",
        _ => "网易云热歌榜·今日快照",
    };
    let mut base = Map::new();
    base.insert("period".into(), Value::String(period.to_string()));
    base.insert("expectedDays".into(), json!(days));
    base.insert("coverageDays".into(), json!(rows.len()));
    base.insert(
        "updatedAt".into(),
        latest
            .as_ref()
            .map(|l| Value::String(l.2.clone()))
            .unwrap_or(Value::Null),
    );
    base.insert(
        "collectedAt".into(),
        latest
            .as_ref()
            .map(|l| Value::String(l.1.clone()))
            .unwrap_or(Value::Null),
    );
    base.insert("source".into(), Value::String(CHART_NAME.to_string()));
    base.insert(
        "error".into(),
        st.last_error
            .clone()
            .map(Value::String)
            .unwrap_or(Value::Null),
    );
    base.insert("stale".into(), Value::Bool(stale));
    base.insert(
        "method".into(),
        Value::String(
            "日榜为网易云音乐热歌榜的当日最新快照；周/月榜为本站最近7/30天每日最后一次快照的排名积分累计，缺席记0；不是平台官方周/月榜。".to_string(),
        ),
    );
    base.insert("label".into(), Value::String(label.to_string()));
    if period == "daily" {
        let items: Vec<Value> = latest
            .as_ref()
            .and_then(|l| serde_json::from_str::<Vec<Value>>(&l.3).ok())
            .unwrap_or_default();
        base.insert("items".into(), Value::Array(items));
        base.insert(
            "message".into(),
            Value::String(if stale {
                "显示最近成功快照".to_string()
            } else {
                "网易云音乐热歌榜当日最新快照".to_string()
            }),
        );
    } else {
        struct Entry {
            item: Value,
            score: f64,
            count: u32,
            id: String,
        }
        let mut order: Vec<usize> = Vec::new();
        let mut index: HashMap<String, usize> = HashMap::new();
        let mut entries: Vec<Entry> = Vec::new();
        for (_, payload) in &rows {
            let day_items: Vec<Value> = serde_json::from_str(payload).unwrap_or_default();
            let n = day_items.len();
            for item in &day_items {
                let rank = item.get("rank").and_then(|r| r.as_f64()).unwrap_or(0.0);
                let score = (n as f64 - rank + 1.0) / n as f64 * 100.0;
                let id = item.get("id").map(py_str).unwrap_or_default();
                match index.get(&id).copied() {
                    Some(i) => {
                        entries[i].item = item.clone();
                        entries[i].score += score;
                        entries[i].count += 1;
                    }
                    None => {
                        index.insert(id.clone(), entries.len());
                        order.push(entries.len());
                        entries.push(Entry {
                            item: item.clone(),
                            score,
                            count: 1,
                            id,
                        });
                    }
                }
            }
        }
        let mut sorted: Vec<&Entry> = entries.iter().collect();
        sorted.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.id.cmp(&b.id))
        });
        sorted.truncate(100);
        let out: Vec<Value> = sorted
            .iter()
            .enumerate()
            .map(|(i, e)| {
                let mut obj = e.item.as_object().cloned().unwrap_or_default();
                obj.insert("rank".into(), json!(i + 1));
                obj.insert("score".into(), json!((e.score * 100.0).round() / 100.0));
                obj.insert("appearances".into(), json!(e.count));
                Value::Object(obj)
            })
            .collect();
        let _ = order;
        base.insert("items".into(), Value::Array(out));
        let tail = if rows.len() < days as usize {
            "历史不足，持续运行后自动补齐。"
        } else {
            "滚动周期统计。"
        };
        base.insert(
            "message".into(),
            Value::String(format!("已积累 {}/{} 天真实数据。{tail}", rows.len(), days)),
        );
    }
    Value::Object(base)
}

/// The scheduler (`scheduler(stop)`): an immediate sync, then every 2 h on success, or 5 m / 30 m
/// / 2 h + jitter after 1 / 2 / 3+ failures.
pub async fn scheduler(db: std::path::PathBuf) {
    let mut failures: u32 = 0;
    let mut delay_secs: u64 = 0;
    loop {
        if delay_secs > 0 {
            tokio::time::sleep(Duration::from_secs(delay_secs)).await;
        }
        let ok = sync_chart(&db).await;
        failures = if ok { 0 } else { failures + 1 };
        delay_secs = if ok {
            7200
        } else {
            let table = [300u64, 1800, 7200];
            table[((failures.max(1) - 1) as usize).min(2)] + jitter(30)
        };
    }
}

fn jitter(max: u64) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    u64::from(nanos % (max as u32 + 1))
}
