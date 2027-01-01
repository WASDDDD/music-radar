//! The tests of the Python original (`test_music.py`), ported: offline behaviour of the rights
//! checks, the chart history, the source mappings and the download authorization. The network
//! calls are replaced the way the Python tests patch `fetch_json`: a `Fetch` fake answering
//! canned JSON per URL prefix.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{Value, json};

use crate::charts::{charts, sync_chart_with};
use crate::core::{Fetch, FetchError, init_db, quality_fields, safe_url, with_state};
use crate::download::{AuthError, authorize_download};
use crate::providers::{
    archive_detail, ccmixter_pick, choose_archive_file, licenses_of, normalize_audius,
    normalize_musicbrainz,
};

struct FakeFetch {
    routes: Vec<(String, Value)>,
    calls: Mutex<Vec<String>>,
}

impl FakeFetch {
    fn new(routes: Vec<(&str, Value)>) -> FakeFetch {
        FakeFetch {
            routes: routes
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
            calls: Mutex::new(Vec::new()),
        }
    }

    fn calls(&self) -> Vec<String> {
        self.calls.lock().map(|c| c.clone()).unwrap_or_default()
    }
}

#[async_trait::async_trait]
impl Fetch for FakeFetch {
    async fn fetch_json(
        &self,
        url: &str,
        _timeout_ms: u64,
        _retries: u32,
    ) -> Result<Value, FetchError> {
        if let Ok(mut c) = self.calls.lock() {
            c.push(url.to_string());
        }
        for (prefix, v) in &self.routes {
            if url.starts_with(prefix) {
                return Ok(v.clone());
            }
        }
        Err(FetchError::Http(404))
    }
}

