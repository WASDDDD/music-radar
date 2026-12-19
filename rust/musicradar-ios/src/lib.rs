//! `musicradar_ios`: the music-radar HTTP backend as an iOS static library.
//!
//! The iOS app links this archive and calls two functions from Swift (see
//! `ios-standalone/App/Sources/Backend.swift`):
//! - `mradar_set_probe(fn)` installs the app's AVFoundation audio probe. `download()` uses it
//!   instead of `ffprobe`/`ffmpeg`, which do not exist on iOS, to get duration, codec and the
//!   whole-file/tail decode results.
//! - `mradar_start(port, cache_dir)` binds `127.0.0.1:<port>` and serves the same routes as the
//!   desktop binary (with the iOS page embedded and the `/img` cover proxy enabled) on a
//!   background thread; `mradar_stop()` ends it.
//!
//! The routes, the playback engine and the env contract (`MUSIC_CACHE`) are shared with the
//! desktop server through `server-core` and `playback-rs`.

use std::ffi::{CStr, CString, c_char, c_int};
use std::sync::OnceLock;

use serde_json::{Value, json};
use std::sync::Mutex;

use playback_rs::port::ProbeOutcome;

#[cfg(any(target_os = "ios", target_os = "macos"))]
mod avprobe;

/// The page bundled into the iOS app (with the native bridge, `MRHost` / `mrDownload`).
const INDEX_HTML: &str = include_str!("../../../ios-standalone/App/Resources/index.html");

/// The audio probe the iOS app installs (AVFoundation). Out parameters:
/// `duration`, `has_audio`, `full_decoded`, `tail_decoded`, then the codec name into `codec`
/// (`codec_len` bytes, NUL-terminated by the caller).
type ProbeFn = extern "C" fn(
    path: *const c_char,
    duration: *mut f64,
    has_audio: *mut c_int,
    full_decoded: *mut c_int,
    tail_decoded: *mut c_int,
    codec: *mut c_char,
    codec_len: c_int,
);

static PROBE: Mutex<Option<ProbeFn>> = Mutex::new(None);

struct ServerHandle {
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<std::thread::JoinHandle<()>>,
}

static SERVER: Mutex<Option<ServerHandle>> = Mutex::new(None);

/// The adapter `playback-rs` calls for every downloaded file: the app's C probe when one is
/// installed, otherwise the in-process AVFoundation probe (Apple targets).
fn probe_adapter(path: &str) -> Option<ProbeOutcome> {
    if let Ok(g) = PROBE.lock()
        && let Some(probe) = *g
    {
        return call_probe_fn(probe, path);
    }
    #[cfg(any(target_os = "ios", target_os = "macos"))]
    {
        return avprobe::probe(path);
    }
    #[cfg(not(any(target_os = "ios", target_os = "macos")))]
    {
        None
    }
}

