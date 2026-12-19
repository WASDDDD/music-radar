import Foundation

/// A bounded, short-lived COPY of audio for the system Files exporter.
/// Playback cache originals are never moved, renamed or removed here.
public final class AudioExportStore {
    public struct File {
        public let url: URL
        public let size: Int64
        public let format: String
    }

    public let directory: URL
    public private(set) var files: [File] = []
    public private(set) var totalBytes: Int64 = 0
    private let maxFileBytes: Int64
    private let maxTotalBytes: Int64
    private var usedNames: Set<String> = []

    public init(parent: URL = FileManager.default.temporaryDirectory,
                maxFileBytes: Int64 = 100 * 1024 * 1024,
                maxTotalBytes: Int64 = 1024 * 1024 * 1024) throws {
        self.maxFileBytes = maxFileBytes
        self.maxTotalBytes = maxTotalBytes
        directory = parent.appendingPathComponent("MusicRadarExport-" + UUID().uuidString, isDirectory: true)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    public func stage(_ source: URL, name: String, artist: String) throws -> File {
        let fm = FileManager.default
        let attrs = try fm.attributesOfItem(atPath: source.path)
        guard attrs[.type] as? FileAttributeType == .typeRegular,
              let size = (attrs[.size] as? NSNumber)?.int64Value, size >= 12 else {
            throw MRPlaybackError("音频文件为空或已失效，请重试", "EXPORT_FILE")
        }
        guard size <= maxFileBytes, totalBytes <= maxTotalBytes - size else {
            throw MRPlaybackError("本次保存超过容量上限，请减少选择的曲目", "EXPORT_LIMIT")
        }
        let handle = try FileHandle(forReadingFrom: source)
        defer { try? handle.close() }
        // Keep the core package compatible with its iOS 13.0 deployment target.
        let header = handle.readData(ofLength: 12)
        guard RustBackend.looksLikeAudio(header: header) else {
            throw MRPlaybackError("返回内容不是可识别的音频文件", "INVALID_AUDIO")
        }
        let ext = RustBackend.fileExtension(header: header)
        let base = Self.component(name, fallback: "未知曲目") + " - " + Self.component(artist, fallback: "未知歌手")
        var filename = base + "." + ext
        var n = 2
        while usedNames.contains(filename.lowercased()) || fm.fileExists(atPath: directory.appendingPathComponent(filename).path) {
            filename = base + " (\(n))." + ext
            n += 1
        }
        let destination = directory.appendingPathComponent(filename)
        try fm.copyItem(at: source, to: destination)
        usedNames.insert(filename.lowercased())
        let file = File(url: destination, size: size, format: ext)
        files.append(file)
        totalBytes += size
        return file
    }

    public func cleanup() {
        // Only this store's UUID directory; never the playback cache or an export destination.
        try? FileManager.default.removeItem(at: directory)
    }

    private static func component(_ value: String, fallback: String) -> String {
        let forbidden = CharacterSet(charactersIn: "\\/:*?\"<>|").union(.controlCharacters)
        let clean = value.unicodeScalars.map { forbidden.contains($0) ? "_" : String($0) }.joined()
            .trimmingCharacters(in: .whitespacesAndNewlines.union(CharacterSet(charactersIn: ".")))
        var result = ""
        for character in clean {
            guard result.utf8.count + String(character).utf8.count <= 80 else { break }
            result.append(character)
        }
        return result.isEmpty ? fallback : result
    }
}
