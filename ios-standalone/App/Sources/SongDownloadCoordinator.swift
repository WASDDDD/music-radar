import UIKit

/// Download preparation runs off the main thread. Files is opened once per request,
/// and only its delegate callback is reported to the page as a completed save.
final class SongDownloadCoordinator: NSObject, UIDocumentPickerDelegate, UIAdaptivePresentationControllerDelegate {
    private final class Job {
        let id: String
        let items: [[String: Any]]
        let quality: String
        let store: AudioExportStore
        let event: ([String: Any]) -> Void
        var failures: [String] = []
        var fallback = 0
        var exportPresented = false // main thread only
        private let lock = NSLock()
        private var stopped = false
        private var task: URLSessionTask?

        init(id: String, items: [[String: Any]], quality: String, store: AudioExportStore,
             event: @escaping ([String: Any]) -> Void) {
            self.id = id; self.items = items; self.quality = quality
            self.store = store; self.event = event
        }
        var cancelled: Bool { lock.lock(); defer { lock.unlock() }; return stopped }
        func attach(_ task: URLSessionTask?) {
            lock.lock(); self.task = task; let stop = stopped; lock.unlock()
            if stop { task?.cancel() }
        }
        func cancel() {
            lock.lock(); stopped = true; let active = task; lock.unlock()
            active?.cancel()
        }
    }

    private weak var presenter: UIViewController?
    private var current: Job? // only read/write on main
    private var picker: UIDocumentPickerViewController?
    private let worker = DispatchQueue(label: "musicradar.export", qos: .utility)

    init(presenter: UIViewController) { self.presenter = presenter }

    func handle(_ body: [String: Any], event: @escaping ([String: Any]) -> Void) {
        guard let id = body["id"] as? String, !id.isEmpty, id.count <= 100 else { return }
        if body["op"] as? String == "cancel" {
            if let job = current, job.id == id, !job.exportPresented { job.cancel() }
            return
        }
        guard body["op"] as? String == "save",
              let items = body["items"] as? [[String: Any]], !items.isEmpty, items.count <= 500 else {
            event(["id": id, "status": "error", "error": "请每次选择 1–500 首歌曲"]); return
        }
        guard current == nil else {
            event(["id": id, "status": "error", "error": "已有保存任务，请完成或取消后重试"]); return
        }
        do {
            let job = Job(id: id, items: items, quality: body["quality"] as? String ?? "standard",
                          store: try AudioExportStore(), event: event)
            current = job
            worker.async { [weak self] in self?.prepare(job) }
        } catch {
            event(["id": id, "status": "error", "error": error.localizedDescription])
        }
    }

    func cancelForPageReset() {
        guard let job = current else { return }
        job.cancel()
        current = nil
        let displayed = picker
        picker = nil
        if job.exportPresented {
            if let displayed = displayed {
                displayed.dismiss(animated: false) { job.store.cleanup() }
            } else { job.store.cleanup() }
        }
        // A preparing job releases its own staging directory after its worker stops.
    }

    private func prepare(_ job: Job) {
        for (index, item) in job.items.enumerated() {
            if job.cancelled { break }
            let name = item["name"] as? String ?? "未知曲目"
            emit(job, ["status": "progress", "index": index + 1, "total": job.items.count, "name": name])
            do {
                // Copy immediately after each resolve: playback tokens only keep the latest 32 entries.
                let staged = try stage(item, job: job)
                if job.quality == "flac" && staged.format != "flac" { job.fallback += 1 }
            } catch {
                if job.cancelled { break }
                let detail = (error as? MRPlaybackError)?.message ?? error.localizedDescription
                job.failures.append(name + "：" + detail)
            }
        }
        DispatchQueue.main.async { [weak self] in
            guard let self = self, self.current === job else { job.store.cleanup(); return }
            if job.cancelled { self.finish(job, status: "cancelled"); return }
            guard !job.store.files.isEmpty else {
                self.finish(job, status: "error", error: job.failures.first ?? "本次没有可保存的音频"); return
            }
            guard let host = self.presenter, host.presentedViewController == nil, host.viewIfLoaded?.window != nil else {
                self.finish(job, status: "error", error: "请回到音乐雷达后重新保存"); return
            }
            let picker = UIDocumentPickerViewController(forExporting: job.store.files.map { $0.url }, asCopy: true)
            picker.delegate = self
            picker.modalPresentationStyle = .formSheet
            self.picker = picker
            job.exportPresented = true
            var state = self.summary(job)
            state["status"] = "choosing"
            self.emit(job, state)
            host.present(picker, animated: true)
            picker.presentationController?.delegate = self
        }
    }