/// Calls the C probe the app installed (`mradar_set_probe`).
fn call_probe_fn(probe: ProbeFn, path: &str) -> Option<ProbeOutcome> {
    let cpath = CString::new(path).ok()?;
    let mut duration: f64 = 0.0;
    let mut has_audio: c_int = 0;
    let mut full_decoded: c_int = 0;
    let mut tail_decoded: c_int = 0;
    let mut codec = [0 as c_char; 16];
    probe(
        cpath.as_ptr(),
        &mut duration,
        &mut has_audio,
        &mut full_decoded,
        &mut tail_decoded,
        codec.as_mut_ptr(),
        codec.len() as c_int,
    );
    // SAFETY: the probe writes a NUL-terminated string into `codec` (zero-initialised, so a
    // shorter write still ends with a NUL).
    let codec = unsafe { CStr::from_ptr(codec.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    Some(ProbeOutcome {
        duration,
        codec,
        has_audio: has_audio != 0,
        full_decoded: full_decoded != 0,
        tail_decoded: tail_decoded != 0,
    })
}

/// Installs the app's audio probe (AVFoundation). The first probe set stays active.
///
/// # Safety
/// `probe` must be a valid C function pointer that stays callable for the life of the process
/// (a Swift closure without captures is such a pointer).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_set_probe(probe: Option<ProbeFn>) {
    if let Ok(mut slot) = PROBE.lock() {
        *slot = probe;
    }
    if probe.is_some() {
        playback_rs::port::set_probe_hook(probe_adapter);
    }
}

/// Starts the HTTP server on `127.0.0.1:port` with `cache_dir` as `MUSIC_CACHE`.
///
/// Returns `0` when the server is running (or already was), a negative error code otherwise:
/// -1 bad arguments, -2 bad cache path, -3 lock poisoned, -4 bind failed, -5 non-blocking failed,
/// -6 thread spawn failed.
///
/// # Safety
/// `cache_dir` must be a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_start(port: u16, cache_dir: *const c_char) -> c_int {
    if port == 0 || cache_dir.is_null() {
        return -1;
    }
    // SAFETY: the caller passes a valid C string for this call.
    let Ok(cache) = (unsafe { CStr::from_ptr(cache_dir) }).to_str() else {
        return -2;
    };
    if !init_common(cache) {
        return -3;
    }

    let mut server = match SERVER.lock() {
        Ok(g) => g,
        Err(_) => return -3,
    };
    if server.is_some() {
        return 0;
    }
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let listener = match std::net::TcpListener::bind(addr) {
        Ok(l) => l,
        Err(_) => return -4,
    };
    if listener.set_nonblocking(true).is_err() {
        return -5;
    }
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    let assets = server_core::Assets {
        index_html: INDEX_HTML,
        image_proxy: true,
    };
    let joined = std::thread::Builder::new()
        .name("musicradar-http".into())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            else {
                return;
            };
            rt.block_on(async move {
                let Ok(listener) = tokio::net::TcpListener::from_std(listener) else {
                    return;
                };
                let app = server_core::router(assets);
                let _ = axum::serve(listener, app)
                    .with_graceful_shutdown(async move {
                        let _ = rx.await;
                    })
                    .await;
            });
        });
    match joined {
        Ok(join) => {
            *server = Some(ServerHandle {
                shutdown: Some(tx),
                join: Some(join),
            });
            0
        }
        Err(_) => -6,
    }
}

/// Stops the HTTP server and waits for its thread (the listen socket is released).
#[unsafe(no_mangle)]
pub extern "C" fn mradar_stop() {
    let handle = SERVER.lock().ok().and_then(|mut g| g.take());
    if let Some(mut h) = handle {
        if let Some(tx) = h.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(join) = h.join.take() {
            let _ = join.join();
        }
    }
}

/// The version of the embedded backend, as a static C string.
#[unsafe(no_mangle)]
pub extern "C" fn mradar_version() -> *const c_char {
    c"rust-musicradar-ios 0.1.0".as_ptr()
}

// ---------------------------------------------------------------------------------------------
// The app's native flow: resolve, media lookup, probe and header sniffing, all from Rust
// ---------------------------------------------------------------------------------------------

static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();

/// Shared by `mradar_init` and `mradar_start`: sets `MUSIC_CACHE`, installs the probe hook if the
/// app set one, and builds the tokio runtime the blocking FFI calls run on.
fn init_common(cache: &str) -> bool {
    // SAFETY: called before the engine state is first created (main thread at launch); the
    // engine reads MUSIC_CACHE once, in `engine()`, on the first call that needs it.
    unsafe { std::env::set_var("MUSIC_CACHE", cache) };
    playback_rs::port::set_probe_hook(probe_adapter);
    if RT.get().is_none() {
        match tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
        {
            Ok(rt) => {
                let _ = RT.set(rt);
            }
            Err(_) => return false,
        }
    }
    true
}

/// Initialises the Rust backend before any FFI call: `cache_dir` becomes `MUSIC_CACHE` and the
/// blocking runtime is built. Returns 0 on success, negative on error.
///
/// # Safety
/// `cache_dir` must be a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_init(cache_dir: *const c_char) -> c_int {
    if cache_dir.is_null() {
        return -1;
    }
    // SAFETY: the caller passes a valid C string for this call.
    let Ok(cache) = (unsafe { CStr::from_ptr(cache_dir) }).to_str() else {
        return -2;
    };
    if init_common(cache) { 0 } else { -3 }
}

