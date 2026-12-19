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

/// Starts the HTTP backend on 127.0.0.1:port with `cache_dir` as its MUSIC_CACHE.
/// Returns 0 when running, a negative error code otherwise.
int32_t mradar_start(uint16_t port, const char *cache_dir);

/// Stops the HTTP backend.
void mradar_stop(void);

/// The backend version, e.g. "rust-musicradar-ios 0.1.0".
const char *mradar_version(void);

#ifdef __cplusplus
}
#endif

#endif /* MusicRadarRust_h */
