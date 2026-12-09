//! Corporate HTTP proxy resolution for both `ureq` batch calls and `tungstenite`
//! live WebSocket streams.
//!
//! Checks standard environment variables (`HTTPS_PROXY`, `HTTP_PROXY`,
//! `ALL_PROXY`, `NO_PROXY` — upper and lower case) and, on Linux when launched
//! from a desktop menu without shell env vars, falls back to GNOME's
//! `org.gnome.system.proxy` settings (both `manual` and `auto` `.pac` URLs).

use std::fmt;
use std::io::{ErrorKind, Read, Write};

use url::Url;

/// Maximum bytes read when parsing an HTTP `CONNECT` proxy response header.
const MAX_CONNECT_RESPONSE_BYTES: usize = 8 * 1024;

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct ResolvedProxy {
    pub(crate) host: String,
    pub(crate) port: u16,
    /// Pre-formatted `Basic <base64>` value when the proxy URL includes
    /// credentials. Never logged or printed in `Debug`.
    pub(crate) auth_header: Option<String>,
}

impl fmt::Debug for ResolvedProxy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedProxy")
            .field("host", &self.host)
            .field("port", &self.port)
            .field(
                "auth_header",
                &self.auth_header.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

/// Returns `true` if `host` is a loopback address that must never be proxied.
pub(crate) fn is_loopback_host(host: &str) -> bool {
    let trimmed = host.trim_matches(|c| c == '[' || c == ']');
    trimmed.eq_ignore_ascii_case("localhost")
        || trimmed
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Outcome of resolving a streaming proxy for a target URL.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum ProxyChoice {
    /// Target should be dialed directly (no proxy configured, loopback, or
    /// matched by `NO_PROXY`).
    Direct,
    /// Target must be tunneled via HTTP `CONNECT` through this proxy.
    Proxy(ResolvedProxy),
    /// A proxy is configured for this target, but uses a scheme (`https://`,
    /// `socks5://`, etc.) that the cleartext HTTP `CONNECT` tunnel does not
    /// support. Live streaming fails fast so batch upload (which supports
    /// `https://` proxies via `ureq`) can take over without bypassing egress
    /// policy.
    Unsupported(&'static str),
}

/// Resolves a cleartext HTTP `CONNECT` proxy for `target`, honoring `NO_PROXY`
/// and skipping loopback targets. Used by live WebSocket streaming.
pub(crate) fn resolve_for_url(target: &Url) -> ProxyChoice {
    if cfg!(test) {
        return ProxyChoice::Direct;
    }
    let Some(host) = target.host_str() else {
        return ProxyChoice::Direct;
    };
    if is_loopback_host(host) {
        return ProxyChoice::Direct;
    }
    let port = target.port_or_known_default().unwrap_or(443);
    if let Some(no_proxy) = env_var_ci("NO_PROXY")
        && host_matches_no_proxy(host, port, &no_proxy)
    {
        return ProxyChoice::Direct;
    }
    if let Some(raw) = env_proxy_for_scheme(target.scheme()) {
        return resolve_raw_proxy(&raw);
    }
    #[cfg(target_os = "linux")]
    if let Some(raw) = resolve_gnome_proxy(target) {
        return resolve_raw_proxy(&raw);
    }
    ProxyChoice::Direct
}

fn resolve_raw_proxy(raw: &str) -> ProxyChoice {
    match parse_proxy_url(raw) {
        Some(proxy) => ProxyChoice::Proxy(proxy),
        None => ProxyChoice::Unsupported(
            "Corporate proxy uses a scheme unsupported for live WebSocket tunneling.",
        ),
    }
}

/// The one proxy every `ureq` agent must use, built by Endu — never ureq's
/// env default, which has no loopback bypass and would send a loopback
/// base_url's key and audio to the corporate proxy in cleartext.
///
/// Proxy env vars win (first parseable of `ALL_PROXY`, `HTTPS_PROXY`,
/// `HTTP_PROXY`, case-insensitive, like ureq), always with loopback,
/// `NO_PROXY`, and GNOME `ignore-hosts` preserved as `no_proxy`. On Linux
/// without env vars (for example launched from GNOME Activities), GNOME
/// GSettings (`manual` or `.pac` `auto`) is the fallback. `None` means
/// explicitly direct.
pub(crate) fn ureq_proxy() -> Option<ureq::Proxy> {
    if cfg!(test) {
        return None;
    }
    if env_var_ci("NO_PROXY").is_some_and(|v| v.split(',').any(|e| e.trim() == "*")) {
        return None;
    }
    if has_any_proxy_env() {
        let values: Vec<Option<String>> = [
            "ALL_PROXY",
            "all_proxy",
            "HTTPS_PROXY",
            "https_proxy",
            "HTTP_PROXY",
            "http_proxy",
        ]
        .into_iter()
        .map(|name| std::env::var(name).ok())
        .collect();
        let env_no_proxy = env_var_ci("NO_PROXY");
        #[cfg(target_os = "linux")]
        let gnome_ignore = gsettings_get("org.gnome.system.proxy", "ignore-hosts");
        #[cfg(not(target_os = "linux"))]
        let gnome_ignore: Option<String> = None;
        return ureq_proxy_from_values(
            &values
                .iter()
                .map(|value| value.as_deref())
                .collect::<Vec<_>>(),
            env_no_proxy.as_deref(),
            gnome_ignore.as_deref(),
        );
    }
    #[cfg(target_os = "linux")]
    {
        let probe = Url::parse("https://api.openai.com/").ok()?;
        let raw = resolve_gnome_proxy(&probe)?;
        build_ureq_proxy(&raw)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// First parseable proxy value wins, mirroring ureq's env order.
pub(crate) fn ureq_proxy_from_values(
    values: &[Option<&str>],
    env_no_proxy: Option<&str>,
    gnome_ignore_hosts: Option<&str>,
) -> Option<ureq::Proxy> {
    values
        .iter()
        .flatten()
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .find_map(|raw| build_ureq_proxy_with_no_proxy(raw, env_no_proxy, gnome_ignore_hosts))
}

#[cfg(target_os = "linux")]
fn build_ureq_proxy(raw: &str) -> Option<ureq::Proxy> {
    let env_no_proxy = env_var_ci("NO_PROXY");
    let gnome_ignore = gsettings_get("org.gnome.system.proxy", "ignore-hosts");
    build_ureq_proxy_with_no_proxy(raw, env_no_proxy.as_deref(), gnome_ignore.as_deref())
}

fn build_ureq_proxy_with_no_proxy(
    raw: &str,
    env_no_proxy: Option<&str>,
    gnome_ignore_hosts: Option<&str>,
) -> Option<ureq::Proxy> {
    let trimmed = raw.trim();
    let normalized = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("http://{trimmed}")
    };
    let parsed = Url::parse(&normalized).ok()?;
    let protocol = match parsed.scheme() {
        "http" => ureq::ProxyProtocol::Http,
        "https" => ureq::ProxyProtocol::Https,
        "socks4" => ureq::ProxyProtocol::Socks4,
        "socks4a" => ureq::ProxyProtocol::Socks4A,
        "socks5" => ureq::ProxyProtocol::Socks5,
        "socks5h" => ureq::ProxyProtocol::Socks5h,
        _ => return None,
    };
    // Preserve brackets on IPv6 hosts (`[::1]`) and percent-encoding on credentials
    // because `ureq::ProxyBuilder::build()` re-assembles and parses an `http::Uri`.
    let host = parsed.host_str()?;
    let port = parsed.port_or_known_default().unwrap_or(8080);

    let mut builder = ureq::Proxy::builder(protocol).host(host).port(port);
    for loopback in ["localhost", "127.0.0.1", "::1", "[::1]"] {
        builder = builder.no_proxy(loopback);
    }
    if let Some(env_np) = env_no_proxy {
        for entry in env_np.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            builder = builder.no_proxy(entry);
        }
    }
    if let Some(ignore) = gnome_ignore_hosts {
        let normalized_ignore = ignore
            .trim()
            .trim_start_matches("@as ")
            .trim_matches(|c| c == '[' || c == ']')
            .replace('\'', "");
        for entry in normalized_ignore
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            builder = builder.no_proxy(entry);
        }
    }
    if !parsed.username().is_empty() {
        builder = builder.username(parsed.username());
    }
    if let Some(pass) = parsed.password() {
        builder = builder.password(pass);
    }
    builder.build().ok()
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

/// Parses a cleartext HTTP proxy string (`http://[user:pass@]host:port` or
/// `host:port`) into a [`ResolvedProxy`] for the `HTTP CONNECT` WebSocket
/// tunnel. Rejects `https://` and `socks5://` proxies so credentials are never
/// sent in cleartext to a TLS proxy.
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
    if parsed.scheme() != "http" {
        return None;
    }
    let host = parsed
        .host_str()?
        .trim_matches(|c| c == '[' || c == ']')
        .to_owned();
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

/// Evaluates standard `NO_PROXY` and GNOME `ignore-hosts` rules (`*`, exact
/// host, `.domain`, `*.domain`, `domain`, optional `:port`).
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
        let (pattern_host, pattern_port) = if let Some(rest) = entry.strip_prefix('[') {
            match rest.split_once(']') {
                Some((h, after)) => {
                    let p = after.strip_prefix(':').and_then(|s| s.parse::<u16>().ok());
                    (h, p)
                }
                None => (entry, None),
            }
        } else {
            match entry.rsplit_once(':') {
                Some((h, p)) if !h.contains(':') && p.parse::<u16>().is_ok() => {
                    (h, p.parse::<u16>().ok())
                }
                _ => (entry, None),
            }
        };
        if let Some(expected_port) = pattern_port
            && expected_port != port
        {
            continue;
        }
        let pattern = pattern_host
            .trim_matches(|c| c == '[' || c == ']')
            .trim_start_matches("*.")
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

/// Extracts the default `PROXY host:port` or `HTTPS host:port` directive from a
/// PAC (`proxy.pac`) script body, stripping JS `//` and `/* ... */` comments
/// outside string literals and preferring the last matching directive (which in
/// corporate PAC scripts is typically the default catch-all after intranet
/// branches).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_pac_proxy(pac_body: &str) -> Option<String> {
    let stripped = strip_js_comments(pac_body);
    let mut last_match = None;
    for line in stripped.lines() {
        for quote in ['"', '\''] {
            let mut rest = line;
            while let Some(start) = rest.find(quote) {
                let after = &rest[start + 1..];
                let Some(end) = after.find(quote) else {
                    break;
                };
                let literal = &after[..end];
                if let Some(proxy) = parse_pac_return_string(literal) {
                    last_match = Some(proxy);
                }
                rest = &after[end + 1..];
            }
        }
    }
    last_match
}

#[cfg(any(target_os = "linux", test))]
fn strip_js_comments(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    let mut in_quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = in_quote {
            if b == b'\\' && i + 1 < bytes.len() {
                out.push('\\');
                let escaped = input[i + 1..].chars().next().unwrap();
                out.push(escaped);
                i += 1 + escaped.len_utf8();
            } else {
                let ch = input[i..].chars().next().unwrap();
                out.push(ch);
                if b == q {
                    in_quote = None;
                }
                i += ch.len_utf8();
            }
            continue;
        }
        if b == b'"' || b == b'\'' {
            in_quote = Some(b);
            out.push(b as char);
            i += 1;
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if b == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < bytes.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                if bytes[i] == b'\n' {
                    out.push('\n');
                }
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            // Preserve valid UTF-8 characters cleanly.
            let ch = input[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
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
        let scheme = if kind.eq_ignore_ascii_case("PROXY") {
            Some("http")
        } else if kind.eq_ignore_ascii_case("HTTPS") {
            Some("https")
        } else if kind.eq_ignore_ascii_case("SOCKS") || kind.eq_ignore_ascii_case("SOCKS5") {
            Some("socks5")
        } else {
            None
        };
        if let Some(scheme) = scheme
            && addr.contains(':')
        {
            let candidate = format!("{scheme}://{addr}");
            if Url::parse(&candidate)
                .ok()
                .and_then(|u| u.host_str().map(|_| ()))
                .is_some()
            {
                return Some(candidate);
            }
        }
    }
    None
}

/// Establishes an HTTP `CONNECT` tunnel over `stream` to
/// `target_host:target_port`. Retries on `WouldBlock`/`Interrupted` so
/// `SocketIo`'s 1s `read_interval` does not abort slow corporate proxies before
/// `deadline` expires. Credentials in `auth_header` are never included in
/// errors or logs.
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
            Err(err) if matches!(err.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                continue;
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
    let first_line = response
        .split(|&b| b == b'\n')
        .next()
        .unwrap_or(&[])
        .strip_suffix(b"\r")
        .unwrap_or_else(|| response.split(|&b| b == b'\n').next().unwrap_or(&[]));
    if first_line.is_empty() {
        return Err("Empty proxy CONNECT response.");
    }
    let mut parts = first_line
        .split(|&b| b == b' ' || b == b'\t')
        .filter(|s| !s.is_empty());
    let version = parts.next().unwrap_or(&[]);
    let code = parts
        .next()
        .and_then(|s| std::str::from_utf8(s).ok())
        .and_then(|s| s.parse::<u16>().ok())
        .unwrap_or(0);
    if !version.starts_with(b"HTTP/1.") {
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
fn origin_key(target: &Url) -> Option<String> {
    let scheme = match target.scheme() {
        "wss" => "https",
        "ws" => "http",
        other => other,
    };
    let host = target.host_str()?;
    Some(match target.port() {
        Some(port) => format!("{scheme}://{host}:{port}/"),
        None => format!("{scheme}://{host}/"),
    })
}

#[cfg(target_os = "linux")]
fn resolve_gnome_proxy(target: &Url) -> Option<String> {
    use std::collections::HashMap;
    use std::sync::{LazyLock, Mutex};
    use std::time::{Duration, Instant};

    type GnomeProxyCache = Mutex<HashMap<String, (Instant, Option<String>)>>;
    const CACHE_TTL: Duration = Duration::from_secs(60);
    static GNOME_PROXY_CACHE: LazyLock<GnomeProxyCache> =
        LazyLock::new(|| Mutex::new(HashMap::new()));

    let origin = origin_key(target)?;
    let cached = {
        let guard = GNOME_PROXY_CACHE
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        guard
            .get(&origin)
            .filter(|(at, _)| at.elapsed() < CACHE_TTL)
            .map(|(_, val)| val.clone())
    };
    if let Some(result) = cached {
        return result;
    }
    let resolved = probe_gnome_proxy(target, &origin);
    let mut guard = GNOME_PROXY_CACHE
        .lock()
        .unwrap_or_else(|err| err.into_inner());
    if guard.len() >= 32 {
        guard.retain(|_, (at, _)| at.elapsed() < CACHE_TTL);
    }
    guard.insert(origin, (Instant::now(), resolved.clone()));
    resolved
}

#[cfg(target_os = "linux")]
fn probe_gnome_proxy(target: &Url, origin: &str) -> Option<String> {
    use std::time::Duration;

    // 1. If libproxy's `proxy` CLI is installed, pass only the origin (never
    //    query params such as vocabulary keyterms) so it evaluates GNOME
    //    GSettings and PAC JavaScript natively.
    if let Some(out) = run_helper("proxy", &[origin], Duration::from_secs(2)) {
        for token in out.split_whitespace() {
            if token.starts_with("direct://") {
                return None;
            }
            if (token.starts_with("http://")
                || token.starts_with("https://")
                || token.starts_with("socks://")
                || token.starts_with("socks4://")
                || token.starts_with("socks5://"))
                && Url::parse(token).is_ok()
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
    fn parses_proxy_urls_and_basic_auth_and_rejects_tls_or_socks() {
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
        assert!(!format!("{authed:?}").contains("YWxpY2U6c0BjcmV0"));

        let ipv6 = parse_proxy_url("http://[::1]:8080").unwrap();
        assert_eq!(ipv6.host, "::1");
        assert_eq!(ipv6.port, 8080);

        // Cleartext CONNECT must not send credentials to an https:// proxy.
        assert!(parse_proxy_url("https://gw.skyhigh.cloud:8443").is_none());
        assert!(parse_proxy_url("socks5://127.0.0.1:1080").is_none());
        assert!(parse_proxy_url("").is_none());
    }

    #[test]
    fn matches_no_proxy_rules_including_wildcards_and_ipv6() {
        let rules = "localhost, 127.0.0.1, *.corp.internal, [::1]:8080, api.example.com:8443";
        assert!(host_matches_no_proxy("localhost", 443, rules));
        assert!(host_matches_no_proxy("git.corp.internal", 443, rules));
        assert!(host_matches_no_proxy("corp.internal", 443, rules));
        assert!(!host_matches_no_proxy("evilcorp.internal", 443, rules));
        assert!(host_matches_no_proxy("::1", 8080, rules));
        assert!(!host_matches_no_proxy("::1", 443, rules));
        assert!(host_matches_no_proxy("api.example.com", 8443, rules));
        assert!(!host_matches_no_proxy("api.example.com", 443, rules));
        assert!(host_matches_no_proxy("anything.com", 443, "*"));
    }

    #[test]
    fn parses_corporate_and_skyhigh_pac_files() {
        let pac = r#"
// Example: return "PROXY commented.example:8080";
/* Block comment: "PROXY ignored.example:3128" */
function FindProxyForURL(url,host){
    if(shExpMatch(url,"http://intranet/*")) return "PROXY internal.corp:8080";
    return "PROXY gate.skyhigh.cloud:8080; DIRECT";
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
    fn resolve_raw_proxy_fails_closed_for_unsupported_schemes() {
        assert!(matches!(
            resolve_raw_proxy("http://proxy.corp:8080"),
            ProxyChoice::Proxy(_)
        ));
        assert!(matches!(
            resolve_raw_proxy("https://proxy.corp:8443"),
            ProxyChoice::Unsupported(_)
        ));
        assert!(matches!(
            resolve_raw_proxy("socks5://127.0.0.1:1080"),
            ProxyChoice::Unsupported(_)
        ));
    }

    #[test]
    fn connect_tunnel_retries_would_block_until_200_ok() {
        struct FlakyStream {
            written: Vec<u8>,
            response: Vec<u8>,
            pos: usize,
            yielded_would_block: bool,
        }
        impl Write for FlakyStream {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.written.extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl Read for FlakyStream {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                if !self.yielded_would_block {
                    self.yielded_would_block = true;
                    return Err(std::io::Error::from(ErrorKind::WouldBlock));
                }
                if self.pos >= self.response.len() {
                    return Ok(0);
                }
                buf[0] = self.response[self.pos];
                self.pos += 1;
                Ok(1)
            }
        }
        let mut stream = FlakyStream {
            written: Vec::new(),
            response: b"HTTP/1.1 200 Connection established\r\n\r\n".to_vec(),
            pos: 0,
            yielded_would_block: false,
        };
        assert!(http_connect_tunnel(&mut stream, "api.deepgram.com", 443, None).is_ok());
        assert!(stream.yielded_would_block);
        assert!(
            String::from_utf8_lossy(&stream.written)
                .starts_with("CONNECT api.deepgram.com:443 HTTP/1.1\r\n")
        );
    }

    #[test]
    fn validates_http_connect_status_lines() {
        assert!(parse_connect_status(b"HTTP/1.1 200 Connection established\r\n\r\n").is_ok());
        assert!(parse_connect_status(b"HTTP/1.0 200 OK\r\n\r\n").is_ok());
        // Non-UTF-8 (Latin-1) reason phrase or proxy header must still succeed on 200.
        assert!(
            parse_connect_status(b"HTTP/1.1 200 Conex\xe3o OK\r\nX-Note: \xff\r\n\r\n").is_ok()
        );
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

    #[test]
    fn ureq_proxy_builder_splits_no_proxy_and_handles_ipv6_and_credentials() {
        let proxy = build_ureq_proxy_with_no_proxy(
            "http://alice:p%23ss%3F@proxy.corp.local:8080",
            Some("intranet.corp, *.internal.local"),
            Some("['localhost', '127.0.0.0/8', '*.skyhigh.local']"),
        )
        .expect("proxy should build");

        let localhost: ureq::http::Uri = "http://localhost:8080/v1".parse().unwrap();
        let loopback_v4: ureq::http::Uri = "http://127.0.0.1:9999/v1".parse().unwrap();
        let loopback_v6: ureq::http::Uri = "http://[::1]:9999/v1".parse().unwrap();
        let env_bypass: ureq::http::Uri = "https://intranet.corp/api".parse().unwrap();
        let env_wildcard: ureq::http::Uri = "https://git.internal.local/api".parse().unwrap();
        let gnome_bypass: ureq::http::Uri = "https://gate.skyhigh.local/api".parse().unwrap();
        let remote: ureq::http::Uri = "https://api.openai.com/v1/audio".parse().unwrap();

        assert!(proxy.is_no_proxy(&localhost));
        assert!(proxy.is_no_proxy(&loopback_v4));
        assert!(proxy.is_no_proxy(&loopback_v6));
        assert!(proxy.is_no_proxy(&env_bypass));
        assert!(proxy.is_no_proxy(&env_wildcard));
        assert!(proxy.is_no_proxy(&gnome_bypass));
        assert!(!proxy.is_no_proxy(&remote));

        let ipv6_proxy = build_ureq_proxy_with_no_proxy("http://[::1]:8080", None, None);
        assert!(ipv6_proxy.is_some());
    }

    #[test]
    fn env_proxy_selection_keeps_loopback_direct_and_supports_socks() {
        let proxy = ureq_proxy_from_values(&[Some("proxy.corp.local:8080")], None, None)
            .expect("scheme-less env proxy builds");
        let loopback: ureq::http::Uri = "http://127.0.0.1:8080/api/v1".parse().unwrap();
        let remote: ureq::http::Uri = "https://api.openai.com/v1/audio".parse().unwrap();
        assert!(proxy.is_no_proxy(&loopback));
        assert!(!proxy.is_no_proxy(&remote));

        let socks = ureq_proxy_from_values(&[Some("socks5://proxy.corp.local:1080")], None, None)
            .expect("socks env proxy builds");
        assert!(socks.is_no_proxy(&loopback));

        assert!(ureq_proxy_from_values(&[None, Some("  ")], None, None).is_none());
        let first = ureq_proxy_from_values(
            &[
                Some("http://first.corp:8080"),
                Some("http://second.corp:8080"),
            ],
            None,
            None,
        )
        .expect("first parseable env proxy wins");
        assert_eq!(first.host(), "first.corp");
    }
}