fn json_c_string(value: &Value) -> *mut c_char {
    let text = serde_json::to_string(value)
        .unwrap_or_else(|_| "{\"error\":\"encode failed\",\"code\":\"INTERNAL\"}".to_string());
    CString::new(text).map_or(std::ptr::null_mut(), CString::into_raw)
}

/// A `PlaybackError:CODE:message` (or any error string) as the `{error, code}` JSON the HTTP
/// routes answer with.
fn error_value(err: &str) -> Value {
    if let Some(rest) = err.strip_prefix("PlaybackError:") {
        let (code, message) = rest.split_once(':').unwrap_or((rest, ""));
        return json!({"error": message, "code": code});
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
            && let Some(message) = rest.strip_prefix(": ")
        {
            return json!({"error": message, "code": "UPSTREAM"});
        }
    }
    json!({"error": err, "code": "UPSTREAM"})
}

/// `resolve({source, id, name, artist})` (the `/playback` route's engine). `input` is a JSON
/// object; the returned C string (free with `mradar_free_string`) is the result object, or
/// `{"error": message, "code": code}` when it failed.
///
/// # Safety
/// `input` must be a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_resolve_json(input: *const c_char) -> *mut c_char {
    if input.is_null() {
        return json_c_string(&json!({"error": "缺少输入", "code": "PARAM"}));
    }
    // SAFETY: the caller passes a valid C string for this call.
    let Ok(text) = (unsafe { CStr::from_ptr(input) }).to_str() else {
        return json_c_string(&json!({"error": "输入无效", "code": "PARAM"}));
    };
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return json_c_string(&json!({"error": "输入不是 JSON", "code": "PARAM"}));
    };
    let Some(rt) = RT.get() else {
        return json_c_string(&json!({"error": "后端未初始化", "code": "UPSTREAM"}));
    };
    match rt.block_on(playback_rs::port::resolve(value)) {
        Ok(result) => json_c_string(&result),
        Err(err) => json_c_string(&error_value(&err)),
    }
}

/// The media entry of a token: `{"file": absolute path, "size": n, "mime": "..."}` or `null`.
///
/// # Safety
/// `token` must be a valid NUL-terminated C string (or null).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_get_media_json(token: *const c_char) -> *mut c_char {
    if token.is_null() {
        return json_c_string(&Value::Null);
    }
    // SAFETY: the caller passes a valid C string for this call.
    let Ok(text) = (unsafe { CStr::from_ptr(token) }).to_str() else {
        return json_c_string(&Value::Null);
    };
    match playback_rs::port::get_media(Value::String(text.to_string())) {
        Ok(entry) if entry.get("file").is_some() => json_c_string(&entry),
        _ => json_c_string(&Value::Null),
    }
}

/// Probes an audio file through the app's AVFoundation hook: `{"duration", "codec", "mime",
/// "hasAudio", "fullDecoded", "tailDecoded"}` or `{"error": ...}`.
///
/// # Safety
/// `path` must be a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_probe_json(path: *const c_char) -> *mut c_char {
    if path.is_null() {
        return json_c_string(&json!({"error": "缺少路径"}));
    }
    // SAFETY: the caller passes a valid C string for this call.
    let Ok(text) = (unsafe { CStr::from_ptr(path) }).to_str() else {
        return json_c_string(&json!({"error": "路径无效"}));
    };
    match probe_adapter(text) {
        Some(o) => {
            let mime = match o.codec.as_str() {
                "mp3" => "audio/mpeg",
                "flac" => "audio/flac",
                _ => "audio/mp4",
            };
            json_c_string(&json!({
                "duration": o.duration,
                "codec": o.codec,
                "mime": mime,
                "hasAudio": o.has_audio,
                "fullDecoded": o.full_decoded,
                "tailDecoded": o.tail_decoded,
            }))
        }
        None => json_c_string(&json!({"error": "probe unavailable"})),
    }
}