    private func stage(_ item: [String: Any], job: Job) throws -> AudioExportStore.File {
        let name = item["name"] as? String ?? "未知曲目"
        let artist = item["artist"] as? String ?? "未知歌手"
        let source = item["source"] as? String ?? ""
        if ["netease", "tencent", "kugou", "kuwo"].contains(source) {
            // The Rust backend resolves, verifies and caches the track (same engine as /playback).
            let result = try RustBackend.resolve(source: source, id: item["id"] as? String ?? "",
                                                 name: name, artist: artist)
            if job.cancelled { throw URLError(.cancelled) }
            guard result["verifiedFull"] as? Bool == true,
                  result["fullDecoded"] as? Bool == true, result["tailDecoded"] as? Bool == true,
                  let path = result["url"] as? String,
                  path.range(of: "^/media/[a-f0-9]{36}$", options: .regularExpression) != nil,
                  let media = RustBackend.getMedia(String(path.dropFirst(7))) else {
                throw MRPlaybackError("音频未通过完整核验或缓存已失效，请重试", "EXPORT_FILE")
            }
            return try job.store.stage(media.file, name: name, artist: artist)
        }
        // Other supported direct audio URLs use a disk-backed, cancellable download,
        // not a large Blob/base64 message in the WebView.
        guard let text = item["url"] as? String, let url = URL(string: text), RemoteAudioFetch.isRemoteURL(url) else {
            throw MRPlaybackError("这首歌没有有效的音频下载地址", "EXPORT_URL")
        }
        let fetcher = RemoteAudioFetch(destination: job.store.directory.appendingPathComponent("incoming-" + UUID().uuidString))
        let incoming = try fetcher.fetch(url, attach: job.attach)
        defer { try? FileManager.default.removeItem(at: incoming) }
        if job.cancelled { throw URLError(.cancelled) }
        let handle = try FileHandle(forReadingFrom: incoming)
        let header = try handle.read(upToCount: 12) ?? Data()
        try? handle.close()
        guard RustBackend.looksLikeAudio(header: header) else {
            throw MRPlaybackError("音源未返回音频文件，请尝试其他音源", "INVALID_AUDIO")
        }
        // AVFoundation uses the actual container suffix while probing the download.
        let typed = incoming.appendingPathExtension(RustBackend.fileExtension(header: header))
        try FileManager.default.moveItem(at: incoming, to: typed)
        defer { try? FileManager.default.removeItem(at: typed) }
        guard let probe = RustBackend.probe(typed.path),
              probe.hasAudio, probe.duration >= 10, probe.fullDecoded, probe.tailDecoded else {
            throw MRPlaybackError("音频未通过完整解码核验", "INVALID_AUDIO")
        }
        let expected = (item["duration"] as? NSNumber)?.doubleValue ?? 0
        if expected > 0 && abs(probe.duration - expected) > max(4, expected * 0.025) {
            throw MRPlaybackError("音频时长与曲目资料不符", "DURATION_MISMATCH")
        }
        if job.cancelled { throw URLError(.cancelled) }
        return try job.store.stage(typed, name: name, artist: artist)
    }

    private func summary(_ job: Job) -> [String: Any] {
        ["count": job.store.files.count, "bytes": job.store.totalBytes,
         "filenames": job.store.files.map { $0.url.lastPathComponent },
         "fallback": job.fallback, "failures": job.failures]
    }

    private func emit(_ job: Job, _ value: [String: Any]) {
        DispatchQueue.main.async { [weak self] in
            guard self?.current === job else { return }
            var result = value; result["id"] = job.id
            job.event(result)
        }
    }

    private func finish(_ job: Job, status: String, error: String? = nil, savedCount: Int = 0) {
        guard current === job else { return }
        var result = summary(job)
        result["id"] = job.id; result["status"] = status; result["savedCount"] = savedCount
        if let error = error { result["error"] = error }
        current = nil; picker = nil
        // Keep staging files alive until the system exporter has delivered its result.
        job.store.cleanup()
        job.event(result)
    }

