//! DoH fallback DNS resolver.
//!
//! Port of the iOS `CDNResolver` + `RawHTTP` additions (PR #1, commit `5f487f41`): some
//! carrier resolvers drop the Kuwo CDN host names while the CDN itself is reachable. When
//! the system resolver returns no address for a host, ask a JSON DoH endpoint (`doh.pub`,
//! then `dns.alidns.com`), cache the A records for 10 minutes, and hand the addresses to
//! reqwest. reqwest keeps the original host name for the `Host` header and TLS SNI, so the
//! request is the same as a system-resolved one — only the address comes from DoH.
//!
//! The DoH endpoints themselves are pinned to their published addresses, so the lookup
//! does not depend on the system resolver that just failed.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use serde_json::Value;

const TTL: Duration = Duration::from_secs(600);
const TIMEOUT: Duration = Duration::from_secs(6);

/// JSON DoH endpoints (host names + published addresses for the pin).
const ENDPOINTS: [(&str, &str); 2] = [
    ("https://doh.pub/dns-query", "1.12.12.12:443"),
    ("https://dns.alidns.com/resolve", "223.5.5.5:443"),
];

pub struct DohResolver {
    client: reqwest::Client,
    cache: Arc<Mutex<HashMap<String, (Vec<IpAddr>, Instant)>>>,
}

impl DohResolver {
    pub fn new() -> Arc<DohResolver> {
        let mut builder = reqwest::Client::builder()
            .timeout(Duration::from_secs(8))
            .redirect(reqwest::redirect::Policy::limited(3));
        for (base, ip) in ENDPOINTS {
            if let (Some(host), Ok(addr)) = (
                reqwest::Url::parse(base)
                    .ok()
                    .and_then(|u| u.host_str().map(str::to_string)),
                ip.parse::<SocketAddr>(),
            ) {
                builder = builder.resolve(&host, addr);
            }
        }
        let client = builder.build().unwrap_or_else(|_| reqwest::Client::new());
        Arc::new(DohResolver {
            client,
            cache: Arc::new(Mutex::new(HashMap::new())),
        })
    }
}

/// `CDNResolver.isPrivate`: never hand out loopback / LAN / CGNAT answers from DoH.
fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 0
                || o[0] == 10
                || o[0] == 127
                || (o[0] == 169 && o[1] == 254)
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        IpAddr::V6(v6) => {
            let s = v6.segments();
            v6.is_loopback() || (s[0] & 0xffc0) == 0xfe80 || (s[0] & 0xfe00) == 0xfc00
        }
    }
}

async fn doh_lookup(
    client: &reqwest::Client,
    cache: &Mutex<HashMap<String, (Vec<IpAddr>, Instant)>>,
    host: &str,
    endpoints: &[(&str, &str)],
) -> Vec<IpAddr> {
    if let Ok(cache) = cache.lock()
        && let Some((ips, at)) = cache.get(host)
        && at.elapsed() < TTL
    {
        return ips.clone();
    }
    let mut found: Vec<IpAddr> = Vec::new();
    for (base, _) in endpoints {
        let Ok(mut url) = reqwest::Url::parse(base) else {
            continue;
        };
        url.query_pairs_mut()
            .append_pair("name", host)
            .append_pair("type", "A");
        let fut = async {
            let resp = client
                .get(url.clone())
                .header("Accept", "application/dns-json")
                .send()
                .await
                .ok()?;
            if !resp.status().is_success() {
                return None;
            }
            let text = resp.text().await.ok()?;
            let json: Value = serde_json::from_str(&text).ok()?;
            let answers = json.get("Answer")?.as_array()?;
            let mut ips: Vec<IpAddr> = Vec::new();
            for a in answers {
                if a.get("type").and_then(Value::as_u64) != Some(1) {
                    continue;
                }
                let Some(data) = a.get("data").and_then(Value::as_str) else {
                    continue;
                };
                if let Ok(ip) = data.trim().parse::<IpAddr>()
                    && !is_private(ip)
                    && !ips.contains(&ip)
                {
                    ips.push(ip);
                }
            }
            if ips.is_empty() { None } else { Some(ips) }
        };
        if let Ok(Some(ips)) = tokio::time::timeout(TIMEOUT + Duration::from_secs(2), fut).await {
            found = ips;
            break;
        }
    }
    if let Ok(mut cache) = cache.lock() {
        cache.insert(host.to_string(), (found.clone(), Instant::now()));
    }
    found
}

impl Resolve for DohResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        let client = self.client.clone();
        let cache = self.cache.clone();
        Box::pin(async move {
            let host2 = host.clone();
            let system: Vec<SocketAddr> = tokio::task::spawn_blocking(move || {
                use std::net::ToSocketAddrs;
                (host2.as_str(), 0u16)
                    .to_socket_addrs()
                    .map(|it| it.collect::<Vec<SocketAddr>>())
                    .unwrap_or_default()
            })
            .await
            .unwrap_or_default();
            let mut addrs = system;
            if addrs.is_empty() {
                addrs = doh_lookup(&client, &cache, &host, &ENDPOINTS)
                    .await
                    .into_iter()
                    .map(|ip| SocketAddr::new(ip, 0))
                    .collect();
            }
            if addrs.is_empty() {
                return Err(Box::new(std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    format!("dns lookup failed for {host}"),
                ))
                    as Box<dyn std::error::Error + Send + Sync>);
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    #[test]
    fn private_addresses_are_filtered() {
        for ip in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.1.1",
            "172.16.0.1",
            "192.168.1.6",
            "::1",
            "fe80::1",
            "fd00::1",
        ] {
            assert!(is_private(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["1.12.12.12", "203.0.113.7", "223.5.5.5"] {
            assert!(!is_private(ip.parse().unwrap()), "{ip}");
        }
    }

    #[tokio::test]
    async fn doh_lookup_reads_a_answers_skipping_private_ones_and_caches_the_result() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let hits = Arc::new(Mutex::new(0usize));
        let hits2 = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut s = stream;
                let mut buf = [0u8; 2048];
                let n = s.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                assert!(req.contains("name=cdn.example"), "{req}");
                *hits2.lock().unwrap() += 1;
                let body = r#"{"Status":0,"Answer":[{"name":"cdn.example","type":5,"data":"x.cdn.example."},{"name":"cdn.example","type":1,"data":"203.0.113.7"},{"name":"cdn.example","type":1,"data":"10.0.0.9"}]}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/dns-json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = s.write_all(resp.as_bytes());
            }
        });
        let cache: Mutex<HashMap<String, (Vec<IpAddr>, Instant)>> = Mutex::new(HashMap::new());
        let client = reqwest::Client::new();
        let url = format!("http://127.0.0.1:{port}/dns-query");
        let endpoints = [(url.as_str(), "")];
        let got = doh_lookup(&client, &cache, "cdn.example", &endpoints).await;
        assert_eq!(got, vec!["203.0.113.7".parse::<IpAddr>().unwrap()]);
        // Second lookup is served from the cache: no second request.
        let again = doh_lookup(&client, &cache, "cdn.example", &endpoints).await;
        assert_eq!(again, got);
        assert_eq!(*hits.lock().unwrap(), 1);
    }
}
