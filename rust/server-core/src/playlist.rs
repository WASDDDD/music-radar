//! Playlist pages of the NetEase and QQ Music public playlist APIs — the port of the Netlify
//! function `netlify/functions/playlist.mjs` that `server.mjs` used to proxy to. The Rust server
//! now answers `/.netlify/functions/playlist` itself.
//!
//! Error texts are the function's own (`平台接口 HTTP <status>`, `网易云歌单不可读取，请检查是否公开`,
//! …); the route answers `200` with the page or `502` with `{"error": message}`.

use serde_json::{Map, Value, json};
use std::time::Duration;

const PAGE_SIZE: usize = 100;
const METING: &str = "https://api.qijieya.cn/meting/";

#[derive(Clone)]
struct Sources {
    netease_detail: String,
    netease_song_detail: String,
    qq_api: String,
    meting: String,
}

impl Default for Sources {
    fn default() -> Self {
        Sources {
            netease_detail: "https://music.163.com/api/v6/playlist/detail".to_string(),
            netease_song_detail: "https://music.163.com/api/v3/song/detail".to_string(),
            qq_api: "https://u.y.qq.com/cgi-bin/musicu.fcg".to_string(),
            meting: METING.to_string(),
        }
    }
}

fn client() -> Result<&'static httpc::Client, String> {
    static CLIENT: std::sync::OnceLock<Result<httpc::Client, String>> = std::sync::OnceLock::new();
    CLIENT
        .get_or_init(|| {
            httpc::Client::builder()
                .dns_resolver(playback_rs::doh::DohResolver::new())
                .build()
                .map_err(|e| e.to_string())
        })
        .as_ref()
        .map_err(|_| "platform request failed".to_string())
}

/// `getJSON(url, referer)`: `User-Agent: Mozilla/5.0`, the referer, 18 s over the whole exchange
/// and a non-2xx status as `平台接口 HTTP <status>`.
async fn get_json(url: &str, referer: &str) -> Result<Value, String> {
    let c = client()?;
    let fut = async {
        let resp = c
            .get(url)
            .header("User-Agent", "Mozilla/5.0")
            .header("Referer", referer)
            .send()
            .await
            .map_err(|_| "fetch failed".to_string())?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(format!("平台接口 HTTP {status}"));
        }
        let text = resp.text().await.map_err(|_| "fetch failed".to_string())?;
        serde_json::from_str::<Value>(&text).map_err(|e| format!("SyntaxError: {e}"))
    };
    match tokio::time::timeout(Duration::from_millis(18000), fut).await {
        Ok(r) => r,
        Err(_) => Err("TimeoutError: The operation was aborted due to timeout".to_string()),
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0 && !f.is_nan()),
        Value::String(s) => !s.is_empty(),
        _ => true,
    }
}

fn get<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    v.as_object().and_then(|o| o.get(key))
}

/// JavaScript `Number(v)` for the shapes here (numbers, numeric strings, null → 0, other → NaN).
fn js_number(v: Option<&Value>) -> f64 {
    match v {
        None => f64::NAN,
        Some(Value::Null) => 0.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) => {
            let t = s.trim();
            if t.is_empty() {
                0.0
            } else {
                t.parse::<f64>().unwrap_or(f64::NAN)
            }
        }
        Some(Value::Bool(b)) => f64::from(u8::from(*b)),
        _ => f64::NAN,
    }
}

fn js_string(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => {
            let f = n.as_f64().unwrap_or(0.0);
            if f.fract() == 0.0 && f.abs() < 9.0e15 {
                format!("{f:.0}")
            } else {
                f.to_string()
            }
        }
        Value::Bool(b) => b.to_string(),
        Value::Null => "null".to_string(),
        _ => "[object Object]".to_string(),
    }
}

fn str_or(a: Option<&Value>, b: &str) -> String {
    match a {
        Some(v) if truthy(v) => js_string(v),
        _ => b.to_string(),
    }
}

fn pick<'a>(a: Option<&'a Value>, b: Option<&'a Value>) -> Option<&'a Value> {
    match a {
        Some(v) if truthy(v) => Some(v),
        _ => b,
    }
}