/// Frees a string returned by `mradar_resolve_json`, `mradar_get_media_json` or
/// `mradar_probe_json`.
///
/// # Safety
/// `s` must be a pointer returned by this library (or null), freed once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_free_string(s: *mut c_char) {
    if !s.is_null() {
        // SAFETY: `s` came from `CString::into_raw` in this library.
        drop(unsafe { CString::from_raw(s) });
    }
}

/// Kept for the app's `pinMedia` calls: the Rust cache keeps every verified file it served
/// (no eviction), so there is nothing to pin. Returns 0.
///
/// # Safety
/// `token` may be null or a valid NUL-terminated C string; it is not read.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_pin_media(_token: *const c_char) -> c_int {
    0
}

/// The container extension the audio header implies: mp3, aac, flac, m4a, ogg or wav. The
/// returned pointer is static. Same rules as the app's former Swift `AudioProbe.fileExtension`.
///
/// # Safety
/// `header` must point to `len` readable bytes (or be null / `len <= 0`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_file_extension(header: *const u8, len: c_int) -> *const c_char {
    // SAFETY: the caller passes `len` readable bytes (empty when null or non-positive).
    let bytes: &[u8] = if header.is_null() || len <= 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(header, len as usize) }
    };
    match file_extension(bytes) {
        "aac" => c"aac".as_ptr(),
        "flac" => c"flac".as_ptr(),
        "m4a" => c"m4a".as_ptr(),
        "ogg" => c"ogg".as_ptr(),
        "wav" => c"wav".as_ptr(),
        _ => c"mp3".as_ptr(),
    }
}

/// Whether the first bytes look like an audio container (mp3/aac/flac/m4a/ogg/wav). Same rules
/// as the app's former Swift `AudioProbe.looksLikeAudio`. Returns 1 or 0.
///
/// # Safety
/// `header` must point to `len` readable bytes (or be null / `len <= 0`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_looks_like_audio(header: *const u8, len: c_int) -> c_int {
    // SAFETY: the caller passes `len` readable bytes (empty when null or non-positive).
    let bytes: &[u8] = if header.is_null() || len <= 0 {
        &[]
    } else {
        unsafe { std::slice::from_raw_parts(header, len as usize) }
    };
    c_int::from(looks_like_audio(bytes))
}

fn file_extension(b: &[u8]) -> &'static str {
    if b.len() < 12 {
        return "mp3";
    }
    if b[0] == 0x49 && b[1] == 0x44 && b[2] == 0x33 {
        return "mp3";
    }
    if b[0] == 0xFF && (b[1] & 0xF6) == 0xF0 {
        return "aac"; // ADTS, not MPEG audio
    }
    if b[0] == 0xFF && (b[1] & 0xE0) == 0xE0 {
        return "mp3";
    }
    if b[0] == 0x66 && b[1] == 0x4C && b[2] == 0x61 && b[3] == 0x43 {
        return "flac";
    }
    if b[4] == 0x66 && b[5] == 0x74 && b[6] == 0x79 && b[7] == 0x70 {
        return "m4a";
    }
    if b[0] == 0x4F && b[1] == 0x67 && b[2] == 0x67 && b[3] == 0x53 {
        return "ogg";
    }
    if b[0] == 0x52 && b[1] == 0x49 && b[2] == 0x46 && b[3] == 0x46 {
        return "wav";
    }
    "mp3"
}

fn looks_like_audio(b: &[u8]) -> bool {
    if b.len() < 12 {
        return false;
    }
    if b[0] == 0x49 && b[1] == 0x44 && b[2] == 0x33 {
        return true;
    }
    if b[0] == 0xFF && (b[1] & 0xE0) == 0xE0 {
        return true;
    }
    if b[0] == 0x66 && b[1] == 0x4C && b[2] == 0x61 && b[3] == 0x43 {
        return true;
    }
    if b[4] == 0x66 && b[5] == 0x74 && b[6] == 0x79 && b[7] == 0x70 {
        return true;
    }
    if b[0] == 0x4F && b[1] == 0x67 && b[2] == 0x67 && b[3] == 0x53 {
        return true;
    }
    if b[0] == 0x52 && b[1] == 0x49 && b[2] == 0x46 && b[3] == 0x46 {
        return true;
    }
    false
}

