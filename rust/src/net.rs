use std::io::Read;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ureq::http::Response;
use ureq::tls::{TlsConfig, TlsProvider};
use ureq::Agent;

pub type HttpResponse = Response<ureq::Body>;

#[derive(Clone, Copy, Default)]
pub struct RequestOptions {
    pub timeout_global: Option<Duration>,
    pub stall: Option<Duration>,
    pub follow_redirects: bool,
    pub reject_https_downgrade: bool,
}

impl RequestOptions {
    pub fn total(d: Duration) -> Self {
        RequestOptions {
            timeout_global: Some(d),
            stall: None,
            follow_redirects: true,
            reject_https_downgrade: true,
        }
    }

    pub fn stalled(stall: Duration) -> Self {
        RequestOptions {
            timeout_global: None,
            stall: Some(stall),
            follow_redirects: true,
            reject_https_downgrade: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ParsedUrl {
    pub scheme: String,
    pub authority: String,
    pub host: String,
    pub port: Option<u16>,
    pub path: String,
    pub query: Option<String>,
}

impl ParsedUrl {
    pub fn host_port(&self) -> String {
        match self.port {
            Some(p) => format!("{}:{}", self.host, p),
            None => self.host.clone(),
        }
    }

    pub fn without_fragment_string(&self) -> String {
        let mut s = format!("{}://{}{}", self.scheme, self.authority, self.path);
        if let Some(q) = &self.query {
            s.push('?');
            s.push_str(q);
        }
        s
    }
}

fn valid_scheme(s: &str) -> bool {
    let b = s.as_bytes();
    if b.is_empty() || !b[0].is_ascii_alphabetic() {
        return false;
    }
    b.iter()
        .all(|&c| c.is_ascii_alphanumeric() || c == b'+' || c == b'-' || c == b'.')
}

fn validate_percent_escapes(s: &str) -> Result<(), String> {
    let b = s.as_bytes();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'%' {
            if i + 2 >= b.len() || !b[i + 1].is_ascii_hexdigit() || !b[i + 2].is_ascii_hexdigit() {
                return Err("invalid URL escape".to_string());
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    Ok(())
}

pub fn parse_url(raw: &str) -> Result<ParsedUrl, String> {
    if raw.is_empty() {
        return Err("empty URL".to_string());
    }
    if raw.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("invalid control character in URL".to_string());
    }
    validate_percent_escapes(raw)?;
    let colon = raw
        .find(':')
        .ok_or_else(|| "missing protocol scheme".to_string())?;
    let scheme_raw = &raw[..colon];
    if !valid_scheme(scheme_raw) {
        return Err(format!("invalid scheme \"{}\"", scheme_raw));
    }
    let scheme = scheme_raw.to_ascii_lowercase();
    let after_scheme = &raw[colon + 1..];
    if !after_scheme.starts_with("//") {
        return Err(format!("unsupported opaque URL \"{}\"", raw));
    }
    let rest = &after_scheme[2..];
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..auth_end];
    if authority.is_empty() {
        return Err("missing host".to_string());
    }
    let hostpart = match authority.rfind('@') {
        Some(idx) => &authority[idx + 1..],
        None => authority,
    };
    if hostpart.is_empty() {
        return Err("missing host".to_string());
    }
    let (host, port) = if let Some(stripped) = hostpart.strip_prefix('[') {
        let close = stripped
            .find(']')
            .ok_or_else(|| "missing ']' in host".to_string())?;
        let inner = &stripped[..close];
        if inner.is_empty() || !inner.contains(':') && !inner.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err("invalid IPv6 host".to_string());
        }
        let host = format!("[{}]", inner);
        let tail = &stripped[close + 1..];
        if tail.is_empty() {
            (host, None)
        } else if let Some(p) = tail.strip_prefix(':') {
            (host, Some(parse_port(p)?))
        } else {
            return Err("invalid characters after IPv6 host".to_string());
        }
    } else if let Some(idx) = hostpart.find(':') {
        let host = &hostpart[..idx];
        let port_str = &hostpart[idx + 1..];
        if host.contains(':') {
            return Err("invalid IPv6 host (missing brackets)".to_string());
        }
        (host.to_string(), Some(parse_port(port_str)?))
    } else {
        (hostpart.to_string(), None)
    };
    if host.is_empty() {
        return Err("missing host".to_string());
    }
    let bracketed = host.starts_with('[') && host.ends_with(']');
    if host.bytes().any(|b| {
        matches!(
            b,
            b'/' | b'\\' | b'@' | b'<' | b'>' | b'"' | b'{' | b'}' | b'|' | b'^' | b'`'
        ) || (!bracketed && (b == b'[' || b == b']'))
    }) {
        return Err("invalid character in host".to_string());
    }
    let after_auth = &rest[auth_end..];
    let before_frag = match after_auth.find('#') {
        Some(idx) => &after_auth[..idx],
        None => after_auth,
    };
    let (path_raw, query) = match before_frag.find('?') {
        Some(idx) => (
            &before_frag[..idx],
            Some(before_frag[idx + 1..].to_string()),
        ),
        None => (before_frag, None),
    };
    let path = if path_raw.is_empty() {
        "/".to_string()
    } else if !path_raw.starts_with('/') {
        return Err("invalid URL path".to_string());
    } else {
        path_raw.to_string()
    };
    Ok(ParsedUrl {
        scheme,
        authority: authority.to_string(),
        host,
        port,
        path,
        query,
    })
}

fn parse_port(s: &str) -> Result<u16, String> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid port".to_string());
    }
    let v: u32 = s.parse().map_err(|_| "invalid port".to_string())?;
    if v > 65535 {
        return Err("invalid port".to_string());
    }
    Ok(v as u16)
}

