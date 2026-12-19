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

    private static func take(_ ptr: UnsafeMutablePointer<CChar>?) -> String? {
        guard let ptr else { return nil }
        defer { mradar_free_string(ptr) }
        return String(cString: ptr)
    }

    private static func decode(_ text: String?) -> Any? {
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
}
