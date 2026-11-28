import XCTest
@testable import MusicRadarCore

final class AudioExportTests: XCTestCase {
    private func sandbox() throws -> URL {
        let directory = FileManager.default.temporaryDirectory.appendingPathComponent("mr-export-tests-" + UUID().uuidString)
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: directory) }
        return directory
    }

    private func audio(_ parent: URL, prefix: [UInt8] = [0x49, 0x44, 0x33]) throws -> URL {
        var bytes = Data(repeating: 0, count: 128)
        bytes.replaceSubrange(0..<prefix.count, with: prefix)
        let source = parent.appendingPathComponent(UUID().uuidString + ".bin")
        try bytes.write(to: source)
        return source
    }

    func testExportCopiesOriginalAndUsesActualFormat() throws {
        let parent = try sandbox()
        let source = try audio(parent, prefix: [0x66, 0x4C, 0x61, 0x43])
        let original = try Data(contentsOf: source)
        let store = try AudioExportStore(parent: parent)
        let file = try store.stage(source, name: "晴天", artist: "歌手")
        XCTAssertEqual(file.url.lastPathComponent, "晴天 - 歌手.flac")
        XCTAssertEqual(file.format, "flac")
        XCTAssertEqual(try Data(contentsOf: file.url), original)
        XCTAssertEqual(try Data(contentsOf: source), original)
        store.cleanup()
        XCTAssertFalse(FileManager.default.fileExists(atPath: store.directory.path))
        XCTAssertEqual(try Data(contentsOf: source), original, "Cleanup must not touch the playback cache")
    }

    func testDuplicateAndUnsafeUnicodeNames() throws {
        let parent = try sandbox()
        let source = try audio(parent)
        let store = try AudioExportStore(parent: parent)
        let longName = "../" + String(repeating: "歌🎵", count: 100) + "\\\n"
        let first = try store.stage(source, name: longName, artist: "A/B:C")
        let second = try store.stage(source, name: longName, artist: "A/B:C")
        XCTAssertEqual(first.url.deletingLastPathComponent(), store.directory)
        XCTAssertFalse(first.url.lastPathComponent.contains("/"))
        XCTAssertFalse(first.url.lastPathComponent.contains("\\"))
        XCTAssertLessThan(first.url.lastPathComponent.utf8.count, 190)
        XCTAssertTrue(second.url.lastPathComponent.hasSuffix(" (2).mp3"))
        XCTAssertNotEqual(first.url, second.url)
        let unnamed = try store.stage(source, name: "...", artist: " ")
        XCTAssertEqual(unnamed.url.lastPathComponent, "未知曲目 - 未知歌手.mp3")
    }

    func testRejectsNonAudioAndHonorsBothCapacityLimits() throws {
        let parent = try sandbox()
        let source = try audio(parent)
        let invalid = parent.appendingPathComponent("upstream.html")
        try Data("<html>not an audio file</html>".utf8).write(to: invalid)
        let store = try AudioExportStore(parent: parent, maxFileBytes: 128, maxTotalBytes: 255)
        XCTAssertThrowsError(try store.stage(invalid, name: "Error", artist: "")) {
            XCTAssertEqual(($0 as? MRPlaybackError)?.code, "INVALID_AUDIO")
        }
        _ = try store.stage(source, name: "One", artist: "")
        XCTAssertThrowsError(try store.stage(source, name: "Two", artist: "")) {
            XCTAssertEqual(($0 as? MRPlaybackError)?.code, "EXPORT_LIMIT")
        }
        XCTAssertEqual(store.files.count, 1)
        XCTAssertEqual(store.totalBytes, 128)
        let small = try AudioExportStore(parent: parent, maxFileBytes: 127)
        XCTAssertThrowsError(try small.stage(source, name: "Large", artist: "")) {
            XCTAssertEqual(($0 as? MRPlaybackError)?.code, "EXPORT_LIMIT")
        }
    }

    func testActualContainerSuffixIncludesADTS() throws {
        let cases: [([UInt8], String)] = [
            ([0xFF, 0xF1, 0x50], "aac"), ([0xFF, 0xF9, 0x50], "aac"),
            ([0xFF, 0xFB, 0x90], "mp3"), ([0x49, 0x44, 0x33], "mp3"),
            ([0x66, 0x4C, 0x61, 0x43], "flac"),
            ([0, 0, 0, 24, 0x66, 0x74, 0x79, 0x70], "m4a"),
            ([0x4F, 0x67, 0x67, 0x53], "ogg"),
            ([0x52, 0x49, 0x46, 0x46], "wav")
        ]
        let parent = try sandbox()
        let store = try AudioExportStore(parent: parent)
        for (prefix, expected) in cases {
            let file = try store.stage(try audio(parent, prefix: prefix), name: "Format", artist: "")
            XCTAssertEqual(file.format, expected)
            XCTAssertEqual(file.url.pathExtension, expected)
        }
    }

    func testBatch64KeepsPlayingTokenAndStagesEveryFile() throws {
        let parent = try sandbox()
        let source = try audio(parent)
        let entry: [String: Any] = ["file": source.lastPathComponent, "size": 128,
                                   "mime": "audio/mpeg", "duration": 180,
                                   "name": "Playing", "artist": "Artist"]
        let key = TextUtil.canonKey("Playing", "Artist")
        try JSONSerialization.data(withJSONObject: [key: entry]).write(to: parent.appendingPathComponent("manifest.json"))
        let playback = Playback(cacheDirectory: parent)
        var input = MRPlaybackInput()
        input.source = "netease"; input.id = "123"; input.name = "Playing"; input.artist = "Artist"
        let initial = try playback.resolve(input)
        let playing = String(try XCTUnwrap(initial["url"] as? String).dropFirst(7))
        playback.pinMedia(playing)
        let store = try AudioExportStore(parent: parent)
        var firstExportToken = ""
        for index in 0..<64 {
            let result = try playback.resolve(input)
            let token = String(try XCTUnwrap(result["url"] as? String).dropFirst(7))
            if index == 0 { firstExportToken = token }
            let media = try XCTUnwrap(playback.getMedia(token))
            _ = try store.stage(media.file, name: "Batch", artist: "Artist")
            XCTAssertNotNil(playback.getMedia(playing), "Batch must preserve the original player's seek URL")
        }
        XCTAssertEqual(store.files.count, 64)
        XCTAssertNil(playback.getMedia(firstExportToken), "Ordinary export tokens still expire at the normal bound")
        XCTAssertEqual(try Data(contentsOf: XCTUnwrap(playback.getMedia(playing)).file), try Data(contentsOf: source))
        playback.pinMedia(nil)
        XCTAssertNil(playback.getMedia(playing), "The extra pinned entry must be released when playback unloads")
    }
}
