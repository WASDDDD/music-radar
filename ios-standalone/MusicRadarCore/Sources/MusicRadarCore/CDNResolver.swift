import Foundation

/// 系统 DNS 解析兜底：getaddrinfo 失败时改走 DoH（doh.pub / alidns），
/// 只为「域名解析不到、但 CDN 本身可用」这种情况服务（酷我 CDN 就是典型）。
public enum CDNResolver {
    private static let lock = NSLock()
    private static var cache: [String: (ips: [String], at: Date)] = [:]
    private static let ttl: TimeInterval = 600

    public static func ips(for host: String, timeout: TimeInterval = 6) -> [String] {
        let key = host.lowercased()
        lock.lock()
        if let hit = cache[key], Date().timeIntervalSince(hit.at) < ttl {
            lock.unlock()
            return hit.ips
        }
        lock.unlock()

        var out = system(host)
        if out.isEmpty {
            for ep in ["https://doh.pub/dns-query", "https://dns.alidns.com/resolve"] {
                out = doh(host, endpoint: ep, timeout: timeout)
                if !out.isEmpty { break }
            }
        }
        out = out.filter { !isPrivate($0) }
        lock.lock()
        cache[key] = (out, Date())
        lock.unlock()
        return out
    }

    /// 直接给一次系统解析结果（不做 DoH、不写缓存），用于自检。
    public static func systemOnly(_ host: String) -> [String] {
        system(host)
    }

    private static func system(_ host: String) -> [String] {
        var hints = addrinfo(ai_flags: AI_ADDRCONFIG, ai_family: AF_UNSPEC,
                             ai_socktype: SOCK_STREAM, ai_protocol: IPPROTO_TCP,
                             ai_addrlen: 0, ai_canonname: nil, ai_addr: nil, ai_next: nil)
        var res: UnsafeMutablePointer<addrinfo>?
        guard getaddrinfo(host, nil, &hints, &res) == 0, let head = res else { return [] }
        defer { freeaddrinfo(head) }
        var out: [String] = []
        var cur: UnsafeMutablePointer<addrinfo>? = head
        while let p = cur {
            if let sa = p.pointee.ai_addr {
                var buf = [CChar](repeating: 0, count: Int(NI_MAXHOST))
                if getnameinfo(sa, p.pointee.ai_addrlen, &buf, socklen_t(buf.count), nil, 0, NI_NUMERICHOST) == 0 {
                    let ip = String(cString: buf)
                    if !ip.isEmpty && !out.contains(ip) { out.append(ip) }
                }
            }
            cur = p.pointee.ai_next
        }
        return out
    }

    private static func doh(_ host: String, endpoint: String, timeout: TimeInterval) -> [String] {
        guard var comps = URLComponents(string: endpoint) else { return [] }
        comps.queryItems = [
            URLQueryItem(name: "name", value: host),
            URLQueryItem(name: "type", value: "A")
        ]
        guard let u = comps.url else { return [] }
        var req = URLRequest(url: u)
        req.timeoutInterval = timeout
        req.setValue("application/dns-json", forHTTPHeaderField: "Accept")
        req.setValue(Http.UA, forHTTPHeaderField: "User-Agent")

        let sem = DispatchSemaphore(value: 0)
        var body: Data?
        let cfg = URLSessionConfiguration.ephemeral
        cfg.requestCachePolicy = .reloadIgnoringLocalCacheData
        let session = URLSession(configuration: cfg)
        session.dataTask(with: req) { data, _, _ in
            body = data
            sem.signal()
        }.resume()
        _ = sem.wait(timeout: .now() + timeout + 2)
        session.invalidateAndCancel()

        guard let d = body,
              let obj = try? JSONSerialization.jsonObject(with: d) as? [String: Any],
              let answers = obj["Answer"] as? [[String: Any]] else { return [] }
        var out: [String] = []
        for a in answers {
            let type = (a["type"] as? Int) ?? 0
            guard type == 1, let ip = a["data"] as? String else { continue }
            let v = ip.trimmingCharacters(in: .whitespaces)
            if !v.isEmpty && !out.contains(v) { out.append(v) }
        }
        return out
    }

    public static func isPrivate(_ ip: String) -> Bool {
        let t = ip.trimmingCharacters(in: .whitespaces)
        if t.isEmpty { return true }
        if t == "::1" || t.hasPrefix("fe80:") || t.hasPrefix("fc") || t.hasPrefix("fd") { return true }
        let parts = t.split(separator: ".").compactMap { Int($0) }
        guard parts.count == 4 else { return false }
        let a = parts[0], b = parts[1]
        if a == 10 || a == 127 || a == 0 { return true }
        if a == 169 && b == 254 { return true }
        if a == 172 && (16...31).contains(b) { return true }
        if a == 192 && b == 168 { return true }
        if a == 100 && (64...127).contains(b) { return true }
        return false
    }
}
