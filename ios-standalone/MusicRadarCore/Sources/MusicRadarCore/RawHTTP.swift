import Foundation
import Network

/// 极简 HTTP/1.1 客户端：连 IP、自己写 `Host:` 头。
/// 用途只有一个——系统 DNS 解析不到 CDN 域名时，用 DoH 拿到的 IP 直连把音频取回来。
/// 只支持明文 http（酷我 CDN 就是 http），https 仍走 URLSession。
public enum RawHTTP {
    public struct Response {
        public var status: Int
        public var body: Data
    }

    public static func get(_ url: URL, host: String, ip: String, headers: [String: String],
                           timeout: TimeInterval = 45, maxBytes: Int = 40 * 1024 * 1024) throws -> Response {
        guard url.scheme == "http" else {
            throw MRPlaybackError("https 不支持直连回退", "UPSTREAM")
        }
        let port = UInt16(url.port ?? 80)
        guard let nwPort = NWEndpoint.Port(rawValue: port) else {
            throw MRPlaybackError("端口无效", "UPSTREAM")
        }
        var path = url.path.isEmpty ? "/" : url.path
        if let q = url.query, !q.isEmpty { path += "?" + q }

        var req = "GET \(path) HTTP/1.1\r\n"
        req += "Host: \(host)\r\n"
        req += "User-Agent: \(headers["User-Agent"] ?? Http.UA)\r\n"
        if let ref = headers["Referer"] { req += "Referer: \(ref)\r\n" }
        if let range = headers["Range"] { req += "Range: \(range)\r\n" }
        req += "Accept: */*\r\nAccept-Encoding: identity\r\nConnection: close\r\n\r\n"

        let queue = DispatchQueue(label: "musicradar.rawhttp")
        let conn = NWConnection(host: NWEndpoint.Host(ip), port: nwPort, using: .tcp)
        let sem = DispatchSemaphore(value: 0)

        var buffer = Data()
        var status = 0
        var body = Data()
        var headerParsed = false
        var failure: Error?
        var finished = false

        func finish(_ err: Error?) {
            if finished { return }
            finished = true
            if let err = err { failure = err }
            sem.signal()
        }

        func readLoop() {
            conn.receive(minimumIncompleteLength: 1, maximumLength: 65536) { data, _, isComplete, error in
                if let data = data, !data.isEmpty {
                    if headerParsed {
                        body.append(data)
                        if body.count > maxBytes {
                            conn.cancel(); finish(MRPlaybackError("音频文件超过上限", "INVALID_AUDIO")); return
                        }
                    } else {
                        buffer.append(data)
                        if let r = buffer.range(of: Data("\r\n\r\n".utf8)) {
                            let head = buffer.subdata(in: 0..<r.lowerBound)
                            let rest = buffer.subdata(in: (r.upperBound)..<buffer.count)
                            let text = String(data: head, encoding: .utf8) ?? ""
                            let lines = text.components(separatedBy: "\r\n")
                            if let first = lines.first {
                                let parts = first.split(separator: " ")
                                if parts.count >= 2 { status = Int(parts[1]) ?? 0 }
                            }
                            headerParsed = true
                            buffer = Data()
                            if !rest.isEmpty { body.append(rest) }
                        } else if buffer.count > 128 * 1024 {
                            conn.cancel(); finish(MRPlaybackError("响应头异常", "UPSTREAM")); return
                        }
                    }
                }
                if let error = error {
                    conn.cancel(); finish(error); return
                }
                if isComplete {
                    conn.cancel(); finish(nil); return
                }
                readLoop()
            }
        }

        conn.stateUpdateHandler = { state in
            switch state {
            case .ready:
                conn.send(content: Data(req.utf8), completion: .contentProcessed { error in
                    if let error = error { conn.cancel(); finish(error); return }
                    readLoop()
                })
            case .failed(let error):
                finish(error)
            case .cancelled:
                finish(nil)
            default:
                break
            }
        }
        conn.start(queue: queue)

        if sem.wait(timeout: .now() + timeout) == .timedOut {
            conn.cancel()
            throw MRPlaybackError("音频直连超时", "UPSTREAM")
        }
        conn.cancel()
        if let failure = failure { throw failure }
        guard status > 0 else { throw MRPlaybackError("无 HTTP 响应", "UPSTREAM") }

        var out = body
        if let decoded = decodeChunked(out) { out = decoded }
        return Response(status: status, body: out)
    }

    /// 有些 CDN 即使请求了 `Connection: close` 也会回 chunked。
    private static func decodeChunked(_ data: Data) -> Data? {
        guard !data.isEmpty else { return nil }
        var out = Data()
        var i = data.startIndex
        var sawChunk = false
        while i < data.endIndex {
            guard let lineEnd = data[i...].range(of: Data("\r\n".utf8)) else { return sawChunk ? out : nil }
            let lineData = data[i..<lineEnd.lowerBound]
            guard let line = String(data: lineData, encoding: .utf8) else { return sawChunk ? out : nil }
            let sizeText = line.split(separator: ";").first.map(String.init) ?? line
            guard let size = Int(sizeText.trimmingCharacters(in: .whitespaces), radix: 16) else {
                return sawChunk ? out : nil
            }
            sawChunk = true
            i = lineEnd.upperBound
            if size == 0 { return out }
            let end = data.index(i, offsetBy: size, limitedBy: data.endIndex)
            guard let chunkEnd = end else { return out }
            out.append(data[i..<chunkEnd])
            i = chunkEnd
            if let crlf = data[i...].range(of: Data("\r\n".utf8)) { i = crlf.upperBound }
        }
        return sawChunk ? out : nil
    }
}