fn temp_db(tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("musicradar-api-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    dir.join("test.db")
}

fn block<F: std::future::Future>(f: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt")
        .block_on(f)
}

#[test]
fn license_recognition() {
    assert!(
        !licenses_of(&json!({"licenseurl": "https://creativecommons.org/licenses/by/4.0/"}))
            .is_empty()
    );
    assert!(
        licenses_of(
            &json!({"licenseurl": "https://creativecommons.org.evil.test/licenses/by/4.0/"})
        )
        .is_empty()
    );
    assert!(licenses_of(&json!({})).is_empty());
    assert!(
        !licenses_of(
            &json!({"licenseurl": ["https://creativecommons.org/publicdomain/zero/1.0/"]})
        )
        .is_empty()
    );
    assert!(
        licenses_of(&json!({"licenseurl": "https://creativecommons.org/licenses/by/5.0/"}))
            .is_empty()
    );
    assert!(
        !licenses_of(
            &json!({"licenseurl": "http://creativecommons.org/licenses/by-nc-sa/3.0/?x=1"})
        )
        .is_empty()
    );
}

#[test]
fn restricted_or_private_audio_is_blocked() {
    let meta = json!({"licenseurl": "https://creativecommons.org/licenses/by/4.0/"});
    assert!(
        choose_archive_file(
            &json!({"metadata": meta, "files": [{"name": "x.mp3", "private": "true"}]})
        )
        .is_none()
    );
    let mut restricted = meta.clone();
    restricted["access-restricted-item"] = json!("true");
    assert!(
        choose_archive_file(&json!({"metadata": restricted, "files": [{"name": "x.mp3"}]}))
            .is_none()
    );
    assert!(choose_archive_file(&json!({"metadata": {}, "files": [{"name": "x.mp3"}]})).is_none());
}

#[test]
fn download_rechecks_source_and_logs() {
    let db = temp_db("download");
    init_db(&db).expect("db");
    let data = json!({"metadata": {"title": "Test", "licenseurl": "https://creativecommons.org/licenses/by-sa/4.0/"}, "files": [{"name": "song.mp3"}]});
    let fake = FakeFetch::new(vec![("https://archive.org/metadata/test", data)]);
    let result = block(authorize_download(&db, "archive:test", &fake)).expect("allowed");
    assert_eq!(
        result["url"],
        json!("https://archive.org/download/test/song.mp3")
    );
    assert_eq!(
        fake.calls(),
        vec!["https://archive.org/metadata/test".to_string()]
    );
    let denied = block(authorize_download(&db, "itunes:123", &fake));
    assert!(
        matches!(denied, Err(AuthError::Permission(_))),
        "{denied:?}"
    );
    let conn = rusqlite::Connection::open(&db).expect("open");
    let mut stmt = conn
        .prepare("SELECT allowed FROM audit ORDER BY id")
        .expect("stmt");
    let flags: Vec<i64> = stmt
        .query_map([], |r| r.get(0))
        .expect("q")
        .filter_map(Result::ok)
        .collect();
    assert_eq!(flags, vec![1, 0]);
}

#[test]
fn network_path_guards() {
    assert!(!safe_url(
        "https://archive.org.evil.test/file",
        Some(&["archive.org"])
    ));
    assert!(!safe_url("http://archive.org/file", None));
    let fake = FakeFetch::new(vec![]);
    let err = block(archive_detail(&fake, "../private"));
    assert!(err.is_err());
    assert!(fake.calls().is_empty());
}

#[test]
fn daily_snapshot_is_idempotent_and_history_honest() {
    let db = temp_db("charts");
    init_db(&db).expect("db");
    let feed = json!({"playlist": {"tracks": [{"id": 1, "name": "song",
        "ar": [{"name": "artist"}], "al": {"name": "album", "picUrl": ""}}]}});
    assert!(sync_chart_with(&db, Ok(feed.clone())));
    assert!(sync_chart_with(&db, Ok(feed)));
    let data = charts(&db, "weekly");
    assert_eq!(data["coverageDays"], json!(1));
    assert_eq!(data["expectedDays"], json!(7));
    assert_eq!(data["items"][0]["score"], json!(100.0));
    assert!(data["message"].as_str().unwrap_or("").contains("历史不足"));
    with_state(|s| {
        s.running = false;
    });
    assert!(!sync_chart_with(
        &db,
        Err(FetchError::Other("TimeoutError".into()))
    ));
    assert_eq!(
        charts(&db, "daily")["items"].as_array().map(|a| a.len()),
        Some(1)
    );
    assert!(charts(&db, "daily")["error"].is_string());
    let _ = std::fs::remove_dir_all(db.parent().unwrap_or(std::path::Path::new("/")));
}

#[test]
fn audius_filters_unstreamable_and_gating() {
    let fake = json!({"data": [
        {"id": "a1", "title": "Playable", "is_streamable": true, "is_stream_gated": false,
         "is_downloadable": true, "is_download_gated": false, "user": {"name": "U"}, "permalink": "/u/track"},
        {"id": "a2", "title": "Locked", "is_streamable": false, "is_stream_gated": false, "user": {}},
        {"id": "a3", "title": "Gated", "is_streamable": true, "is_stream_gated": true, "user": {}},
    ]});
    let rows = normalize_audius(&fake);
    let titles: Vec<&str> = rows.iter().filter_map(|r| r["title"].as_str()).collect();
    assert_eq!(titles, vec!["Playable"]);
    assert_eq!(rows[0]["id"], json!("audius:a1"));
    assert_eq!(rows[0]["downloadable"], json!(true));
    assert!(
        rows[0]["preview"]
            .as_str()
            .unwrap_or("")
            .contains("/stream?")
    );
}

#[test]
fn musicbrainz_maps_metadata() {
    let fake = json!({"recordings": [{"id": "mb1", "title": "Song",
        "artist-credit": [{"name": "Artist", "artist": {"id": "x"}}],
        "releases": [{"title": "Album"}]}]});
    let rows = normalize_musicbrainz(&fake);
    assert_eq!(rows[0]["id"], json!("musicbrainz:mb1"));
    assert_eq!(rows[0]["artist"], json!("Artist"));
    assert_eq!(rows[0]["album"], json!("Album"));
    assert_eq!(rows[0]["downloadable"], json!(false));
    assert_eq!(
        rows[0]["url"],
        json!("https://musicbrainz.org/recording/mb1")
    );
}

#[test]
fn audius_download_requires_platform_permission() {
    let db = temp_db("audius");
    init_db(&db).expect("db");
    let denied = FakeFetch::new(vec![(
        "https://api.audius.co/v1/tracks/abc123?",
        json!({"data": {"is_downloadable": false, "is_download_gated": false}}),
    )]);
    let res = block(authorize_download(&db, "audius:abc123", &denied));
    assert!(matches!(res, Err(AuthError::Permission(_))), "{res:?}");
    let allowed = FakeFetch::new(vec![(
        "https://api.audius.co/v1/tracks/abc123?",
        json!({"data": {"title": "T", "is_downloadable": true, "is_download_gated": false, "license": "CC"}}),
    )]);
    let res = block(authorize_download(&db, "audius:abc123", &allowed)).expect("allowed");
    assert!(res["url"].as_str().unwrap_or("").contains("/download?"));
    let _ = std::fs::remove_dir_all(db.parent().unwrap_or(std::path::Path::new("/")));
}

#[test]
fn quality_fields_and_archive_prefers_lossless() {
    assert_eq!(quality_fields("flac")["lossless"], json!(true));
    assert_eq!(quality_fields("WAV")["lossless"], json!(true));
    assert_eq!(quality_fields("mp3")["lossless"], json!(false));
    let data = json!({"metadata": {"licenseurl": "https://creativecommons.org/licenses/by/4.0/"},
        "files": [{"name": "a.mp3"}, {"name": "b.flac"}, {"name": "c.wav"}]});
    assert_eq!(
        choose_archive_file(&data).expect("file")["name"],
        json!("b.flac")
    );
}

#[test]
fn ccmixter_pick_prefers_lossless_and_skips_zip() {
    let files = json!([
        {"file_nicname": "mp3", "download_url": "https://ccmixter.org/content/a.mp3"},
        {"file_nicname": "zip", "download_url": "https://ccmixter.org/content/a.zip"},
        {"file_nicname": "flac", "download_url": "https://ccmixter.org/content/a.flac"},
    ]);
    let pick = ccmixter_pick(Some(&files), None).expect("pick");
    assert_eq!(pick.1, "flac");
    let evil = json!([{"download_url": "https://evil.example/x.flac"}]);
    assert!(ccmixter_pick(Some(&evil), None).is_none());
}

#[tokio::test]
async fn http_routes_answer_like_the_python_server() {
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use tower::ServiceExt;

    let app = || axum::Router::new().fallback(crate::handle);
    let get = |uri: &str| {
        HttpRequest::builder()
            .uri(uri)
            .body(Body::empty())
            .expect("request")
    };
    let res = app().oneshot(get("/api/session")).await.expect("response");
    assert_eq!(res.status(), 200);
    assert_eq!(
        res.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .expect("body");
    let v: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(v["token"], json!(crate::core::token()));

    let res = app()
        .oneshot(get("/api/charts?period=year"))
        .await
        .expect("response");
    assert_eq!(res.status(), 400);
    let body = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .expect("body");
    assert_eq!(
        String::from_utf8_lossy(&body),
        "{\"error\":\"榜单周期无效\"}"
    );

    let res = app().oneshot(get("/nope")).await.expect("response");
    assert_eq!(res.status(), 404);
    let res = app()
        .oneshot(get("/api/search?q=x&type=song"))
        .await
        .expect("response");
    assert_eq!(res.status(), 400);

    let res = app().oneshot(get("/")).await.expect("response");
    assert_eq!(res.status(), 200);
    assert!(res.headers().get("content-security-policy").is_some());

    let post = HttpRequest::builder()
        .method("POST")
        .uri("/api/download")
        .body(Body::from("{}"))
        .expect("req");
    let res = app().oneshot(post).await.expect("response");
    assert_eq!(res.status(), 403);

    let mut calls: HashMap<String, Value> = HashMap::new();
    calls.insert("a".into(), json!(1));
    assert_eq!(calls.len(), 1);
}