fn remove_dot_segments(path: &str) -> String {
    let mut stack: Vec<&str> = Vec::new();
    let segments = path.split('/');
    let mut trailing_slash = false;
    for seg in segments {
        if seg.is_empty() {
            trailing_slash = true;
            continue;
        }
        trailing_slash = seg == "." || seg == "..";
        match seg {
            "." => {}
            ".." => {
                stack.pop();
            }
            other => stack.push(other),
        }
    }
    let mut out = format!("/{}", stack.join("/"));
    if trailing_slash && !out.ends_with('/') {
        out.push('/');
    }
    out
}

pub fn resolve_url(base: &ParsedUrl, reference: &str) -> Result<String, String> {
    if reference.is_empty() {
        return Ok(base.without_fragment_string());
    }
    if reference.bytes().any(|b| b <= 0x20 || b == 0x7f) {
        return Err("invalid control character in redirect location".to_string());
    }
    validate_percent_escapes(reference)?;
    // Absolute URI with scheme.
    if let Some(colon) = reference.find(':') {
        if valid_scheme(&reference[..colon]) {
            let _ = parse_url(reference)?;
            return Ok(reference.to_string());
        }
    }
    if let Some(rest) = reference.strip_prefix("//") {
        return Ok(format!("{}://{}", base.scheme, rest));
    }
    let (before_frag, fragment) = match reference.find('#') {
        Some(idx) => (&reference[..idx], Some(&reference[idx + 1..])),
        None => (reference, None),
    };
    let (ref_path, ref_query) = match before_frag.find('?') {
        Some(idx) => (&before_frag[..idx], Some(&before_frag[idx + 1..])),
        None => (before_frag, None),
    };
    let (path, query): (String, Option<String>) = if ref_path.is_empty() {
        let q = match ref_query {
            Some(q) => Some(q.to_string()),
            None => base.query.clone(),
        };
        (base.path.clone(), q)
    } else if ref_path.starts_with('/') {
        (
            remove_dot_segments(ref_path),
            ref_query.map(|q| q.to_string()),
        )
    } else {
        let base_dir = match base.path.rfind('/') {
            Some(idx) => &base.path[..=idx],
            None => "/",
        };
        let merged = format!("{}{}", base_dir, ref_path);
        (
            remove_dot_segments(&merged),
            ref_query.map(|q| q.to_string()),
        )
    };
    let mut out = format!("{}://{}{}", base.scheme, base.authority, path);
    if let Some(q) = query {
        out.push('?');
        out.push_str(&q);
    }
    if let Some(f) = fragment {
        out.push('#');
        out.push_str(f);
    }
    Ok(out)
}

