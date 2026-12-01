//! Downloads of untrusted public pages are isolated from internal API clients.
use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use url::Url;

pub struct Page {
    pub url: String,
    pub content_type: String,
    pub body: String,
}
fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(a == 0
                || a == 10
                || a == 127
                || a >= 224
                || (a == 100 && (64..=127).contains(&b))
                || (a == 169 && b == 254)
                || (a == 172 && (16..=31).contains(&b))
                || (a == 192
                    && (b == 168 || (b == 0 && (c == 0 || c == 2)) || (b == 88 && c == 99)))
                || (a == 198 && (b == 18 || b == 19 || (b == 51 && c == 100)))
                || (a == 203 && b == 0 && c == 113))
        }
        IpAddr::V6(ip) => {
            let s = ip.segments();
            // Only global unicast, excluding special-use and transition networks.
            s[0] & 0xe000 == 0x2000
                && !(s[0] == 0x2001 && (s[1] < 0x200 || s[1] == 0xdb8))
                && s[0] != 0x2002
                && !(s[0] == 0x3fff && s[1] < 0x1000)
        }
    }
}
pub(crate) fn target(raw: &str) -> Result<Url, String> {
    let u = Url::parse(raw).map_err(|_| "invalid_url")?;
    if !matches!(u.scheme(), "http" | "https") || !u.username().is_empty() || u.password().is_some()
    {
        return Err("unsafe_url".into());
    }
    let host = u
        .host_str()
        .ok_or("invalid_host")?
        .trim_end_matches('.')
        .to_ascii_lowercase();
    if host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || !host.contains('.') && !host.contains(':')
    {
        return Err("private_destination".into());
    }
    if let Some(ip) = match u.host() {
        Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
        _ => None,
    } {
        if !public_ip(ip) {
            return Err("private_destination".into());
        }
    }
    Ok(u)
}
async fn addresses(u: &Url) -> Result<Vec<SocketAddr>, String> {
    let host = u.host_str().ok_or("invalid_host")?.trim_matches(['[', ']']);
    let port = u.port_or_known_default().ok_or("invalid_port")?;
    let addrs: Vec<_> = tokio::net::lookup_host((host, port))
        .await
        .map_err(|_| "dns_failed")?
        .collect();
    if addrs.is_empty() || addrs.iter().any(|a| !public_ip(a.ip())) {
        return Err("private_destination".into());
    }
    Ok(addrs)
}
pub async fn fetch(raw: &str) -> Result<Page, String> {
    tokio::time::timeout(Duration::from_secs(20), fetch_inner(raw))
        .await
        .map_err(|_| "timeout".to_owned())?
}
async fn fetch_inner(raw: &str) -> Result<Page, String> {
    let mut u = target(raw)?;
    for hop in 0..=5 {
        let addrs = addresses(&u).await?;
        // Pin the already validated DNS result and ignore environment proxies.
        let host = u.host_str().ok_or("invalid_host")?.trim_matches(['[', ']']);
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .resolve_to_addrs(host, &addrs)
            .connect_timeout(Duration::from_secs(5))
            .timeout(Duration::from_secs(15))
            .user_agent("DeepSearch/2.1 (+public-page-reader)")
            .build()
            .map_err(|_| "client_error")?;
        let mut response = client
            .get(u.clone())
            .header(
                "Accept",
                "text/html,application/xhtml+xml,text/plain,text/markdown,application/json;q=0.8",
            )
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    "timeout"
                } else {
                    "network_error"
                }
            })?;
        if response.status().is_redirection() {
            if hop == 5 {
                return Err("too_many_redirects".into());
            }
            let location = response
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or("invalid_redirect")?;
            u = target(u.join(location).map_err(|_| "invalid_redirect")?.as_str())?;
            continue;
        }
        if !response.status().is_success() {
            return Err(format!("HTTP {}", response.status().as_u16()));
        }
        let content_type = response
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        if !matches!(
            content_type.as_str(),
            "text/html"
                | "application/xhtml+xml"
                | "text/plain"
                | "text/markdown"
                | "application/json"
        ) {
            return Err("unsupported_content_type".into());
        }
        if response
            .content_length()
            .is_some_and(|n| n > crate::net::MAX_RESPONSE_BYTES as u64)
        {
            return Err("response_too_large".into());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| "response_stream_error")?
        {
            if bytes.len().saturating_add(chunk.len()) > crate::net::MAX_RESPONSE_BYTES {
                return Err("response_too_large".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        let body = String::from_utf8_lossy(&bytes).into_owned();
        if body.trim().is_empty() {
            return Err("empty_content".into());
        }
        return Ok(Page {
            url: u.to_string(),
            content_type,
            body,
        });
    }
    Err("too_many_redirects".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn private_targets_and_credentials_are_rejected_before_connecting() {
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let raw = format!("http://{}/secret", listener.local_addr().unwrap());
        assert_eq!(
            fetch(&raw).await.err().as_deref(),
            Some("private_destination")
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(25), listener.accept())
                .await
                .is_err()
        );
        for raw in [
            "http://2130706433/",
            "http://127.1/",
            "http://[::ffff:127.0.0.1]/",
            "http://metadata.internal/",
            "http://user:password@example.org/",
            "file:///etc/passwd",
        ] {
            assert!(target(raw).is_err(), "must reject {raw}");
        }
        assert!(target("https://example.org/article").is_ok());
    }
    #[test]
    fn relative_redirects_must_pass_destination_validation_again() {
        let base = Url::parse("https://example.org/article").unwrap();
        assert!(target(base.join("/next").unwrap().as_str()).is_ok());
        assert!(target(
            base.join("//169.254.169.254/latest/meta-data")
                .unwrap()
                .as_str()
        )
        .is_err());
    }
    #[test]
    fn public_addresses_exclude_internal_metadata_and_transition_ranges() {
        for ip in [
            "127.0.0.1",
            "10.0.0.2",
            "169.254.169.254",
            "172.16.0.2",
            "192.168.1.1",
            "100.100.100.100",
            "0.0.0.0",
            "224.0.0.1",
            "192.0.2.1",
            "198.18.0.1",
            "::1",
            "::",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "64:ff9b::a00:1",
            "2002:7f00:1::",
            "2001:db8::1",
            "2001::1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "must reject {ip}");
        }
        for ip in ["93.184.216.34", "1.1.1.1", "2606:4700:4700::1111"] {
            assert!(public_ip(ip.parse().unwrap()), "must accept {ip}");
        }
    }
}