// ---------------------------------------------------------------------------------------------
// The native export flow: the staging store (formerly AudioExportStore.swift) and the
// direct-URL audio download (formerly RemoteAudioFetch in SongDownloadCoordinator.swift)
// ---------------------------------------------------------------------------------------------

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

const EXPORT_MAX_FILE: i64 = 100 * 1024 * 1024;
const EXPORT_MAX_TOTAL: i64 = 1024 * 1024 * 1024;
const DOWNLOAD_LIMIT: u64 = 100 * 1024 * 1024;
const DOWNLOAD_UA: &str = "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120 Mobile Safari/537.36";

fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    let ok = std::fs::File::open("/dev/urandom").and_then(|mut f| {
        use std::io::Read;
        f.read_exact(&mut buf)
    });
    if ok.is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for (i, b) in buf.iter_mut().enumerate() {
            *b = (nanos.wrapping_shr((i % 16) as u32 * 8) & 0xff) as u8;
        }
    }
    buf
}

/// A UUID-shaped directory suffix (8-4-4-4-12, upper-case hex), like `UUID().uuidString`.
fn uuid_upper() -> String {
    let b = random_bytes(16);
    let h =
        |i: usize, n: usize| -> String { b[i..i + n].iter().map(|x| format!("{x:02X}")).collect() };
    format!(
        "{}-{}-{}-{}-{}",
        h(0, 4),
        h(4, 2),
        h(6, 2),
        h(8, 2),
        h(10, 6)
    )
}

struct ExportStore {
    dir: PathBuf,
    files: Vec<Value>,
    total: i64,
    used: HashSet<String>,
}

static EXPORTS: Mutex<Option<HashMap<i64, ExportStore>>> = Mutex::new(None);
static NEXT_EXPORT: AtomicI64 = AtomicI64::new(1);

fn exports_with<R>(f: impl FnOnce(&mut HashMap<i64, ExportStore>) -> R) -> R {
    let mut g = EXPORTS.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HashMap::new))
}