#[derive(Clone)]
pub struct HttpClient {
    agent: Agent,
}

impl HttpClient {
    #[allow(deprecated)]
    pub fn new() -> Self {
        let crypto = Arc::new(rustls::crypto::ring::default_provider());
        let tls = TlsConfig::builder()
            .provider(TlsProvider::Rustls)
            .unversioned_rustls_crypto_provider(crypto)
            .build();
        let config = Agent::config_builder()
            .user_agent("pacbolt/0.3")
            .http_status_as_error(false)
            .max_redirects(0)
            .max_idle_connections(64)
            .max_idle_connections_per_host(16)
            .max_idle_age(Duration::from_secs(30))
            .tls_config(tls)
            .build();
        HttpClient {
            agent: config.into(),
        }
    }

    fn get_once(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        opts: &RequestOptions,
    ) -> Result<HttpResponse, String> {
        let clean_url = match url.find('#') {
            Some(idx) => &url[..idx],
            None => url,
        };
        let mut builder = self.agent.get(clean_url);
        for (k, v) in headers {
            builder = builder.header(*k, *v);
        }
        let mut cb = builder.config();
        if let Some(t) = opts.timeout_global {
            cb = cb.timeout_global(Some(t));
        }
        if let Some(s) = opts.stall {
            cb = cb
                .timeout_connect(Some(s))
                .timeout_recv_response(Some(s))
                .timeout_per_read(Some(s));
        }
        cb.build().call().map_err(|e| e.to_string())
    }

    pub fn get(
        &self,
        url: &str,
        headers: &[(&str, &str)],
        opts: &RequestOptions,
    ) -> Result<HttpResponse, String> {
        if !opts.follow_redirects {
            return self.get_once(url, headers, opts);
        }
        let deadline = opts.timeout_global.map(|d| Instant::now() + d);
        let initial_parsed = parse_url(url).ok();
        let initial_scheme = initial_parsed.as_ref().map(|u| u.scheme.clone());
        let mut current = url.to_string();
        let mut hops = 0usize;
        loop {
            let mut hop_opts = *opts;
            if let Some(dl) = deadline {
                let now = Instant::now();
                if now >= dl {
                    return Err("timeout".to_string());
                }
                hop_opts.timeout_global = Some(dl - now);
            }
            let resp = self.get_once(&current, headers, &hop_opts)?;
            let status = resp.status().as_u16();
            if matches!(status, 301 | 302 | 303 | 307 | 308) {
                let location = resp
                    .headers()
                    .get("location")
                    .and_then(|v| v.to_str().ok())
                    .map(|s| s.to_string());
                if let Some(loc) = location {
                    if !loc.is_empty() {
                        let base = parse_url(&current)
                            .map_err(|e| format!("parse redirect base: {}", e))?;
                        let next = resolve_url(&base, &loc)
                            .map_err(|e| format!("resolve redirect location: {}", e))?;
                        if hops >= 4 {
                            return Err("stopped after 5 redirects".to_string());
                        }
                        if opts.reject_https_downgrade {
                            if let Some(ref init) = initial_scheme {
                                if init == "https" {
                                    let next_parsed = parse_url(&next)
                                        .map_err(|e| format!("resolve redirect location: {}", e))?;
                                    if next_parsed.scheme != "https" {
                                        return Err(format!(
                                            "refused HTTPS->{} redirect to {}",
                                            next_parsed.scheme,
                                            next_parsed.host_port()
                                        ));
                                    }
                                    if next_parsed.scheme != "https" {
                                        unreachable!();
                                    }
                                }
                            }
                        }
                        hops += 1;
                        current = next;
                        drop(resp);
                        continue;
                    }
                }
                return Ok(resp);
            }
            return Ok(resp);
        }
    }