fn is_safe_integer(n: f64) -> bool {
    n.is_finite() && n.fract() == 0.0 && n.abs() <= 9_007_199_254_740_991.0
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes()).collect()
}

fn meting_link(meting: &str, server: &str, kind: &str, id: &str) -> String {
    format!("{meting}?server={server}&type={kind}&id={}", enc(id))
}

/// `track(server, song)` of the function: the item object (id, name, artist, url, lrc, pic).
fn track(sources: &Sources, server: &str, song: &Value) -> Result<Value, String> {
    let id_v = if server == "netease" {
        get(song, "id").cloned()
    } else {
        pick(get(song, "mid"), get(song, "songmid")).cloned()
    };
    let id = match &id_v {
        Some(v) if truthy(v) => js_string(v),
        _ => return Err("平台返回曲目缺少 ID".to_string()),
    };
    let link = |kind: &str| meting_link(&sources.meting, server, kind, &id);
    let url = link("url");
    let lrc = link("lrc");
    let album_v = pick(get(song, "al"), get(song, "album"))
        .cloned()
        .unwrap_or_else(|| json!({}));
    let album = if album_v.is_object() {
        album_v
    } else {
        json!({})
    };
    let album_mid = pick(get(&album, "mid"), get(song, "albummid")).cloned();
    let name: String = {
        let mut picked: Option<String> = None;
        for key in ["name", "songname", "title"] {
            if let Some(v) = get(song, key)
                && truthy(v)
            {
                picked = Some(js_string(v));
                break;
            }
        }
        picked.unwrap_or_else(|| "未知曲目".to_string())
    };
    let artist: String = {
        let raw = [get(song, "ar"), get(song, "artists"), get(song, "singer")]
            .into_iter()
            .flatten()
            .find(|v| truthy(v))
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        raw.iter()
            .map(|s| get(s, "name").map(js_string).unwrap_or_default())
            .collect::<Vec<_>>()
            .join(" / ")
    };
    let pic = match get(&album, "picUrl") {
        Some(v) if truthy(v) => js_string(v),
        _ => match album_mid {
            Some(v) if truthy(&v) => format!(
                "https://y.gtimg.cn/music/photo_new/T002R300x300M000{}.jpg",
                js_string(&v)
            ),
            _ => String::new(),
        },
    };
    let mut item = Map::new();
    item.insert("id".into(), Value::String(id));
    item.insert("name".into(), Value::String(name));
    item.insert("artist".into(), Value::String(artist));
    item.insert("url".into(), Value::String(url));
    item.insert("lrc".into(), Value::String(lrc));
    item.insert("pic".into(), Value::String(pic));
    Ok(Value::Object(item))
}

