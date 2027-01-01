use super::*;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::Arc;

/// A tiny one-request-at-a-time HTTP mock: answers by path prefix and records each request.
struct Mock {
    base: String,
    seen: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    fn start(routes: Vec<(&'static str, u16, String)>) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
        let port = listener.local_addr().expect("addr").port();
        let seen: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let base2 = format!("http://127.0.0.1:{port}");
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
                        body = b.replace("{base}", &base2);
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

    fn endpoints(&self) -> Endpoints {
        Endpoints {
            qq_api: format!("{}/qq", self.base),
            kugou_info: format!("{}/kugou", self.base),
            netease_detail: format!("{}/netease-detail", self.base),
            netease_search: format!("{}/netease-search", self.base),
            kuwo_info: format!("{}/kuwo-info", self.base),
            kuwo_search: format!("{}/kuwo-search", self.base),
            kuwo_mobi: format!("{}/kuwo-mobi", self.base),
            meting_hosts: [
                format!("{}/meting/", self.base),
                format!("{}/meting2/", self.base),
            ],
            gd: format!("{}/gd", self.base),
        }
    }
}

fn temp_engine() -> Arc<Engine> {
    let dir = std::env::temp_dir().join(format!("mr-test-{}", new_token()));
    Arc::new(Engine::new(dir).expect("engine"))
}

#[test]
fn kw_encrypt_query_matches_the_reference_vector() {
    let q = "user=0&corp=kuwo&source=kwplayer_ar_5.1.0.0_B_jiakong_vh.apk&p2p=1&type=convert_url2&sig=0&format=mp3&rid=455880";
    assert_eq!(
        kwdes::encrypt_query(q),
        "3HxQnWXTNdQ6RbicYxLOyHAu64fVpKoBz43BshH4RFaGBPBi+8dZdGuvz4Hu9TAfA75CH9prKR/wLP/IiYIvJoWxgCvU/gETNIqiGvqcuuscRcbgESVmpm7oNjCqzuWEIZJuWAS1Zw51wg8LZyTPJ2pjSIhT5B3R"
    );
}

#[test]
fn text_helpers_match_the_original() {
    assert_eq!(normalize_str(" 有何不可 (Live)! "), "有何不可(live)");
    assert_eq!(artist_set("许嵩/封茗囧菌"), "封茗囧菌|许嵩");
    assert_eq!(fold("有何不可（伴奏）"), "有何不可");
    assert_eq!(fold("有何不可（伴奏"), "有何不可伴奏");
    assert_eq!(to_simp("有何不可·愛"), "有何不可·爱");
    assert!(loose_name("有何不可 (Live)", "有何不可"));
    assert!(!loose_name("有何不可", "晴天"));
    assert_eq!(
        canon_key("有何不可（伴奏）", "许嵩/封茗囧菌"),
        canon_key("有何不可", "封茗囧菌 / 许嵩")
    );
    assert!(kuwo_bad("有何不可 伴奏"));
    assert!(kuwo_bad("DJ版 晴天"));
    assert!(!kuwo_bad("有何不可"));
    assert!(joox_bad("晴天 Remix"));
    assert!(!joox_bad("晴天"));
}

#[test]
fn validation_messages_match() {
    let t = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    t.block_on(async {
        let e = temp_engine();
        let ep = Endpoints::default();
        let err = official_impl(&ep, &e, &json!("tencent"), &json!("short"))
            .await
            .unwrap_err();
        assert_eq!(err, "PlaybackError:PARAM:无效的 QQ 歌曲标识");
        let err = official_impl(&ep, &e, &json!("kugou"), &json!("xyz"))
            .await
            .unwrap_err();
        assert_eq!(err, "PlaybackError:PARAM:无效的酷狗歌曲标识");
        let err = official_impl(&ep, &e, &json!("netease"), &json!("abc"))
            .await
            .unwrap_err();
        assert_eq!(err, "PlaybackError:PARAM:无效的网易歌曲标识");
        let err = official_impl(&ep, &e, &json!("kuwo"), &json!("1234567890123456"))
            .await
            .unwrap_err();
        assert_eq!(err, "PlaybackError:PARAM:无效的酷我歌曲标识");
        let err = official_impl(&ep, &e, &json!("bogus"), &json!("1"))
            .await
            .unwrap_err();
        assert_eq!(err, "PlaybackError:PARAM:不支持的音乐源");
        let err = resolve_with(&ep, &e, &json!({"source":"bogus","id":"1"}))
            .await
            .unwrap_err();
        assert_eq!(err, "PlaybackError:PARAM:不支持的音乐源");
        let err = resolve_with(&ep, &e, &Value::Null).await.unwrap_err();
        assert!(err.starts_with("TypeError: Cannot destructure"), "{err}");
    });
}

#[test]
fn kuwo_lyric_formats_lrc_lines() {
    let mock = Mock::start(vec![("/kuwo-info", 200, r#"{"data":{"lrclist":[{"lineLyric":"有何不可 - 许嵩","time":"0.0"},{"lineLyric":"天空好想下雨","time":"23.07"},{"lineLyric":"最后","time":"241.867"}]}}"#.to_string())]);
    let ep = mock.endpoints();
    let client = reqwest::Client::new();
    let t = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let out = t
        .block_on(kuwo_lyric_impl(&ep, &client, &json!("455880")))
        .expect("lyric");
    assert_eq!(
        out,
        "[00:00.00]有何不可 - 许嵩\n[00:23.07]天空好想下雨\n[04:01.87]最后"
    );
    assert_eq!(
        mock.seen.lock().expect("lock")[0],
        "/kuwo-info?musicId=455880&httpsStatus=1"
    );
}

#[test]
fn kuwo_search_parses_pseudo_json_rows() {
    let body = "{'abslist':[{'MUSICRID':'MUSIC_455880','NAME':'有何不可','ARTIST':'许嵩','ALBUM':'自定义','DURATION':'241','web_albumpic_short':'/120/s4s74/96/1.jpg'},{'MUSICRID':'MUSIC_2','SONGNAME':'A&nbsp;B','ARTIST':'X','ALBUM':'','DURATION':'0'}]}".to_string();
    let mock = Mock::start(vec![("/kuwo-search", 200, body)]);
    let ep = mock.endpoints();
    let client = reqwest::Client::new();
    let t = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    let rows = t.block_on(kuwo_search_impl(
        &ep,
        &client,
        &json!("有何不可"),
        &json!("许嵩"),
        Some(30.0),
        Some(1.0),
    ));
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["id"], json!("455880"));
    assert_eq!(rows[0]["dur"], json!(241));
    assert_eq!(
        rows[0]["pic"],
        json!("https://img1.kuwo.cn/star/albumcover/120/s4s74/96/1.jpg")
    );
    assert_eq!(rows[1]["name"], json!("A B"));
    let target = &mock.seen.lock().expect("lock")[0];
    assert!(target.starts_with("/kuwo-search?client=kt&all=%E6%9C%89%E4%BD%95%E4%B8%8D%E5%8F%AF+%E8%AE%B8%E5%B5%A9&pn=1&rn=30&uid=794762523"), "{target}");
    assert!(target.ends_with("&mobi=1"), "{target}");
}

#[test]
fn official_kuwo_and_netease_build_expected_requests() {
    let mock = Mock::start(vec![
            ("/kuwo-info", 200, r#"{"data":{"songinfo":{"songName":"有何不可","artist":"许嵩","album":"自定义","duration":"241","pic":"https://img/p.jpg"}}}"#.to_string()),
            ("/kuwo-mobi", 200, "url=http://cdn.example/455880.mp3\r\n".to_string()),
            ("/netease-detail", 200, r#"{"songs":[{"name":"有何不可","artists":[{"name":"许嵩"}],"album":{"name":"自定义"},"duration":241867}]}"#.to_string()),
        ]);
    let ep = mock.endpoints();
    let e = temp_engine();
    let t = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    t.block_on(async {
        let meta = official_impl(&ep, &e, &json!("kuwo"), &json!("455880"))
            .await
            .expect("kuwo");
        assert_eq!(meta["name"], json!("有何不可"));
        assert_eq!(meta["artist"], json!("许嵩"));
        assert_eq!(meta["expectedDuration"], json!(241));
        assert_eq!(meta["url"], json!("http://cdn.example/455880.mp3"));
        let meta = official_impl(&ep, &e, &json!("netease"), &json!("455880"))
            .await
            .expect("netease");
        assert_eq!(meta["expectedDuration"], json!(241.867));
        assert_eq!(
            meta["url"],
            json!(format!(
                "{}/meting/?server=netease&type=url&id=455880",
                mock.base
            ))
        );
        assert_eq!(
            meta["urls"][1],
            json!(format!(
                "{}/meting2/?server=netease&type=url&id=455880",
                mock.base
            ))
        );
    });
    let seen = mock.seen.lock().expect("lock").clone();
    assert!(
        seen.iter()
            .any(|s| s.starts_with("/netease-detail?id=455880&ids=%5B%22455880%22%5D")),
        "{seen:?}"
    );
    assert!(seen.iter().any(|s| s.starts_with("/kuwo-mobi?f=kuwo&q=3HxQnWXTNdQ6RbicYxLOyHAu64fVpKoBz43BshH4RFaGBPBi%2B8dZdGuvz4Hu9TAfA75CH9prKR%2FwLP%2FIiYIvJoWxgCvU%2FgETNIqiGvqcuuscRcbgESVmpm7oNjCqzuWEIZJuWAS1Zw51wg8LZyTPJ2pjSIhT5B3R")), "{seen:?}");
}

#[test]
fn resolve_serves_verified_cache_entries_and_get_media_finds_them() {
    let dir = std::env::temp_dir().join(format!("mr-test-{}", new_token()));
    std::fs::create_dir_all(&dir).expect("dir");
    let file = dir.join("cached.audio");
    std::fs::write(&file, vec![0u8; 8192]).expect("write");
    let entry = json!({"file": file.to_string_lossy(), "size": 8192, "mime": "audio/mpeg", "duration": 241.867755, "expectedDuration": 241, "source": "netease", "id": "455880", "name": "有何不可", "artist": "许嵩", "album": "自定义", "codec": "mp3", "substituted": true});
    let mut manifest = Map::new();
    manifest.insert(canon_key("有何不可", "许嵩"), entry);
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string(&Value::Object(manifest)).expect("json"),
    )
    .expect("write manifest");
    let e = Arc::new(Engine::new(dir).expect("engine"));
    let t = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    t.block_on(async {
        let out = resolve_with(
            &Endpoints::default(),
            &e,
            &json!({"source":"kuwo","id":"1","name":"有何不可 (Live)","artist":"许嵩"}),
        )
        .await
        .expect("cached");
        assert_eq!(out["cached"], json!(true));
        assert_eq!(out["source"], json!("netease"));
        assert_eq!(out["name"], json!("有何不可"));
        assert_eq!(out["duration"], json!(241.867755));
        assert_eq!(out["verifiedFull"], json!(true));
        let url = out["url"].as_str().expect("url").to_string();
        assert!(url.starts_with("/media/"), "{url}");
        let token = url.trim_start_matches("/media/");
        let media = get_media_with(&e, &json!(token));
        assert_eq!(media["file"], json!(file.to_string_lossy()));
        assert_eq!(media["size"], json!(8192));
        assert_eq!(media["mime"], json!("audio/mpeg"));
        assert_eq!(get_media_with(&e, &json!("not-a-token")), Value::Null);
        assert_eq!(
            get_media_with(&e, &json!("0123456789abcdef0123456789abcdef0123")),
            undefined()
        );
        // A second resolve of the same key serves another token for the same file.
        let again = resolve_with(
            &Endpoints::default(),
            &e,
            &json!({"source":"whatever","id":"2","name":"有何不可","artist":"许嵩"}),
        )
        .await
        .expect("cached");
        assert!(again["url"].as_str().is_some_and(|u| u != url));
    });
}

#[test]
fn bracket_groups_split_title_annotations() {
    assert_eq!(
        bracket_groups("迟来的情话 (抖音完整版) (张家旺)"),
        vec!["抖音完整版".to_string(), "张家旺".to_string()]
    );
    assert_eq!(bracket_groups("有何不可（伴奏）"), vec!["伴奏".to_string()]);
    assert!(bracket_groups("有何不可").is_empty());
    assert_eq!(
        title_without_groups("迟来的情话 (抖音完整版) (张家旺)"),
        "迟来的情话"
    );
    assert_eq!(title_without_groups("有何不可"), "有何不可");
    // An unclosed bracket is literal text, not a group.
    assert_eq!(title_without_groups("有何不可 (Live"), "有何不可 (Live");
}

fn fallback_probe(_path: &str) -> Option<ProbeOutcome> {
    Some(ProbeOutcome {
        duration: 202.318367,
        codec: "mp3".to_string(),
        has_audio: true,
        full_decoded: true,
        tail_decoded: true,
    })
}

/// The screenshot case: NetEase upload `迟来的情话 (抖音完整版) (张家旺)` by the cover account
/// `奶酒` is gone (the meting url answers 200 with an empty body, the song has no play url).
/// No same-name/same-artist copy exists anywhere. The title's bracket group `张家旺` is the
/// original singer, so the Kuwo copy by 张家旺 (202 s vs the upload's 200.176 s) is used and
/// flagged `substitutedArtist`.
#[test]
fn resolve_falls_back_to_the_bracket_artist_when_the_upload_is_gone() {
    let mock = Mock::start(vec![
        (
            "/netease-detail",
            200,
            r#"{"songs":[{"name":"迟来的情话 (抖音完整版) (张家旺)","artists":[{"name":"奶酒"}],"album":{"name":"热播翻唱合集"},"duration":200176}]}"#.to_string(),
        ),
        // NetEase meting (url + search) and the QQ / Kugou searches: not a JSON array, so
        // every search path stays empty and the netease "audio" is 7 bytes.
        ("/meting/", 200, r#"{"no":"url"}"#.to_string()),
        ("/meting2/", 200, r#"{"no":"url"}"#.to_string()),
        ("/netease-search", 200, r#"{"result":{"songs":[]}}"#.to_string()),
        ("/gd", 200, r#"{"no":"url"}"#.to_string()),
        (
            "/kuwo-search",
            200,
            "{'abslist':[{'MUSICRID':'MUSIC_185768302','NAME':'迟来的情话','ARTIST':'张家旺','ALBUM':'迟来的情话','DURATION':'202'},{'MUSICRID':'MUSIC_250352799','NAME':'迟来的情话','ARTIST':'张家旺','ALBUM':'','DURATION':'252'},{'MUSICRID':'MUSIC_192482648','NAME':'迟来的情话','ARTIST':'Zkaaai','ALBUM':'','DURATION':'202'}]}"
                .to_string(),
        ),
        ("/kuwo-mobi", 200, "url={base}/audio.mp3\r\n".to_string()),
        ("/audio.mp3", 200, "a".repeat(8192)),
    ]);
    let ep = mock.endpoints();
    let e = temp_engine();
    set_probe_hook(fallback_probe);
    let t = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    t.block_on(async {
        let out = resolve_with(
            &ep,
            &e,
            &json!({
                "source": "netease",
                "id": "1890268443",
                "name": "迟来的情话 (抖音完整版) (张家旺)",
                "artist": "奶酒"
            }),
        )
        .await
        .expect("fallback result");
        assert_eq!(out["source"], json!("kuwo"));
        assert_eq!(out["id"], json!("185768302"));
        assert_eq!(out["name"], json!("迟来的情话"));
        assert_eq!(out["artist"], json!("张家旺"));
        assert_eq!(out["duration"], json!(202.318367));
        assert_eq!(out["substituted"], json!(true));
        assert_eq!(out["substitutedArtist"], json!(true));
        // The 252 s copy is further from 200.176 s than the 202 s one, and the Zkaaai copy by
        // another artist never enters the candidate list.
        let seen = mock.seen.lock().expect("lock").clone();
        let zhang = "%E5%BC%A0%E5%AE%B6%E6%97%BA"; // 张家旺
        assert!(
            seen.iter()
                .any(|s| s.starts_with("/kuwo-search?") && s.contains(zhang)),
            "{seen:?}"
        );
    });
}

/// Regression: a longer same-artist upload on Kuwo (352 s Bon Entertainment version of
/// `时光背面的我`) must not override the plausible official duration (181 s). With the old
/// `expectedDuration < hint * 0.75` rule the official 181 s audio was rejected by the duration
/// check and the resolution fell through to the 352 s version.
#[test]
fn official_duration_is_not_overridden_by_a_longer_kuwo_upload() {
    let mock = Mock::start(vec![
        (
            "/netease-detail",
            200,
            r#"{"songs":[{"name":"时光背面的我","artists":[{"name":"刘至佳"},{"name":"韩瞳"}],"album":{"name":"x"},"duration":200000}]}"#.to_string(),
        ),
        ("/meting/", 200, "a".repeat(8192)),
        (
            "/kuwo-search",
            200,
            "{'abslist':[{'MUSICRID':'MUSIC_184274130','NAME':'时光背面的我','ARTIST':'刘至佳&韩瞳','DURATION':'181'},{'MUSICRID':'MUSIC_255307673','NAME':'时光背面的我','ARTIST':'Bon Entertainment&刘至佳&韩瞳','DURATION':'380'}]}"
                .to_string(),
        ),
    ]);
    let ep = mock.endpoints();
    let e = temp_engine();
    set_probe_hook(fallback_probe); // reports 202.318367 s for every downloaded file
    let t = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("rt");
    t.block_on(async {
        let out = resolve_with(
            &ep,
            &e,
            &json!({
                "source": "netease",
                "id": "1858139145",
                "name": "时光背面的我",
                "artist": "刘至佳/韩瞳"
            }),
        )
        .await
        .expect("official result");
        // The official NetEase audio (probed at 202.318 s vs 200 s expected) is used, not a
        // substitute from Kuwo.
        assert_eq!(out["source"], json!("netease"));
        assert_eq!(out["id"], json!("1858139145"));
        assert_eq!(out["expectedDuration"], json!(200));
        assert_eq!(out["duration"], json!(202.318367));
        assert_ne!(out["substituted"], json!(true));
    });
}