/// `AudioExportStore.component`: forbidden file-name characters become `_`, then leading/trailing
/// whitespace and dots are trimmed, at most 80 UTF-8 bytes, falling back when empty.
fn export_component(value: &str, fallback: &str) -> String {
    let mut clean = String::new();
    for c in value.chars() {
        let forbidden =
            matches!(c, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || c.is_control();
        clean.push(if forbidden { '_' } else { c });
    }
    let trimmed = clean.trim_matches(|c: char| c.is_whitespace() || c == '.');
    let mut result = String::new();
    for c in trimmed.chars() {
        if result.len() + c.len_utf8() > 80 {
            break;
        }
        result.push(c);
    }
    if result.is_empty() {
        fallback.to_string()
    } else {
        result
    }
}

fn cstr_string(p: *const c_char) -> String {
    if p.is_null() {
        return String::new();
    }
    // SAFETY: the caller passes NUL-terminated C strings.
    unsafe { CStr::from_ptr(p) }.to_string_lossy().into_owned()
}

/// Creates an export staging store (a fresh `MusicRadarExport-<UUID>` directory under the temp
/// directory). Returns `{"handle": n, "dir": "..."}` or `{"error", "code"}`.
#[unsafe(no_mangle)]
pub extern "C" fn mradar_export_new() -> *mut c_char {
    let dir = std::env::temp_dir().join(format!("MusicRadarExport-{}", uuid_upper()));
    if std::fs::create_dir_all(&dir).is_err() {
        return json_c_string(
            &json!({"error": "音频文件为空或已失效，请重试", "code": "EXPORT_FILE"}),
        );
    }
    let handle = NEXT_EXPORT.fetch_add(1, Ordering::SeqCst);
    exports_with(|m| {
        m.insert(
            handle,
            ExportStore {
                dir: dir.clone(),
                files: Vec::new(),
                total: 0,
                used: HashSet::new(),
            },
        )
    });
    json_c_string(&json!({"handle": handle, "dir": dir.to_string_lossy()}))
}

/// `AudioExportStore.stage`: validates, names (sanitised, deduplicated) and copies one audio file
/// into the store. Returns `{"url", "size", "format"}` or `{"error", "code"}`.
///
/// # Safety
/// `source`, `name` and `artist` must be valid NUL-terminated C strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_export_stage(
    handle: i64,
    source: *const c_char,
    name: *const c_char,
    artist: *const c_char,
) -> *mut c_char {
    let src = cstr_string(source);
    let name = cstr_string(name);
    let artist = cstr_string(artist);
    let outcome: Result<Value, (String, String)> = exports_with(|m| {
        let Some(store) = m.get_mut(&handle) else {
            return Err((
                "本次保存超过容量上限，请减少选择的曲目".to_string(),
                "EXPORT_LIMIT".to_string(),
            ));
        };
        let meta = std::fs::metadata(&src).map_err(|_| {
            (
                "音频文件为空或已失效，请重试".to_string(),
                "EXPORT_FILE".to_string(),
            )
        })?;
        if !meta.is_file() || meta.len() < 12 {
            return Err((
                "音频文件为空或已失效，请重试".to_string(),
                "EXPORT_FILE".to_string(),
            ));
        }
        let size = meta.len() as i64;
        if size > EXPORT_MAX_FILE || store.total > EXPORT_MAX_TOTAL - size {
            return Err((
                "本次保存超过容量上限，请减少选择的曲目".to_string(),
                "EXPORT_LIMIT".to_string(),
            ));
        }
        let mut header = [0u8; 12];
        {
            use std::io::Read;
            let mut f = std::fs::File::open(&src).map_err(|_| {
                (
                    "音频文件为空或已失效，请重试".to_string(),
                    "EXPORT_FILE".to_string(),
                )
            })?;
            let mut got = 0;
            while got < header.len() {
                match f.read(&mut header[got..]) {
                    Ok(0) => break,
                    Ok(n) => got += n,
                    Err(_) => break,
                }
            }
        }
        if !looks_like_audio(&header) {
            return Err((
                "返回内容不是可识别的音频文件".to_string(),
                "INVALID_AUDIO".to_string(),
            ));
        }
        let ext = file_extension(&header);
        let base = format!(
            "{} - {}",
            export_component(&name, "未知曲目"),
            export_component(&artist, "未知歌手")
        );
        let mut filename = format!("{base}.{ext}");
        let mut n = 2;
        loop {
            let lower = filename.to_lowercase();
            if !store.used.contains(&lower) && !store.dir.join(&filename).exists() {
                break;
            }
            filename = format!("{base} ({n}).{ext}");
            n += 1;
        }
        let dest = store.dir.join(&filename);
        std::fs::copy(&src, &dest).map_err(|_| {
            (
                "音频文件为空或已失效，请重试".to_string(),
                "EXPORT_FILE".to_string(),
            )
        })?;
        store.used.insert(filename.to_lowercase());
        store.total += size;
        let file = json!({"url": dest.to_string_lossy(), "size": size, "format": ext});
        store.files.push(file.clone());
        Ok(file)
    });
    match outcome {
        Ok(v) => json_c_string(&v),
        Err((message, code)) => json_c_string(&json!({"error": message, "code": code})),
    }
}

/// `AudioExportStore.cleanup`: removes the store's own directory and forgets it.
#[unsafe(no_mangle)]
pub extern "C" fn mradar_export_cleanup(handle: i64) {
    let store = exports_with(|m| m.remove(&handle));
    if let Some(store) = store {
        let _ = std::fs::remove_dir_all(&store.dir);
    }
}

// ---------------------------------------------------------------------------------------------
// Direct-URL audio download (`RemoteAudioFetch`)
// ---------------------------------------------------------------------------------------------

