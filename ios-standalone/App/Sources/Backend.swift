import Foundation

/// Local HTTP backend of the app. Every route (`/`, `/.netlify/functions/{playback,search,lyric,playlist}`,
/// `/media/{token}`, `/img`) and the audio verification (AVFoundation, through the Rust probe)
/// are served by the Rust static library `libmusicradar_ios.a` (`rust/musicradar-ios`).
final class Backend {
    static let shared = Backend()
    private(set) var port: UInt16 = 0
    private var started = false

    private init() {}

    /// The Rust backend's cache directory (the app's Caches/MusicRadarRust).
    private static var cacheDir: URL {
        let base = FileManager.default.urls(for: .cachesDirectory, in: .userDomainMask).first
            ?? URL(fileURLWithPath: NSTemporaryDirectory())
        let dir = base.appendingPathComponent("MusicRadarRust", isDirectory: true)
        try? FileManager.default.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir
    }

    func start() throws -> UInt16 {
        if started { return port }
        let cache = Backend.cacheDir.path
        _ = cache.withCString { mradar_init($0) }
        let rc = cache.withCString { mradar_start(18772, $0) }
        guard rc == 0 else {
            throw NSError(domain: "MusicRadarRust", code: Int(rc),
                          userInfo: [NSLocalizedDescriptionKey: "Rust 后端启动失败（mradar_start = \(rc)）"])
        }
        port = 18772
        started = true
        return port
    }

    func stop() {
        mradar_stop()
        started = false
    }
}
