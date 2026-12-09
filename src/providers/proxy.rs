//! Corporate HTTP proxy resolution for both `ureq` batch calls and `tungstenite`
//! live WebSocket streams.
//!
//! Checks standard environment variables (`HTTPS_PROXY`, `HTTP_PROXY`,
//! `ALL_PROXY`, `NO_PROXY` — upper and lower case) and, on Linux when launched
//! from a desktop menu without shell env vars, falls back to GNOME's
//! `org.gnome.system.proxy` settings (both `manual` and `auto` `.pac` URLs).

use std::io::{Read, Write};

use url::Url;

/// Maximum bytes read when parsing an HTTP `CONNECT` proxy response header.
const MAX_CONNECT_RESPONSE_BYTES: usize = 8 * 1024;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ResolvedProxy {
    pub(crate) host: String,
    pub(crate) port: u16,
    /// Pre-formatted `Basic <base64>` value when the proxy URL includes
    /// credentials. Never logged.
    pub(crate) auth_header: Option<String>,
}

/// Returns `true` if `host` is a loopback address that must never be proxied.
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim_matches(|c| c == '[' || c == ']');
    trimmed.eq_ignore_ascii_case("localhost")
        || trimmed
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Resolves an HTTP/HTTPS proxy for `target`, honoring `NO_PROXY` and skipping
/// loopback targets. Used by live WebSocket streaming (`HTTP CONNECT`).
pub(crate) fn resolve_for_url(target: &Url) -> Option<ResolvedProxy> {
    if cfg!(test) {
        return None;
    }
    let host = target.host_str()?;
    if is_loopback_host(host) {
        return None;
    }
    let port = target.port_or_known_default().unwrap_or(443);
    if let Some(no_proxy) = env_var_ci("NO_PROXY")
        && host_matches_no_proxy(host, port, &no_proxy)
    {
        return None;
    }
    if let Some(raw) = env_proxy_for_scheme(target.scheme()) {
        return parse_proxy_url(&raw);
    }
    #[cfg(target_os = "linux")]
    if let Some(raw) = resolve_gnome_proxy(target) {
        return parse_proxy_url(&raw);
    }
    None
}