    pub fn post_json(
        &self,
        url: &str,
        body: &[u8],
        timeout: Duration,
    ) -> Result<HttpResponse, String> {
        let parsed = parse_url(url)?;
        if parsed.scheme != "http" && parsed.scheme != "https" {
            return Err(format!("unsupported URL scheme \"{}\"", parsed.scheme));
        }
        let clean_url = parsed.without_fragment_string();
        self.agent
            .post(&clean_url)
            .header("Content-Type", "application/json")
            .config()
            .timeout_global(Some(timeout))
            .build()
            .send(body)
            .map_err(|e| e.to_string())
    }
}

impl Default for HttpClient {
    fn default() -> Self {
        Self::new()
    }
}

pub fn status_line(code: u16) -> String {
    match ureq::http::StatusCode::from_u16(code)
        .ok()
        .and_then(|s| s.canonical_reason())
    {
        Some(reason) => format!("{} {}", code, reason),
        None => format!("{}", code),
    }
}

pub fn status_u16(resp: &HttpResponse) -> u16 {
    resp.status().as_u16()
}

pub fn header_str(resp: &HttpResponse, name: &str) -> Option<String> {
    resp.headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
}

pub fn is_html_content_type(ct: &str) -> bool {
    ct.to_ascii_lowercase().contains("text/html")
}