/// `RemoteAudioFetch.isRemoteURL`: http(s) URLs with a public host — localhost, `.local`, IPv6
/// and private / loopback / link-local IPv4 literals are refused.
pub fn is_remote_url(url: &str) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    let scheme = u.scheme().to_ascii_lowercase();
    if scheme != "https" && scheme != "http" {
        return false;
    }
    if !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    let Some(host) = u.host_str().map(|h| h.to_ascii_lowercase()) else {
        return false;
    };
    if host.is_empty() {
        return false;
    }
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host == "::1"
        || host.contains(':')
    {
        return false;
    }
    let parts: Vec<u16> = host
        .split('.')
        .filter_map(|p| p.parse::<u16>().ok())
        .collect();
    if parts.len() == 4 {
        let (a, b) = (parts[0], parts[1]);
        if [0, 10, 127].contains(&a)
            || a >= 224
            || (a == 169 && b == 254)
            || (a == 192 && b == 168)
            || (a == 172 && (16..=31).contains(&b))
        {
            return false;
        }
    }
    true
}

/// `RemoteAudioFetch.isRemoteURL` as a C call. Returns 1 or 0.
///
/// # Safety
/// `url` must be a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_is_remote_url(url: *const c_char) -> c_int {
    c_int::from(is_remote_url(&cstr_string(url)))
}

struct DownloadState {
    status: Mutex<DownStatus>,
    cancel: AtomicBool,
}

#[derive(Clone)]
enum DownStatus {
    Running,
    Done { file: String, size: u64 },
    Error { message: String, code: String },
}

static DOWNLOADS: Mutex<Option<HashMap<i64, Arc<DownloadState>>>> = Mutex::new(None);
static NEXT_DOWNLOAD: AtomicI64 = AtomicI64::new(1);

fn downloads_with<R>(f: impl FnOnce(&mut HashMap<i64, Arc<DownloadState>>) -> R) -> R {
    let mut g = DOWNLOADS.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(HashMap::new))
}

fn set_status(state: &DownloadState, status: DownStatus) {
    if let Ok(mut st) = state.status.lock() {
        *st = status;
    }
}

async fn run_download(handle: i64, url: String, state: Arc<DownloadState>) {
    let work = async {
        use futures_util::StreamExt;
        use tokio::io::AsyncWriteExt;
        let client = httpc::Client::builder()
            .redirect(httpc::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() > 10 {
                    attempt.error("too many redirects")
                } else if is_remote_url(attempt.url().as_str()) {
                    attempt.follow()
                } else {
                    attempt.error("redirect blocked")
                }
            }))
            .build()
            .map_err(|_| ("音频下载失败，请重试".to_string(), "UPSTREAM".to_string()))?;
        let resp = client
            .get(&url)
            .header("User-Agent", DOWNLOAD_UA)
            .timeout(Duration::from_secs(45))
            .send()
            .await
            .map_err(|_| ("音频下载失败，请重试".to_string(), "UPSTREAM".to_string()))?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err((
                "音频服务器返回错误，请尝试其他音源".to_string(),
                "UPSTREAM".to_string(),
            ));
        }
        let path = std::env::temp_dir().join(format!("MusicRadarDownload-{handle}.part"));
        let mut file = tokio::fs::File::create(&path)
            .await
            .map_err(|_| ("音频下载失败，请重试".to_string(), "UPSTREAM".to_string()))?;
        let mut size: u64 = 0;
        let mut stream = resp.bytes_stream();
        loop {
            if state.cancel.load(Ordering::SeqCst) {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err(("下载已取消".to_string(), "CANCELLED".to_string()));
            }
            let next = tokio::time::timeout(Duration::from_millis(200), stream.next()).await;
            let chunk = match next {
                Err(_) => continue,
                Ok(None) => break,
                Ok(Some(chunk)) => chunk
                    .map_err(|_| ("音频下载失败，请重试".to_string(), "UPSTREAM".to_string()))?,
            };
            size += chunk.len() as u64;
            if size > DOWNLOAD_LIMIT {
                drop(file);
                let _ = std::fs::remove_file(&path);
                return Err((
                    "音频超过 100 MB 上限".to_string(),
                    "EXPORT_LIMIT".to_string(),
                ));
            }
            file.write_all(&chunk)
                .await
                .map_err(|_| ("音频下载失败，请重试".to_string(), "UPSTREAM".to_string()))?;
        }
        let _ = file.flush().await;
        drop(file);
        if size == 0 {
            let _ = std::fs::remove_file(&path);
            return Err((
                "音频为空或超过 100 MB 上限".to_string(),
                "EXPORT_LIMIT".to_string(),
            ));
        }
        Ok::<(String, u64), (String, String)>((path.to_string_lossy().into_owned(), size))
    };
    let result = match tokio::time::timeout(Duration::from_millis(95_000), work).await {
        Ok(r) => r,
        Err(_) => Err(("音频下载超时，请重试".to_string(), "UPSTREAM".to_string())),
    };
    let final_result = if state.cancel.load(Ordering::SeqCst) {
        if let Ok((file, _)) = &result {
            let _ = std::fs::remove_file(file);
        }
        Err(("下载已取消".to_string(), "CANCELLED".to_string()))
    } else {
        result
    };
    match final_result {
        Ok((file, size)) => set_status(&state, DownStatus::Done { file, size }),
        Err((message, code)) => set_status(&state, DownStatus::Error { message, code }),
    }
}

