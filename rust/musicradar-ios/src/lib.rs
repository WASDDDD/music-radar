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

/// The adapter `playback-rs` calls for every downloaded file while the app's probe is installed.
fn probe_adapter(path: &str) -> Option<ProbeOutcome> {
    let probe = (*PROBE.lock().ok()?).as_ref().copied()?;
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
    if PROBE.lock().map(|g| g.is_some()).unwrap_or(false) {
        playback_rs::port::set_probe_hook(probe_adapter);
    }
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
