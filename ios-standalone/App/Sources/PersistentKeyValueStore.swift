import Foundation

/// Durable, small key-value store backed by a single JSON file in the app container.
///
/// Purpose: the web UI keeps the user's personal playlists, imported-playlist
/// references and resume bookmark only in WKWebView `localStorage`. On iOS that
/// storage is not reliably flushed to disk when the process is terminated, so the
/// data can vanish after quitting and reopening the app. This store is the native,
/// durable mirror: the app writes these values here on every change and re-seeds
/// them into the page on launch.
public final class PersistentKeyValueStore {
    /// Absolute location of the backing JSON file.
    public let fileURL: URL

    private let lock = NSLock()
    private var cache: [String: String]

    /// Per-value byte cap. Oversize values (e.g. a runaway cache dump) are ignored
    /// so a single bad key cannot bloat the file.
    public static let maxValueBytes = 2 * 1024 * 1024

    /// - Parameter fileURL: backing file; defaults to `Application Support/MusicRadar/mr-store.json`.
    public init(fileURL: URL? = nil) {
        let url = fileURL ?? Self.defaultFileURL()
        self.fileURL = url
        self.cache = Self.read(from: url)
    }

    /// `Application Support/MusicRadar/mr-store.json`, creating the directory if needed.
    public static func defaultFileURL() -> URL {
        let fm = FileManager.default
        let base: URL
        if let dir = fm.urls(for: .applicationSupportDirectory, in: .userDomainMask).first {
            base = dir
        } else {
            base = fm.temporaryDirectory
        }
        let dir = base.appendingPathComponent("MusicRadar", isDirectory: true)
        try? fm.createDirectory(at: dir, withIntermediateDirectories: true)
        return dir.appendingPathComponent("mr-store.json")
    }

    /// Current in-memory snapshot (a copy).
    public func snapshot() -> [String: String] {
        lock.lock(); defer { lock.unlock() }
        return cache
    }

    public var isEmpty: Bool {
        lock.lock(); defer { lock.unlock() }
        return cache.isEmpty
    }

    /// Re-read the backing file from disk, replacing the in-memory cache.
    @discardableResult
    public func load() -> [String: String] {
        lock.lock(); defer { lock.unlock() }
        cache = Self.read(from: fileURL)
        return cache
    }

    /// Upsert `value` for `key` and persist atomically.
    public func set(_ value: String, for key: String) {
        guard !key.isEmpty, value.utf8.count <= Self.maxValueBytes else { return }
        lock.lock(); defer { lock.unlock() }
        cache[key] = value
        persistLocked()
    }

    /// Remove `key` (if present) and persist.
    public func remove(_ key: String) {
        lock.lock(); defer { lock.unlock() }
        if cache.removeValue(forKey: key) != nil {
            persistLocked()
        }
    }

    /// Remove every stored key and persist.
    public func removeAll() {
        lock.lock(); defer { lock.unlock() }
        guard !cache.isEmpty else { return }
        cache.removeAll()
        persistLocked()
    }

    // MARK: - Private

    /// Must be called with `lock` held.
    private func persistLocked() {
        do {
            try FileManager.default.createDirectory(at: fileURL.deletingLastPathComponent(),
                                                    withIntermediateDirectories: true)
            let data = try JSONSerialization.data(withJSONObject: cache, options: [])
            try data.write(to: fileURL, options: .atomic)
        } catch {
            // Best-effort: keep the in-memory value even if the disk write fails.
        }
    }

    private static func read(from url: URL) -> [String: String] {
        guard let data = try? Data(contentsOf: url), !data.isEmpty else { return [:] }
        guard let obj = (try? JSONSerialization.jsonObject(with: data)) as? [String: Any] else {
            return [:]
        }
        var out: [String: String] = [:]
        for (k, v) in obj {
            if let s = v as? String { out[k] = s }
        }
        return out
    }
}
