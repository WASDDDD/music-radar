import Foundation

/// Local HTTP backend of the app. The routes (`/`, `/.netlify/functions/{playback,search,lyric,playlist}`,
/// `/media/{token}`, `/img`) are served by the Rust static library `libmusicradar_ios.a`
/// (`rust/musicradar-ios`), the same code as the desktop server. AVFoundation remains the audio
/// verifier on iOS (ffprobe/ffmpeg are not available there): the closure below is installed as
/// the Rust backend's probe hook.
final class Backend {
    static let shared = Backend()
    private(set) var port: UInt16 = 0
    private var started = false

    private init() {}

    /// AVFoundation sniffs the container by file extension; the Rust cache files are
    /// `<token>.audio`, so the probe runs on a symlink that carries the extension the header implies.
    private static func probePath(_ url: URL) -> URL {
        guard let head = try? Data(contentsOf: url, options: .mappedIfSafe).prefix(12) else {
            return url
        }
        let ext = AudioProbe.fileExtension(for: Data(head))
        if url.pathExtension.lowercased() == ext { return url }
        let alt = url.appendingPathExtension(ext)
        try? FileManager.default.removeItem(at: alt)
        if (try? FileManager.default.createSymbolicLink(at: alt, withDestinationURL: url)) != nil {
            return alt
        }
        return url
    }

    private func installProbe() {
        mradar_set_probe { path, duration, hasAudio, fullDecoded, tailDecoded, codec, codecLen in
            guard let path, let duration, let hasAudio, let fullDecoded, let tailDecoded, let codec else {
                return
            }
            let url = URL(fileURLWithPath: String(cString: path))
            let r = AudioProbe.probe(Backend.probePath(url))
            duration.pointee = r.duration
            hasAudio.pointee = r.hasAudio ? 1 : 0
            fullDecoded.pointee = r.fullDecoded ? 1 : 0
            tailDecoded.pointee = r.tailDecoded ? 1 : 0
            if codecLen > 0 {
                let bytes = Array(r.codec.utf8.prefix(Int(codecLen) - 1))
                for (i, b) in bytes.enumerated() { codec[i] = CChar(truncatingIfNeeded: b) }
                codec[bytes.count] = 0
            }
        }
    }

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
        installProbe()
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