/// On Linux, when no proxy environment variables are set (for example when Endu
/// is launched from GNOME Activities rather than a shell), returns a `ureq`
/// proxy resolved from GNOME GSettings (`manual` or `.pac` `auto`).
///
/// When proxy env vars *are* set, returns `None` so `ureq`'s built-in env proxy
/// (including `NO_PROXY` matching) stays active.
pub(crate) fn ureq_fallback_proxy() -> Option<ureq::Proxy> {
    if cfg!(test) || has_any_proxy_env() {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let probe = Url::parse("https://api.openai.com/").ok()?;
        let raw = resolve_gnome_proxy(&probe)?;
        ureq::Proxy::new(&raw).ok()
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

fn has_any_proxy_env() -> bool {
    ["HTTPS_PROXY", "HTTP_PROXY", "ALL_PROXY"]
        .into_iter()
        .any(|name| env_var_ci(name).is_some())
}

fn env_var_ci(upper: &str) -> Option<String> {
    let lower = upper.to_ascii_lowercase();
    std::env::var(upper)
        .ok()
        .or_else(|| std::env::var(lower).ok())
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

fn env_proxy_for_scheme(scheme: &str) -> Option<String> {
    let candidates: &[&str] = match scheme {
        "https" | "wss" => &["HTTPS_PROXY", "ALL_PROXY", "HTTP_PROXY"],
        _ => &["HTTP_PROXY", "ALL_PROXY"],
    };
    candidates.iter().find_map(|name| env_var_ci(name))
}

/// Parses a proxy string (`http://[user:pass@]host:port` or `host:port`) into a
/// [`ResolvedProxy`]. Rejects non-HTTP proxy schemes (e.g. `socks5://`) for the
/// HTTP `CONNECT` tunnel.
pub(crate) fn parse_proxy_url(raw: &str) -> Option<ResolvedProxy> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = Url::parse(&normalized).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?.to_owned();
    let port = parsed.port_or_known_default().unwrap_or(8080);
    let auth_header = if !parsed.username().is_empty() || parsed.password().is_some() {
        let user = percent_decode(parsed.username());
        let pass = percent_decode(parsed.password().unwrap_or(""));
        let encoded = encode_base64(format!("{user}:{pass}").as_bytes());
        Some(format!("Basic {encoded}"))
    } else {
        None
    };
    Some(ResolvedProxy {
        host,
        port,
        auth_header,
    })
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Evaluates standard `NO_PROXY` rules (`*`, exact host, `.domain`, `domain`,
/// optional `:port`).
pub(crate) fn host_matches_no_proxy(host: &str, port: u16, no_proxy: &str) -> bool {
    let host = host
        .trim_matches(|c| c == '[' || c == ']')
        .to_ascii_lowercase();
    for entry in no_proxy.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        if entry == "*" {
            return true;
        }
        let (pattern_host, pattern_port) = match entry.rsplit_once(':') {
            Some((h, p)) if !h.contains(':') && p.parse::<u16>().is_ok() => {
                (h, p.parse::<u16>().ok())
            }
            _ => (entry, None),
        };
        if let Some(expected_port) = pattern_port
            && expected_port != port
        {
            continue;
        }
        let pattern = pattern_host
            .trim_matches(|c| c == '[' || c == ']')
            .trim_start_matches('.')
            .to_ascii_lowercase();
        if pattern.is_empty() {
            continue;
        }
        if host == pattern || host.ends_with(&format!(".{pattern}")) {
            return true;
        }
    }
    false
}

/// Extracts the first `PROXY host:port` or `HTTPS host:port` directive from a
/// PAC (`proxy.pac`) script body.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_pac_proxy(pac_body: &str) -> Option<String> {
    for line in pac_body.lines() {
        let code = line.split("//").next().unwrap_or("");
        for quote in ['"', '\''] {
            let mut rest = code;
            while let Some(start) = rest.find(quote) {
                let after = &rest[start + 1..];
                let Some(end) = after.find(quote) else {
                    break;
                };
                let literal = &after[..end];
                if let Some(proxy) = parse_pac_return_string(literal) {
                    return Some(proxy);
                }
                rest = &after[end + 1..];
            }
        }
    }
    None
}

#[cfg(any(target_os = "linux", test))]
fn parse_pac_return_string(value: &str) -> Option<String> {
    for directive in value.split(';') {
        let mut parts = directive.split_whitespace();
        let Some(kind) = parts.next() else {
            continue;
        };
        let Some(addr) = parts.next() else {
            continue;
        };
        if parts.next().is_some() {
            continue;
        }
        if (kind.eq_ignore_ascii_case("PROXY") || kind.eq_ignore_ascii_case("HTTPS"))
            && addr.contains(':')
        {
            let scheme = if kind.eq_ignore_ascii_case("HTTPS") {
                "https"
            } else {
                "http"
            };
            let candidate = format!("{scheme}://{addr}");
            if parse_proxy_url(&candidate).is_some() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Establishes an HTTP `CONNECT` tunnel over `stream` to `target_host:target_port`.
/// Credentials in `auth_header` are never included in errors or logs.
pub(crate) fn http_connect_tunnel<S: Read + Write>(
    stream: &mut S,
    target_host: &str,
    target_port: u16,
    auth_header: Option<&str>,
) -> Result<(), &'static str> {
    let authority = if target_host.contains(':') && !target_host.starts_with('[') {
        format!("[{target_host}]:{target_port}")
    } else {
        format!("{target_host}:{target_port}")
    };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = auth_header {
        req.push_str("Proxy-Authorization: ");
        req.push_str(auth);
        req.push_str("\r\n");
    }
    req.push_str("\r\n");
    stream
        .write_all(req.as_bytes())
        .and_then(|_| stream.flush())
        .map_err(|_| "Could not send HTTP CONNECT to proxy.")?;

    let mut response = Vec::with_capacity(256);
    let mut byte = [0u8; 1];
    while response.len() < MAX_CONNECT_RESPONSE_BYTES {
        match stream.read(&mut byte) {
            Ok(0) => return Err("Proxy closed connection during HTTP CONNECT."),
            Ok(_) => {
                response.push(byte[0]);
                if response.ends_with(b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => return Err("Could not read HTTP CONNECT response from proxy."),
        }
    }
    if !response.ends_with(b"\r\n\r\n") {
        return Err("Proxy HTTP CONNECT response headers were too large.");
    }
    parse_connect_status(&response)
}

pub(crate) fn parse_connect_status(response: &[u8]) -> Result<(), &'static str> {
    let text = std::str::from_utf8(response).map_err(|_| "Invalid proxy CONNECT response.")?;
    let status_line = text.lines().next().ok_or("Empty proxy CONNECT response.")?;
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    let code = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !version.starts_with("HTTP/1.") {
        return Err("Unexpected proxy HTTP CONNECT response.");
    }
    if (200..300).contains(&code) {
        Ok(())
    } else if code == 407 {
        Err("Corporate proxy requires authentication (HTTP 407).")
    } else {
        Err("Corporate proxy rejected WebSocket tunnel (HTTP CONNECT).")
    }
}

#[cfg(target_os = "linux")]
fn resolve_gnome_proxy(target: &Url) -> Option<String> {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    const CACHE_TTL: Duration = Duration::from_secs(60);
    static GNOME_PROXY_CACHE: Mutex<Option<(Instant, Option<String>)>> = Mutex::new(None);

    let cached = {
        let guard = GNOME_PROXY_CACHE.lock().ok()?;
        guard
            .as_ref()
            .filter(|(at, _)| at.elapsed() < CACHE_TTL)
            .map(|(_, val)| val.clone())
    };
    if let Some(result) = cached {
        return result;
    }
    let resolved = probe_gnome_proxy(target);
    if let Ok(mut guard) = GNOME_PROXY_CACHE.lock() {
        *guard = Some((Instant::now(), resolved.clone()));
    }
    resolved
}

#[cfg(target_os = "linux")]
fn probe_gnome_proxy(target: &Url) -> Option<String> {
    use std::time::Duration;

    // 1. If libproxy's `proxy` CLI is installed, it evaluates GNOME GSettings
    //    and PAC JavaScript natively.
    let probe_url = match target.scheme() {
        "wss" => target.as_str().replacen("wss://", "https://", 1),
        "ws" => target.as_str().replacen("ws://", "http://", 1),
        _ => target.as_str().to_owned(),
    };
    if let Some(out) = run_helper("proxy", &[&probe_url], Duration::from_secs(2)) {
        for token in out.split_whitespace() {
            if token.starts_with("direct://") {
                return None;
            }
            if (token.starts_with("http://") || token.starts_with("https://"))
                && parse_proxy_url(token).is_some()
            {
                return Some(token.to_owned());
            }
        }
    }

    // 2. Query GNOME GSettings (`org.gnome.system.proxy`).
    let mode = gsettings_get("org.gnome.system.proxy", "mode")?;
    let mode = mode.trim_matches('\'');
    match mode {
        "manual" => {
            if let Some(ignore) = gsettings_get("org.gnome.system.proxy", "ignore-hosts")
                && let Some(host) = target.host_str()
            {
                let port = target.port_or_known_default().unwrap_or(443);
                let normalized = ignore
                    .trim_start_matches("@as ")
                    .trim_matches(|c| c == '[' || c == ']')
                    .replace('\'', "");
                if host_matches_no_proxy(host, port, &normalized) {
                    return None;
                }
            }
            for sub in ["https", "http"] {
                let schema = format!("org.gnome.system.proxy.{sub}");
                let host = gsettings_get(&schema, "host")
                    .map(|s| s.trim_matches('\'').trim().to_owned())
                    .unwrap_or_default();
                let port = gsettings_get(&schema, "port")
                    .and_then(|s| s.trim().parse::<u16>().ok())
                    .unwrap_or(0);
                if !host.is_empty() && port > 0 {
                    return Some(format!("http://{host}:{port}"));
                }
            }
            None
        }
        "auto" => {
            let pac_url = gsettings_get("org.gnome.system.proxy", "autoconfig-url")?
                .trim_matches('\'')
                .trim()
                .to_owned();
            if pac_url.is_empty() {
                return None;
            }
            fetch_and_parse_pac(&pac_url)
        }
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn gsettings_get(schema: &str, key: &str) -> Option<String> {
    run_helper(
        "gsettings",
        &["get", schema, key],
        std::time::Duration::from_millis(1500),
    )
}

#[cfg(target_os = "linux")]
fn run_helper(program: &str, args: &[&str], timeout: std::time::Duration) -> Option<String> {
    let output = crate::platform::util::run_output(program, args, None, timeout)?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

#[cfg(target_os = "linux")]
fn fetch_and_parse_pac(pac_url: &str) -> Option<String> {
    use std::time::Duration;

    let parsed = Url::parse(pac_url).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let agent = ureq::Agent::new_with_config(
        ureq::Agent::config_builder()
            .http_status_as_error(false)
            .max_redirects(2)
            .timeout_connect(Some(Duration::from_secs(2)))
            .timeout_global(Some(Duration::from_secs(3)))
            .proxy(None)
            .tls_config(super::http_pool::tls_config())
            .build(),
    );
    let mut response = agent.get(pac_url).call().ok()?;
    if response.status().as_u16() >= 400 {
        return None;
    }
    let body = response
        .body_mut()
        .with_config()
        .limit(256 * 1024)
        .read_to_string()
        .ok()?;
    parse_pac_proxy(&body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proxy_urls_and_basic_auth() {
        let simple = parse_proxy_url("proxy.corp.local:8080").unwrap();
        assert_eq!(simple.host, "proxy.corp.local");
        assert_eq!(simple.port, 8080);
        assert!(simple.auth_header.is_none());

        let authed = parse_proxy_url("http://alice:s%40cret@gw.skyhigh.cloud:9090").unwrap();
        assert_eq!(authed.host, "gw.skyhigh.cloud");
        assert_eq!(authed.port, 9090);
        assert_eq!(
            authed.auth_header.as_deref(),
            Some("Basic YWxpY2U6c0BjcmV0")
        );

        assert!(parse_proxy_url("socks5://127.0.0.1:1080").is_none());
        assert!(parse_proxy_url("").is_none());
    }

    #[test]
    fn matches_no_proxy_rules() {
        let rules = "localhost, 127.0.0.1, .corp.internal, api.example.com:8443";
        assert!(host_matches_no_proxy("localhost", 443, rules));
        assert!(host_matches_no_proxy("git.corp.internal", 443, rules));
        assert!(host_matches_no_proxy("corp.internal", 443, rules));
        assert!(!host_matches_no_proxy("evilcorp.internal", 443, rules));
        assert!(host_matches_no_proxy("api.example.com", 8443, rules));
        assert!(!host_matches_no_proxy("api.example.com", 443, rules));
        assert!(host_matches_no_proxy("anything.com", 443, "*"));
    }

    #[test]
    fn parses_corporate_and_skyhigh_pac_files() {
        let pac = r#"
            function FindProxyForURL(url, host) {
                if (isPlainHostName(host)) return "DIRECT";
                // Skyhigh Web Gateway
                return "PROXY gate.skyhigh.cloud:8080; PROXY backup.corp:8080; DIRECT";
            }
        "#;
        assert_eq!(
            parse_pac_proxy(pac).as_deref(),
            Some("http://gate.skyhigh.cloud:8080")
        );
        assert_eq!(
            parse_pac_proxy("function FindProxyForURL() { return 'DIRECT'; }"),
            None
        );
    }

    #[test]
    fn validates_http_connect_status_lines() {
        assert!(parse_connect_status(b"HTTP/1.1 200 Connection established\r\n\r\n").is_ok());
        assert!(parse_connect_status(b"HTTP/1.0 200 OK\r\n\r\n").is_ok());
        assert!(
            parse_connect_status(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").is_err()
        );
        assert!(parse_connect_status(b"HTTP/1.1 403 Forbidden\r\n\r\n").is_err());
    }

    #[test]
    fn detects_loopback_hosts() {
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("127.0.0.1"));
        assert!(is_loopback_host("[::1]"));
        assert!(!is_loopback_host("api.openai.com"));
    }
}