pub fn read_limited<R: Read>(reader: &mut R, limit: u64) -> std::io::Result<(Vec<u8>, bool)> {
    let mut out = Vec::new();
    let mut buf = [0u8; 32 * 1024];
    let mut exceeded = false;
    loop {
        let remaining = limit.saturating_sub(out.len() as u64);
        if remaining == 0 {
            let mut probe = [0u8; 1];
            match reader.read(&mut probe) {
                Ok(0) => break,
                Ok(_) => {
                    exceeded = true;
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(e),
            }
        }
        let want = (remaining as usize).min(buf.len());
        match reader.read(&mut buf[..want]) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok((out, exceeded))
}

pub fn io_error_is_timeout(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
    ) || {
        let msg = err.to_string().to_ascii_lowercase();
        msg.contains("timed out") || msg.contains("timeout")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_parsing_and_validation() {
        let u = parse_url("https://Mirror.Example:8443/arch/?x=1#frag").unwrap();
        assert_eq!(u.scheme, "https");
        assert_eq!(u.host, "Mirror.Example");
        assert_eq!(u.port, Some(8443));
        assert_eq!(u.path, "/arch/");
        assert_eq!(u.query.as_deref(), Some("x=1"));
        assert_eq!(u.host_port(), "Mirror.Example:8443");
        assert_eq!(
            u.without_fragment_string(),
            "https://Mirror.Example:8443/arch/?x=1"
        );

        let v = parse_url("http://[::1]:8080/").unwrap();
        assert_eq!(v.host, "[::1]");
        assert_eq!(v.port, Some(8080));
        assert_eq!(parse_url("http://host").unwrap().path, "/");

        assert!(parse_url("").is_err());
        assert!(parse_url("https://").is_err());
        assert!(parse_url("http:///path").is_err());
        assert!(parse_url("http://host:99999/").is_err());
        assert!(parse_url("http://host:abc/").is_err());
        assert!(parse_url("http://[::1/").is_err());
        assert!(parse_url("http://host/\r\n").is_err());
        assert!(parse_url("http://host/%zz").is_err());
        assert!(parse_url("ftp://host/").is_ok());
        assert!(parse_url("file:///tmp/x").is_err());
    }

    #[test]
    fn url_relative_resolution() {
        let base = parse_url("https://example.com/a/b/c?old=1").unwrap();
        assert_eq!(
            resolve_url(&base, "d").unwrap(),
            "https://example.com/a/b/d"
        );
        assert_eq!(
            resolve_url(&base, "../x").unwrap(),
            "https://example.com/a/x"
        );
        assert_eq!(
            resolve_url(&base, "/root//x/./y/../z").unwrap(),
            "https://example.com/root/x/z"
        );
        assert_eq!(
            resolve_url(&base, "?q=2").unwrap(),
            "https://example.com/a/b/c?q=2"
        );
        assert_eq!(
            resolve_url(&base, "#frag").unwrap(),
            "https://example.com/a/b/c?old=1#frag"
        );
        assert_eq!(
            resolve_url(&base, "//other.example/y").unwrap(),
            "https://other.example/y"
        );
        assert_eq!(
            resolve_url(&base, "http://abs.example/z").unwrap(),
            "http://abs.example/z"
        );
        assert_eq!(
            resolve_url(&base, "dir/").unwrap(),
            "https://example.com/a/b/dir/"
        );
    }

    #[test]
    fn read_limited_and_url_more_edges() {
        let data = b"0123456789";
        let mut r: &[u8] = data;
        let (body, exceeded) = read_limited(&mut r, 5).unwrap();
        assert_eq!(body, b"01234");
        assert!(exceeded);
        let mut r: &[u8] = data;
        let (body, exceeded) = read_limited(&mut r, 10).unwrap();
        assert_eq!(body, data);
        assert!(!exceeded);
        let mut r: &[u8] = data;
        let (body, exceeded) = read_limited(&mut r, 20).unwrap();
        assert_eq!(body.len(), 10);
        assert!(!exceeded);

        let u = parse_url("http://user:pass@Host.Example/a%20b?x=%20").unwrap();
        assert_eq!(u.host, "Host.Example");
        assert_eq!(u.host_port(), "Host.Example");
        assert_eq!(u.path, "/a%20b");
        assert_eq!(u.query.as_deref(), Some("x=%20"));
        assert_eq!(
            resolve_url(&parse_url("https://e.example/a/b").unwrap(), "c/../d").unwrap(),
            "https://e.example/a/d"
        );
        assert_eq!(
            resolve_url(&parse_url("https://e.example/a/b").unwrap(), "").unwrap(),
            "https://e.example/a/b"
        );
        assert!(resolve_url(&parse_url("https://e.example/").unwrap(), "http://[::1").is_err());
        assert_eq!(status_line(404), "404 Not Found");
        assert_eq!(status_line(599), "599");
    }

    #[test]
    fn post_json_sends_method_content_type_and_body() {
        use std::io::Write;
        use std::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
            let mut buf = Vec::new();
            let mut tmp = [0u8; 1024];
            let mut content_len = 0usize;
            let mut header_end = None;
            loop {
                match stream.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        if header_end.is_none() {
                            if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                                header_end = Some(pos + 4);
                                let hdrs = String::from_utf8_lossy(&buf[..pos]);
                                for line in hdrs.lines() {
                                    if let Some(rest) =
                                        line.to_ascii_lowercase().strip_prefix("content-length:")
                                    {
                                        content_len = rest.trim().parse().unwrap_or(0);
                                    }
                                }
                            }
                        }
                        if let Some(he) = header_end {
                            if buf.len() >= he + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = stream.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            );
            String::from_utf8_lossy(&buf).into_owned()
        });

        let client = HttpClient::new();
        let payload = br#"{"hello":"otlp"}"#;
        let url = format!("http://{}/v1/traces#frag", addr);
        let resp = client
            .post_json(&url, payload, Duration::from_secs(3))
            .unwrap();
        assert_eq!(status_u16(&resp), 200);
        let raw_req = handle.join().unwrap();
        assert!(raw_req.starts_with("POST /v1/traces HTTP/1.1\r\n"));
        assert!(raw_req
            .to_ascii_lowercase()
            .contains("content-type: application/json"));
        assert!(raw_req.ends_with(r#"{"hello":"otlp"}"#));
        assert!(client
            .post_json(
                "ftp://example.com/v1/traces",
                payload,
                Duration::from_secs(1)
            )
            .is_err());
    }
}
