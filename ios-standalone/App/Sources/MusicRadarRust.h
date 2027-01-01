//
//  MusicRadarRust.h
//  Bridging header for the Rust backend static library (rust/musicradar-ios, `libmusicradar_ios.a`).
//  Built by .github/workflows/ios-standalone.yml before the app; the symbols are exported with
//  these exact C signatures from rust/musicradar-ios/src/lib.rs.
//

#ifndef MusicRadarRust_h
#define MusicRadarRust_h

#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

/// The audio probe the Rust backend calls for every downloaded file (ffprobe/ffmpeg do not
/// exist on iOS): AVFoundation fills duration, whether an audio stream was found, the whole-file
/// and tail decode results, and the codec name ("mp3", "aac", "flac") into `codec`.
typedef void (*MRadarProbeFn)(const char *path,
                              double *duration,
                              int32_t *has_audio,
                              int32_t *full_decoded,
                              int32_t *tail_decoded,
                              char *codec,
                              int32_t codec_len);

/// Installs the AVFoundation probe (first call wins).
void mradar_set_probe(MRadarProbeFn probe);

/// Sets the cache directory (MUSIC_CACHE) and builds the runtime: call before any other call.
/// Returns 0 on success.
int32_t mradar_init(const char *cache_dir);

/// Starts the HTTP backend on 127.0.0.1:port. Returns 0 when running, a negative error code
/// otherwise.
int32_t mradar_start(uint16_t port, const char *cache_dir);

/// Stops the HTTP backend.
void mradar_stop(void);

/// The backend version, e.g. "rust-musicradar-ios 0.1.0".
const char *mradar_version(void);

/// `resolve({source, id, name, artist})`. `input` is a JSON object; the returned string (free
/// with mradar_free_string) is the result object or `{"error": message, "code": code}`.
char *mradar_resolve_json(const char *input);

/// The media entry of a token: `{"file", "size", "mime"}` or `null`.
char *mradar_get_media_json(const char *token);

/// Probes an audio file through the AVFoundation hook: `{"duration", "codec", "mime",
/// "hasAudio", "fullDecoded", "tailDecoded"}` or `{"error": ...}`.
char *mradar_probe_json(const char *path);

/// Frees a string returned by the JSON functions above.
void mradar_free_string(char *s);

/// No-op kept for the app's pinMedia calls; returns 0.
int32_t mradar_pin_media(const char *token);

/// Container extension implied by an audio header ("mp3", "aac", "flac", "m4a", "ogg", "wav").
const char *mradar_file_extension(const uint8_t *header, int32_t len);

/// 1 when the header bytes look like an audio container, else 0.
int32_t mradar_looks_like_audio(const uint8_t *header, int32_t len);

/// Creates an export staging store (a fresh temp directory). Returns `{"handle", "dir"}` JSON.
char *mradar_export_new(void);

/// Stages one audio file into the store under a sanitised, deduplicated name. Returns
/// `{"url", "size", "format"}` or `{"error", "code"}` JSON.
char *mradar_export_stage(int64_t handle, const char *source, const char *name, const char *artist);

/// Removes the store's directory and forgets it.
void mradar_export_cleanup(int64_t handle);

/// 1 when the URL is an http(s) public-host URL the downloader accepts (RemoteAudioFetch rules).
int32_t mradar_is_remote_url(const char *url);

/// Starts a cancellable download of a direct audio URL. Returns `{"handle": n}` JSON.
char *mradar_download_start(const char *url);

/// Progress of a download: `{"status":"running"}` / `{"status":"done","file","size"}` /
/// `{"status":"error","error","code"}`.
char *mradar_download_poll(int64_t handle);

/// Asks a running download to stop.
void mradar_download_cancel(int64_t handle);

/// Forgets a finished download (the caller removes the file).
void mradar_download_free(int64_t handle);

#ifdef __cplusplus
}
#endif

#endif /* MusicRadarRust_h */
