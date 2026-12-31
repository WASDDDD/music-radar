import Foundation

/// The error type of the Rust backend: the same `message` / `code` shape the Swift core used.
struct MRPlaybackError: Error, LocalizedError {
    let message: String
    let code: String
    init(_ message: String, _ code: String = "UNAVAILABLE") {
        self.message = message
        self.code = code
    }
    var errorDescription: String? { message }
}

/// Swift front of the Rust backend FFI (`rust/musicradar-ios`): song resolve, the media table,
/// audio probing through the installed AVFoundation hook, and audio-header sniffing for the
/// native export flow. Every reply is JSON produced by the Rust side.
enum RustBackend {
    /// `Http.UA` of the former Swift core, used by the direct-URL download.
    static let httpUA = "Mozilla/5.0 (Linux; Android 14) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120 Mobile Safari/537.36"

    static func take(_ ptr: UnsafeMutablePointer<CChar>?) -> String? {
        guard let ptr else { return nil }
        defer { mradar_free_string(ptr) }
        return String(cString: ptr)
    }

    static func decode(_ text: String?) -> Any? {
        guard let text, let data = text.data(using: .utf8) else { return nil }
        return try? JSONSerialization.jsonObject(with: data)
    }

    /// Sets the cache directory; must run before any resolve/probe call.
    static func initialize(cacheDir: String) -> Int32 {
        cacheDir.withCString { mradar_init($0) }
    }

    /// `Playback.shared.resolve(input)` of the Rust engine. Throws `MRPlaybackError` on failure.
    static func resolve(source: String, id: String, name: String, artist: String) throws -> [String: Any] {
        let input: [String: Any] = ["source": source, "id": id, "name": name, "artist": artist]
        let data = try JSONSerialization.data(withJSONObject: input)
        let text = String(data: data, encoding: .utf8) ?? "{}"
        let reply = text.withCString { take(mradar_resolve_json($0)) }
        guard let obj = decode(reply) as? [String: Any] else {
            throw MRPlaybackError("后端没有返回结果", "UPSTREAM")
        }
        if let error = obj["error"] as? String {
            throw MRPlaybackError(error, obj["code"] as? String ?? "UPSTREAM")
        }
        return obj
    }

    /// `Playback.shared.getMedia(token)`: the verified cache file behind a media token.
    static func getMedia(_ token: String) -> (file: URL, size: Int64, mime: String)? {
        let reply = token.withCString { take(mradar_get_media_json($0)) }
        guard let obj = decode(reply) as? [String: Any], let path = obj["file"] as? String else { return nil }
        let size = (obj["size"] as? NSNumber)?.int64Value ?? 0
        let mime = obj["mime"] as? String ?? "audio/mpeg"
        return (URL(fileURLWithPath: path), size, mime)
    }

    /// `AudioProbe.probe` through the Rust backend (which calls the AVFoundation hook).
    static func probe(_ path: String) -> (hasAudio: Bool, duration: Double, fullDecoded: Bool, tailDecoded: Bool, mime: String, codec: String)? {
        let reply = path.withCString { take(mradar_probe_json($0)) }
        guard let obj = decode(reply) as? [String: Any], obj["error"] == nil else { return nil }
        return (obj["hasAudio"] as? Bool ?? false,
                (obj["duration"] as? NSNumber)?.doubleValue ?? 0,
                obj["fullDecoded"] as? Bool ?? false,
                obj["tailDecoded"] as? Bool ?? false,
                obj["mime"] as? String ?? "audio/mpeg",
                obj["codec"] as? String ?? "unknown")
    }

    /// `AudioProbe.fileExtension(for:)`.
    static func fileExtension(header: Data) -> String {
        header.withUnsafeBytes { raw in
            let base = raw.baseAddress?.assumingMemoryBound(to: UInt8.self)
            if let ext = mradar_file_extension(base, Int32(header.count)) {
                return String(cString: ext)
            }
            return "mp3"
        }
    }

    /// `AudioProbe.looksLikeAudio`.
    static func looksLikeAudio(header: Data) -> Bool {
        header.withUnsafeBytes { raw in
            let base = raw.baseAddress?.assumingMemoryBound(to: UInt8.self)
            return mradar_looks_like_audio(base, Int32(header.count)) != 0
        }
    }

    /// `Playback.shared.pinMedia` (no-op: the Rust cache evicts nothing).
    static func pinMedia(_ token: String?) {
        if let token {
            _ = token.withCString { mradar_pin_media($0) }
        } else {
            _ = mradar_pin_media(nil)
        }
    }