/// Starts a cancellable download of a direct audio URL (public http/https hosts only). Returns
/// `{"handle": n}`; poll with `mradar_download_poll`, cancel with `mradar_download_cancel`, then
/// release with `mradar_download_free`.
///
/// # Safety
/// `url` must be a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn mradar_download_start(url: *const c_char) -> *mut c_char {
    let text = cstr_string(url);
    if !is_remote_url(&text) {
        return json_c_string(&json!({"error": "音频下载失败，请重试", "code": "UPSTREAM"}));
    }
    let Some(rt) = RT.get() else {
        return json_c_string(&json!({"error": "音频下载失败，请重试", "code": "UPSTREAM"}));
    };
    let handle = NEXT_DOWNLOAD.fetch_add(1, Ordering::SeqCst);
    let state = Arc::new(DownloadState {
        status: Mutex::new(DownStatus::Running),
        cancel: AtomicBool::new(false),
    });
    downloads_with(|m| m.insert(handle, state.clone()));
    let state2 = state;
    rt.spawn(async move {
        run_download(handle, text, state2).await;
    });
    json_c_string(&json!({"handle": handle}))
}

/// The state of a download: `{"status":"running"}`, `{"status":"done","file":…,"size":n}` or
/// `{"status":"error","error":…,"code":…}`.
#[unsafe(no_mangle)]
pub extern "C" fn mradar_download_poll(handle: i64) -> *mut c_char {
    let state = downloads_with(|m| m.get(&handle).cloned());
    let Some(state) = state else {
        return json_c_string(
            &json!({"status": "error", "error": "音频下载失败，请重试", "code": "UPSTREAM"}),
        );
    };
    let status = state
        .status
        .lock()
        .map(|s| s.clone())
        .unwrap_or(DownStatus::Running);
    match status {
        DownStatus::Running => json_c_string(&json!({"status": "running"})),
        DownStatus::Done { file, size } => {
            json_c_string(&json!({"status": "done", "file": file, "size": size}))
        }
        DownStatus::Error { message, code } => {
            json_c_string(&json!({"status": "error", "error": message, "code": code}))
        }
    }
}

/// Asks the running download to stop (the partial file is removed by the download task).
#[unsafe(no_mangle)]
pub extern "C" fn mradar_download_cancel(handle: i64) {
    if let Some(state) = downloads_with(|m| m.get(&handle).cloned()) {
        state.cancel.store(true, Ordering::SeqCst);
    }
}

/// Forgets a finished download (the caller removes the returned file, as before).
#[unsafe(no_mangle)]
pub extern "C" fn mradar_download_free(handle: i64) {
    downloads_with(|m| m.remove(&handle));
}