async fn read_page_with(
    sources: &Sources,
    server: &str,
    id: &str,
    offset: usize,
) -> Result<Value, String> {
    if server == "netease" {
        let url = format!("{}?id={}&n=100000&s=0", sources.netease_detail, id);
        let body = get_json(&url, "https://music.163.com/").await?;
        let p = get(&body, "playlist").filter(|p| truthy(p));
        let code = get(&body, "code").cloned().unwrap_or(Value::Null);
        let track_ids = p
            .and_then(|p| get(p, "trackIds"))
            .and_then(|t| t.as_array())
            .cloned();
        if code != json!(200) || p.is_none() || track_ids.is_none() {
            return Err("网易云歌单不可读取，请检查是否公开".to_string());
        }
        let p = p.unwrap_or(&Value::Null);
        let track_ids = track_ids.unwrap_or_default();
        // Number(p.trackCount ?? p.trackIds.length)
        let total = match get(p, "trackCount") {
            Some(v) if !v.is_null() => js_number(Some(v)),
            _ => track_ids.len() as f64,
        };
        if !is_safe_integer(total) || total < 0.0 || track_ids.len() as f64 != total {
            return Err("网易云未返回完整曲目 ID，无法确认完整歌单".to_string());
        }
        let slice: Vec<String> = if offset >= track_ids.len() {
            Vec::new()
        } else {
            let end = (offset + PAGE_SIZE).min(track_ids.len());
            track_ids[offset..end]
                .iter()
                .map(|t| js_string(get(t, "id").unwrap_or(&Value::Null)))
                .collect()
        };
        let mut songs: Vec<Value> = get(p, "tracks")
            .and_then(|t| t.as_array())
            .cloned()
            .unwrap_or_default();
        let missing = slice.iter().any(|id| {
            !songs
                .iter()
                .any(|s| js_string(get(s, "id").unwrap_or(&Value::Null)) == *id)
        });
        if missing {
            let c_json = serde_json::to_string(
                &slice.iter().map(|id| json!({"id": id})).collect::<Vec<_>>(),
            )
            .unwrap_or_default();
            let ids_json = serde_json::to_string(&slice).unwrap_or_default();
            let url = format!(
                "{}?c={}&ids={}",
                sources.netease_song_detail,
                enc(&c_json),
                enc(&ids_json)
            );
            let detail = get_json(&url, "https://music.163.com/").await?;
            let dcode = get(&detail, "code").cloned().unwrap_or(Value::Null);
            let dsongs = get(&detail, "songs").and_then(|s| s.as_array()).cloned();
            if dcode != json!(200) || dsongs.is_none() {
                return Err("网易云曲目信息读取失败".to_string());
            }
            songs = dsongs.unwrap_or_default();
        }
        let mut items = Vec::with_capacity(slice.len());
        for sid in &slice {
            let found = songs
                .iter()
                .find(|s| js_string(get(s, "id").unwrap_or(&Value::Null)) == *sid);
            match found {
                Some(s) => items.push(track(sources, "netease", s)?),
                None => {
                    let mut item = Map::new();
                    item.insert("id".into(), Value::String(sid.clone()));
                    item.insert("name".into(), Value::String(format!("暂不可用曲目 {sid}")));
                    item.insert("artist".into(), Value::String("平台未返回曲目信息".into()));
                    item.insert(
                        "url".into(),
                        Value::String(meting_link(&sources.meting, "netease", "url", sid)),
                    );
                    item.insert(
                        "lrc".into(),
                        Value::String(meting_link(&sources.meting, "netease", "lrc", sid)),
                    );
                    item.insert("pic".into(), Value::String(String::new()));
                    items.push(Value::Object(item));
                }
            }
        }
        let next = offset + slice.len();
        let mut out = Map::new();
        out.insert("title".into(), Value::String(str_or(get(p, "name"), id)));
        out.insert("total".into(), json!(total as u64));
        out.insert("items".into(), Value::Array(items));
        out.insert("nextOffset".into(), json!(next));
        out.insert("complete".into(), Value::Bool((next as f64) >= total));
        return Ok(Value::Object(out));
    }
    // QQ Music
    let query = json!({
        "comm": {"ct": 24, "cv": 0},
        "req_0": {
            "module": "music.srfDissInfo.aiDissInfo",
            "method": "uniform_get_Dissinfo",
            "param": {
                "disstid": js_number(Some(&Value::String(id.to_string()))),
                "song_begin": offset,
                "song_num": PAGE_SIZE,
                "onlysonglist": 1,
            },
        },
    });
    let url = format!(
        "{}?data={}",
        sources.qq_api,
        enc(&serde_json::to_string(&query).unwrap_or_default())
    );
    let body = get_json(&url, "https://y.qq.com/").await?;
    let req = get(&body, "req_0");
    let data = req.and_then(|r| get(r, "data")).filter(|d| truthy(d));
    let ok = get(&body, "code").is_some_and(|c| c == &json!(0))
        && req
            .and_then(|r| get(r, "code"))
            .is_some_and(|c| c == &json!(0))
        && data
            .and_then(|d| get(d, "code"))
            .is_some_and(|c| c == &json!(0))
        && data
            .and_then(|d| get(d, "songlist"))
            .and_then(|s| s.as_array())
            .is_some();
    if !ok {
        return Err("QQ 歌单不可读取，请检查是否公开".to_string());
    }
    let data = data.unwrap_or(&Value::Null);
    let songlist = get(data, "songlist")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default();
    let total = match get(data, "dirinfo").and_then(|d| get(d, "songnum")) {
        Some(v) if !v.is_null() => js_number(Some(v)),
        _ => js_number(get(data, "total_song_num")),
    };
    if !is_safe_integer(total) || total < 0.0 {
        return Err("QQ 未返回歌单总数，无法确认完整歌单".to_string());
    }
    let mut items = Vec::with_capacity(songlist.len());
    for song in &songlist {
        items.push(track(sources, "tencent", song)?);
    }
    let next = offset + items.len();
    let dirinfo_title = get(data, "dirinfo").and_then(|d| get(d, "title"));
    let mut out = Map::new();
    out.insert("title".into(), Value::String(str_or(dirinfo_title, id)));
    out.insert("total".into(), json!(total as u64));
    out.insert("items".into(), Value::Array(items));
    out.insert("nextOffset".into(), json!(next));
    out.insert("complete".into(), Value::Bool((next as f64) >= total));
    Ok(Value::Object(out))
}