    /// `Playback.shared.pinNext` (the runner-up of the playlist queued for a gapless advance).
    /// The Rust media table never evicts, so there is nothing to pin.
    static func pinNext(_ token: String?) {
        _ = token
    }

    /// `RemoteAudioFetch.isRemoteURL`: public http(s) hosts only (Rust decides).
    static func isRemoteURL(_ text: String) -> Bool {
        text.withCString { mradar_is_remote_url($0) != 0 }
    }

    /// A cancellable direct-URL download by the Rust backend. `attach` receives the download
    /// handle (0 when the wait ends) so the job can cancel it. Returns the downloaded file path.
    static func fetchAudio(url: String, attach: (Int64) -> Void) throws -> String {
        let start = url.withCString { take(mradar_download_start($0)) }
        guard let started = decode(start) as? [String: Any],
              let handle = (started["handle"] as? NSNumber)?.int64Value, handle > 0 else {
            let obj = decode(start) as? [String: Any] ?? [:]
            throw MRPlaybackError(obj["error"] as? String ?? "音频下载失败，请重试",
                                  obj["code"] as? String ?? "UPSTREAM")
        }
        attach(handle)
        var result: Result<String, MRPlaybackError>?
        var waited = 0.0
        while result == nil {
            let reply = take(mradar_download_poll(handle))
            let obj = decode(reply) as? [String: Any] ?? [:]
            switch obj["status"] as? String {
            case "done":
                if let file = obj["file"] as? String {
                    result = .success(file)
                } else {
                    result = .failure(MRPlaybackError("音频下载失败，请重试", "UPSTREAM"))
                }
            case "error":
                result = .failure(MRPlaybackError(obj["error"] as? String ?? "音频下载失败，请重试",
                                                  obj["code"] as? String ?? "UPSTREAM"))
            default:
                Thread.sleep(forTimeInterval: 0.06)
                waited += 0.06
                if waited > 95 {
                    mradar_download_cancel(handle)
                    result = .failure(MRPlaybackError("音频下载超时，请重试", "UPSTREAM"))
                }
            }
        }
        attach(0)
        mradar_download_free(handle)
        switch result ?? .failure(MRPlaybackError("音频下载失败，请重试", "UPSTREAM")) {
        case .success(let file): return file
        case .failure(let error): throw error
        }
    }
}

/// The export staging store of the native download flow (formerly AudioExportStore.swift), now
/// the Rust store `mradar_export_*`: one temp directory of audio copies for the Files exporter.
final class RustExportStore {
    struct File {
        let url: URL
        let size: Int64
        let format: String
    }

    private var handle: Int64 = 0
    private let lock = NSLock()
    private(set) var files: [File] = []
    private(set) var totalBytes: Int64 = 0
    let directory: URL

    init() throws {
        let reply = RustBackend.take(mradar_export_new())
        guard let obj = RustBackend.decode(reply) as? [String: Any],
              let h = (obj["handle"] as? NSNumber)?.int64Value, h != 0,
              let dir = obj["dir"] as? String else {
            throw MRPlaybackError("音频文件为空或已失效，请重试", "EXPORT_FILE")
        }
        handle = h
        directory = URL(fileURLWithPath: dir)
    }

    func stage(_ source: URL, name: String, artist: String) throws -> File {
        lock.lock()
        defer { lock.unlock() }
        let reply = source.path.withCString { src in
            name.withCString { n in
                artist.withCString { a in
                    RustBackend.take(mradar_export_stage(handle, src, n, a))
                }
            }
        }
        guard let obj = RustBackend.decode(reply) as? [String: Any] else {
            throw MRPlaybackError("音频文件为空或已失效，请重试", "EXPORT_FILE")
        }
        if let error = obj["error"] as? String {
            throw MRPlaybackError(error, obj["code"] as? String ?? "EXPORT_FILE")
        }
        guard let path = obj["url"] as? String else {
            throw MRPlaybackError("音频文件为空或已失效，请重试", "EXPORT_FILE")
        }
        let file = File(url: URL(fileURLWithPath: path),
                        size: (obj["size"] as? NSNumber)?.int64Value ?? 0,
                        format: obj["format"] as? String ?? "")
        files.append(file)
        totalBytes += file.size
        return file
    }

    func cleanup() {
        lock.lock()
        defer { lock.unlock() }
        if handle != 0 {
            mradar_export_cleanup(handle)
            handle = 0
        }
    }

    deinit {
        if handle != 0 { mradar_export_cleanup(handle) }
    }
}

/// The name the export flow's call sites use; now backed by the Rust store.
typealias AudioExportStore = RustExportStore
