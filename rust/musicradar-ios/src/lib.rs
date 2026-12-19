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
    // SAFETY: called from the app's main thread before the server thread exists; the engine
    // reads MUSIC_CACHE once, when its state is first created, on the server thread.
    unsafe { std::env::set_var("MUSIC_CACHE", cache) };
    if PROBE.lock().map(|g| g.is_some()).unwrap_or(false) {
        playback_rs::port::set_probe_hook(probe_adapter);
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