/// `readPage(server, id, offset)`: one page (up to 100 items) of a public playlist.
pub async fn read_page(server: &str, id: &str, offset: usize) -> Result<Value, String> {
    read_page_with(&Sources::default(), server, id, offset).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    struct Mock {
        base: String,
        seen: Arc<Mutex<Vec<String>>>,
    }

    impl Mock {
        fn start(routes: Vec<(&'static str, u16, String)>) -> Mock {
            let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
            let port = listener.local_addr().expect("addr").port();
            let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
            let seen2 = seen.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut s) = stream else { continue };
                    let mut buf = Vec::new();
                    let mut chunk = [0u8; 4096];
                    loop {
                        match s.read(&mut chunk) {
                            Ok(0) | Err(_) => break,
                            Ok(n) => {
                                buf.extend_from_slice(&chunk[..n]);
                                if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                    break;
                                }
                            }
                        }
                    }
                    let text = String::from_utf8_lossy(&buf).to_string();
                    let target = text.split_whitespace().nth(1).unwrap_or("/").to_string();
                    seen2.lock().expect("lock").push(target.clone());
                    let mut status = 404u16;
                    let mut body = String::from("{\"error\":\"not found\"}");
                    for (prefix, code, b) in &routes {
                        if target.starts_with(prefix) {
                            status = *code;
                            body = b.clone();
                            break;
                        }
                    }
                    let resp = format!(
                        "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                }
            });
            Mock {
                base: format!("http://127.0.0.1:{port}"),
                seen,
            }
        }

        fn sources(&self) -> Sources {
            Sources {
                netease_detail: format!("{}/ne-detail", self.base),
                netease_song_detail: format!("{}/ne-song", self.base),
                qq_api: format!("{}/qq", self.base),
                meting: "https://api.qijieya.cn/meting/".to_string(),
            }
        }
    }

    #[test]
    fn netease_page_maps_tracks_and_missing_songs() {
        let detail = r#"{"code":200,"playlist":{"name":"热歌榜","trackCount":3,"trackIds":[{"id":11},{"id":22},{"id":33}],"tracks":[{"id":11,"name":"甲","ar":[{"name":"A1"},{"name":"A2"}],"al":{"picUrl":"http://p/11.jpg"}}]}}"#;
        let songs = r#"{"code":200,"songs":[{"id":11,"name":"甲","ar":[{"name":"A1"},{"name":"A2"}],"al":{"picUrl":"http://p/11.jpg"}},{"id":22,"name":"乙","ar":[{"name":"B"}],"al":{"picUrl":"http://p/22.jpg"}}]}"#;
        let mock = Mock::start(vec![
            ("/ne-detail", 200, detail.to_string()),
            ("/ne-song", 200, songs.to_string()),
        ]);
        let t = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let page = t.block_on(async {
            read_page_with(&mock.sources(), "netease", "999", 0)
                .await
                .expect("page")
        });
        assert_eq!(page["title"], json!("热歌榜"));
        assert_eq!(page["total"], json!(3));
        assert_eq!(page["nextOffset"], json!(3));
        assert_eq!(page["complete"], json!(true));
        let items = page["items"].as_array().expect("items");
        assert_eq!(items.len(), 3);
        assert_eq!(items[0]["name"], json!("甲"));
        assert_eq!(items[0]["artist"], json!("A1 / A2"));
        assert_eq!(
            items[0]["url"],
            json!("https://api.qijieya.cn/meting/?server=netease&type=url&id=11")
        );
        assert_eq!(items[0]["pic"], json!("http://p/11.jpg"));
        assert_eq!(items[1]["name"], json!("乙"));
        assert_eq!(items[2]["id"], json!("33"));
        assert_eq!(items[2]["name"], json!("暂不可用曲目 33"));
        assert_eq!(items[2]["artist"], json!("平台未返回曲目信息"));
        let seen = mock.seen.lock().expect("lock").clone();
        assert!(
            seen[0].starts_with("/ne-detail?id=999&n=100000&s=0"),
            "{seen:?}"
        );
        assert!(
            seen[1].starts_with("/ne-song?c=%5B%7B%22id%22%3A%2211%22%7D"),
            "{seen:?}"
        );
    }

    #[test]
    fn netease_rejects_incomplete_playlist_and_bad_status() {
        let body = r#"{"code":200,"playlist":{"name":"x","trackCount":5,"trackIds":[{"id":1}]}}"#;
        let mock = Mock::start(vec![("/ne-detail", 200, body.to_string())]);
        let t = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let err = t
            .block_on(read_page_with(&mock.sources(), "netease", "1", 0))
            .expect_err("err");
        assert_eq!(err, "网易云未返回完整曲目 ID，无法确认完整歌单");

        let mock = Mock::start(vec![("/ne-detail", 403, "{}".to_string())]);
        let err = t
            .block_on(read_page_with(&mock.sources(), "netease", "1", 0))
            .expect_err("err");
        assert_eq!(err, "平台接口 HTTP 403");

        let body = r#"{"code":200,"playlist":{"name":"n","trackCount":1,"trackIds":[{"id":7}],"tracks":[{"id":7,"name":"s","ar":[],"al":{}}]}}"#;
        let mock = Mock::start(vec![("/ne-detail", 200, body.to_string())]);
        let page = t
            .block_on(read_page_with(&mock.sources(), "netease", "1", 0))
            .expect("page");
        assert_eq!(page["items"][0]["artist"], json!(""));
        assert_eq!(page["items"][0]["pic"], json!(""));
    }

    #[test]
    fn qq_page_reads_songlist_and_validates_total() {
        let body = r#"{"code":0,"req_0":{"code":0,"data":{"code":0,"dirinfo":{"title":"我的歌单","songnum":2},"songlist":[{"mid":"m1","name":"一","singer":[{"name":"S1"}],"album":{"mid":"am","name":"集"}},{"mid":"m2","songname":"二","singer":[],"album":{"name":"x"}}]}}}"#;
        let mock = Mock::start(vec![("/qq", 200, body.to_string())]);
        let t = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");
        let page = t
            .block_on(read_page_with(&mock.sources(), "tencent", "123", 0))
            .expect("page");
        assert_eq!(page["title"], json!("我的歌单"));
        assert_eq!(page["total"], json!(2));
        assert_eq!(page["complete"], json!(true));
        assert_eq!(page["items"][0]["id"], json!("m1"));
        assert_eq!(page["items"][0]["artist"], json!("S1"));
        assert_eq!(
            page["items"][0]["pic"],
            json!("https://y.gtimg.cn/music/photo_new/T002R300x300M000am.jpg")
        );
        assert_eq!(
            page["items"][0]["url"],
            json!("https://api.qijieya.cn/meting/?server=tencent&type=url&id=m1")
        );
        assert_eq!(page["items"][1]["name"], json!("二"));
        let seen = mock.seen.lock().expect("lock").clone();
        assert!(seen[0].starts_with("/qq?data="), "{seen:?}");

        let bad = r#"{"code":0,"req_0":{"code":0,"data":{"code":0,"dirinfo":{"title":"t"},"songlist":[]}}}"#;
        let mock = Mock::start(vec![("/qq", 200, bad.to_string())]);
        let err = t
            .block_on(read_page_with(&mock.sources(), "tencent", "123", 0))
            .expect_err("err");
        assert_eq!(err, "QQ 未返回歌单总数，无法确认完整歌单");
    }
}