    func documentPicker(_ controller: UIDocumentPickerViewController, didPickDocumentsAt urls: [URL]) {
        guard controller === picker, let job = current else { return }
        // An empty callback is never reported as a saved file.
        finish(job, status: urls.isEmpty ? "cancelled" : "saved", savedCount: urls.count)
    }

    func documentPickerWasCancelled(_ controller: UIDocumentPickerViewController) {
        guard controller === picker, let job = current else { return }
        finish(job, status: "cancelled")
    }

    func presentationControllerDidDismiss(_ presentationController: UIPresentationController) {
        guard presentationController.presentedViewController === picker, let job = current else { return }
        finish(job, status: "cancelled")
    }
}

private final class RemoteAudioFetch: NSObject, URLSessionDownloadDelegate {
    private let destination: URL
    private let limit: Int64 = 100 * 1024 * 1024
    private let done = DispatchSemaphore(value: 0)
    private var result: Result<URL, Error>?
    private var overLimit = false

    init(destination: URL) { self.destination = destination }

    static func isRemoteURL(_ url: URL) -> Bool {
        guard ["https", "http"].contains(url.scheme?.lowercased() ?? ""),
              let host = url.host?.lowercased(), !host.isEmpty, url.user == nil, url.password == nil else { return false }
        if host == "localhost" || host.hasSuffix(".localhost") || host.hasSuffix(".local") || host == "::1" || host.contains(":") { return false }
        let parts = host.split(separator: ".").compactMap { Int($0) }
        if parts.count == 4 {
            if [0, 10, 127].contains(parts[0]) || parts[0] >= 224 || (parts[0] == 169 && parts[1] == 254) ||
                (parts[0] == 192 && parts[1] == 168) || (parts[0] == 172 && (16...31).contains(parts[1])) { return false }
        }
        return true
    }

    func fetch(_ url: URL, attach: (URLSessionTask?) -> Void) throws -> URL {
        let cfg = URLSessionConfiguration.ephemeral
        cfg.timeoutIntervalForRequest = 45
        cfg.timeoutIntervalForResource = 90
        cfg.requestCachePolicy = .reloadIgnoringLocalCacheData
        let session = URLSession(configuration: cfg, delegate: self, delegateQueue: nil)
        defer { attach(nil); session.invalidateAndCancel() }
        var request = URLRequest(url: url)
        request.setValue(RustBackend.httpUA, forHTTPHeaderField: "User-Agent")
        let task = session.downloadTask(with: request)
        attach(task); task.resume()
        guard done.wait(timeout: .now() + 95) == .success else {
            task.cancel(); throw MRPlaybackError("音频下载超时，请重试", "UPSTREAM")
        }
        guard let result = result else { throw URLError(.unknown) }
        return try result.get()
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, willPerformHTTPRedirection response: HTTPURLResponse,
                    newRequest request: URLRequest, completionHandler: @escaping (URLRequest?) -> Void) {
        completionHandler(request.url.map { Self.isRemoteURL($0) } == true ? request : nil)
    }

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask, didWriteData bytesWritten: Int64,
                    totalBytesWritten: Int64, totalBytesExpectedToWrite: Int64) {
        if totalBytesWritten > limit || totalBytesExpectedToWrite > limit {
            overLimit = true; downloadTask.cancel()
        }
    }

    func urlSession(_ session: URLSession, downloadTask: URLSessionDownloadTask, didFinishDownloadingTo location: URL) {
        do {
            guard let response = downloadTask.response as? HTTPURLResponse, (200..<300).contains(response.statusCode) else {
                throw MRPlaybackError("音频服务器返回错误，请尝试其他音源", "UPSTREAM")
            }
            let attrs = try FileManager.default.attributesOfItem(atPath: location.path)
            let size = (attrs[.size] as? NSNumber)?.int64Value ?? 0
            guard size > 0, size <= limit else { throw MRPlaybackError("音频为空或超过 100 MB 上限", "EXPORT_LIMIT") }
            try FileManager.default.moveItem(at: location, to: destination)
            result = .success(destination)
        } catch { result = .failure(error) }
    }

    func urlSession(_ session: URLSession, task: URLSessionTask, didCompleteWithError error: Error?) {
        if overLimit { result = .failure(MRPlaybackError("音频超过 100 MB 上限", "EXPORT_LIMIT")) }
        else if let error = error { result = .failure(error) }
        done.signal()
    }
}
