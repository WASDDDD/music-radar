import XCTest
@testable import MusicRadarCore

final class PersistentStoreTests: XCTestCase {
    private func tempURL() -> URL {
        FileManager.default.temporaryDirectory
            .appendingPathComponent("mr-store-\(UUID().uuidString).json")
    }

    /// A second instance over the same file simulates the app being relaunched:
    /// the data must come back from disk, not from in-memory state.
    func testRoundTripSurvivesNewInstance() {
        let url = tempURL()
        defer { try? FileManager.default.removeItem(at: url) }

        let first = PersistentKeyValueStore(fileURL: url)
        first.set("[\"歌单一\",\"歌单二\"]", for: "mr.personal.v1")
        first.set("12345", for: "mr.personal.resume.v1")

        let relaunched = PersistentKeyValueStore(fileURL: url)
        XCTAssertEqual(relaunched.snapshot()["mr.personal.v1"], "[\"歌单一\",\"歌单二\"]")
        XCTAssertEqual(relaunched.snapshot()["mr.personal.resume.v1"], "12345")
    }

    func testRemoveAndRemoveAll() {
        let url = tempURL()
        defer { try? FileManager.default.removeItem(at: url) }

        let store = PersistentKeyValueStore(fileURL: url)
        store.set("x", for: "a")
        store.set("y", for: "b")
        store.remove("a")

        XCTAssertNil(PersistentKeyValueStore(fileURL: url).snapshot()["a"])
        XCTAssertEqual(PersistentKeyValueStore(fileURL: url).snapshot()["b"], "y")

        store.removeAll()
        XCTAssertTrue(PersistentKeyValueStore(fileURL: url).snapshot().isEmpty)
    }

    func testUnicodeAndLargeValue() {
        let url = tempURL()
        defer { try? FileManager.default.removeItem(at: url) }

        let big = String(repeating: "歌", count: 50_000)
        XCTAssertLessThan(big.utf8.count, PersistentKeyValueStore.maxValueBytes)

        let store = PersistentKeyValueStore(fileURL: url)
        store.set(big, for: "mr.personal.v1")
        XCTAssertEqual(PersistentKeyValueStore(fileURL: url).snapshot()["mr.personal.v1"], big)
    }

    func testCorruptFileDoesNotCrash() {
        let url = tempURL()
        defer { try? FileManager.default.removeItem(at: url) }
        try? Data("not json {{{".utf8).write(to: url)

        let store = PersistentKeyValueStore(fileURL: url)
        XCTAssertTrue(store.snapshot().isEmpty)

        store.set("ok", for: "k")
        XCTAssertEqual(PersistentKeyValueStore(fileURL: url).snapshot()["k"], "ok")
    }

    func testOversizeValueIgnored() {
        let url = tempURL()
        defer { try? FileManager.default.removeItem(at: url) }

        let store = PersistentKeyValueStore(fileURL: url)
        let huge = String(repeating: "a", count: PersistentKeyValueStore.maxValueBytes + 1)
        store.set(huge, for: "mr.personal.v1")
        XCTAssertNil(store.snapshot()["mr.personal.v1"])
    }
}
