//! Request-scoped state and nginx variable resolution.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use http::header::HOST;
use http::{HeaderMap, HeaderValue, Method, Uri, Version};
use rix_core::config::HeaderOp;
use rix_core::vars::VarSource;

use crate::router::ServerRuntime;

#[derive(Debug, Clone)]
pub struct ShortResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
}

pub struct ReqState {
    pub server: Arc<ServerRuntime>,
    pub method: Method,
    pub uri: Uri,
    pub original_uri: String,
    pub version: Version,
    pub headers: HeaderMap,
    pub peer: SocketAddr,
    pub local: SocketAddr,
    pub scheme: &'static str,
    pub start: Instant,
    pub start_wall: SystemTime,
    pub status: u16,
    pub body_bytes_sent: u64,
    pub bytes_sent: u64,
    pub request_time: Option<Duration>,
    pub upstream_addr: String,
    pub upstream_status: String,
    pub upstream_response_time: String,
    pub upstream_connect_time: String,
    pub invalid_referer: bool,
    pub remote_user: String,
    pub if_headers: Vec<HeaderOp>,
    /// Set by `proxy_pass` inside a matching `if` block; takes precedence over
    /// the location's own `proxy_pass`.
    pub if_proxy_pass: Option<Arc<rix_core::config::ProxyPass>>,
    pub short: Option<ShortResponse>,
    pub request_id: String,
    pub conn_id: u64,
    pub conn_requests: u64,
    pub upstream_cache_status: String,
    pub map_values: std::collections::HashMap<String, String>,
}

impl ReqState {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        server: Arc<ServerRuntime>,
        method: Method,
        uri: Uri,
        version: Version,
        headers: HeaderMap,
        peer: SocketAddr,
        local: SocketAddr,
        scheme: &'static str,
        conn_id: u64,
        conn_requests: u64,
    ) -> Self {
        let original_uri = uri
            .path_and_query()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|| uri.path().to_string());
        let request_id = format!(
            "{:016x}",
            crate::lb::hash64(&format!("{peer}-{conn_id}-{conn_requests}-{}", uri.path()))
        );
        ReqState {
            server,
            method,
            uri,
            original_uri,
            version,
            headers,
            peer,
            local,
            scheme,
            start: Instant::now(),
            start_wall: SystemTime::now(),
            status: 0,
            body_bytes_sent: 0,
            bytes_sent: 0,
            request_time: None,
            upstream_addr: String::new(),
            upstream_status: String::new(),
            upstream_response_time: String::new(),
            upstream_connect_time: String::new(),
            invalid_referer: false,
            remote_user: String::new(),
            if_headers: Vec::new(),
            if_proxy_pass: None,
            short: None,
            request_id,
            conn_id,
            conn_requests,
            upstream_cache_status: String::new(),
            map_values: std::collections::HashMap::new(),
        }
    }

    pub fn path(&self) -> &str {
        self.uri.path()
    }

    pub fn host(&self) -> String {
        if let Some(h) = self.headers.get(HOST).and_then(|v| v.to_str().ok()) {
            return strip_port(h).to_ascii_lowercase();
        }
        match self.server.conf.names.first() {
            Some(rix_core::config::ServerName::Exact(n)) => n.clone(),
            _ => String::new(),
        }
    }

    pub fn query(&self) -> &str {
        self.uri.query().unwrap_or("")
    }

    pub fn header_str(&self, name: &str) -> Option<&str> {
        self.headers.get(name).and_then(|v| v.to_str().ok())
    }

    pub fn arg(&self, name: &str) -> Option<String> {
        let q = self.query();
        for pair in q.split('&') {
            let (k, v) = match pair.split_once('=') {
                Some((k, v)) => (k, v),
                None => (pair, ""),
            };
            if k == name {
                return Some(
                    percent_encoding::percent_decode_str(v)
                        .decode_utf8_lossy()
                        .to_string(),
                );
            }
        }
        None
    }

    pub fn cookie(&self, name: &str) -> Option<String> {
        let raw = self.header_str("cookie")?;
        for part in raw.split(';') {
            let part = part.trim();
            if let Some((k, v)) = part.split_once('=') {
                if k.trim() == name {
                    return Some(v.trim().to_string());
                }
            }
        }
        None
    }

    pub fn set_status(&mut self, status: u16) {
        self.status = status;
    }
}

pub fn strip_port(host: &str) -> String {
    let h = host.trim();
    if let Some(rest) = h.strip_prefix('[') {
        return rest.split(']').next().unwrap_or("").to_string();
    }
    h.split(':').next().unwrap_or("").to_string()
}

fn http_var_name(var: &str) -> Option<String> {
    let rest = var.strip_prefix("http_")?;
    Some(rest.replace('_', "-").to_ascii_lowercase())
}

impl VarSource for ReqState {
    fn var_get(&self, name: &str) -> Option<String> {
        if let Some(h) = http_var_name(name) {
            let values: Vec<String> = self
                .headers
                .get_all(h.as_str())
                .iter()
                .filter_map(|v| v.to_str().ok().map(str::to_string))
                .collect();
            return Some(values.join(", "));
        }
        if let Some(arg) = name.strip_prefix("arg_") {
            return Some(self.arg(arg).unwrap_or_default());
        }
        if let Some(c) = name.strip_prefix("cookie_") {
            return Some(self.cookie(c).unwrap_or_default());
        }
        let v = match name {
            "remote_addr" => self.peer.ip().to_string(),
            "binary_remote_addr" => self.peer.ip().to_string(),
            "remote_port" => self.peer.port().to_string(),
            "server_addr" => self.local.ip().to_string(),
            "server_port" => self.local.port().to_string(),
            "server_name" => self.server.conf.display_name.clone(),
            "host" => self.host(),
            "scheme" => self.scheme.to_string(),
            "request_method" => self.method.as_str().to_string(),
            "request_uri" => self.original_uri.clone(),
            "uri" | "document_uri" => self.path().to_string(),
            "args" | "query_string" => self.query().to_string(),
            "is_args" => {
                if self.query().is_empty() {
                    String::new()
                } else {
                    "?".to_string()
                }
            }
            "request" => format!(
                "{} {} {}",
                self.method,
                self.original_uri,
                match self.version {
                    Version::HTTP_10 => "HTTP/1.0",
                    Version::HTTP_11 => "HTTP/1.1",
                    Version::HTTP_2 => "HTTP/2.0",
                    Version::HTTP_3 => "HTTP/3.0",
                    _ => "HTTP/1.1",
                }
            ),
            "status" => {
                if self.status == 0 {
                    String::new()
                } else {
                    self.status.to_string()
                }
            }
            "body_bytes_sent" => self.body_bytes_sent.to_string(),
            "bytes_sent" => self.bytes_sent.to_string(),
            "request_length" => "0".to_string(),
            "request_time" => format!(
                "{:.3}",
                self.request_time
                    .unwrap_or_else(|| self.start.elapsed())
                    .as_secs_f64()
            ),
            "connection" => self.conn_id.to_string(),
            "connection_requests" => self.conn_requests.to_string(),
            "request_id" => self.request_id.clone(),
            "remote_user" => self.remote_user.clone(),
            "http_host" => self.host(),
            "upstream_addr" => self.upstream_addr.clone(),
            "upstream_status" => self.upstream_status.clone(),
            "upstream_response_time" => self.upstream_response_time.clone(),
            "upstream_connect_time" => self.upstream_connect_time.clone(),
            "upstream_cache_status" => self.upstream_cache_status.clone(),
            "proxy_add_x_forwarded_for" => {
                let existing = self
                    .header_str("x-forwarded-for")
                    .map(|s| s.to_string())
                    .unwrap_or_default();
                if existing.is_empty() {
                    self.peer.ip().to_string()
                } else {
                    format!("{existing}, {}", self.peer.ip())
                }
            }
            "proxy_host" => self.header_str("host").map(strip_port).unwrap_or_default(),
            "invalid_referer" => {
                if self.invalid_referer {
                    "1".to_string()
                } else {
                    String::new()
                }
            }
            "time_local" => rix_core::datetime::format_time_local(self.start_wall),
            "time_iso8601" => rix_core::datetime::format_time_iso8601(self.start_wall),
            "msec" => rix_core::datetime::msec(self.start_wall),
            "hostname" => hostname(),
            "https" => {
                if self.scheme == "https" {
                    "on".to_string()
                } else {
                    String::new()
                }
            }
            "pid" => std::process::id().to_string(),
            "connection_time" => format!("{:.3}", self.start.elapsed().as_secs_f64()),
            other => {
                if let Some(v) = self.map_values.get(other) {
                    return Some(v.clone());
                }
                // `$upstream_http_*` is not populated in v1.
                return None;
            }
        };
        Some(v)
    }
}

fn hostname() -> String {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

/// Replace all header values from a map (used by filters).
pub fn set_header(map: &mut HeaderMap, name: &str, value: &str) {
    if let (Ok(n), Ok(v)) = (
        http::header::HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        map.insert(n, v);
    }
}

pub fn append_header(map: &mut HeaderMap, name: &str, value: &str) {
    if let (Ok(n), Ok(v)) = (
        http::header::HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        map.append(n, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rix_core::config::*;

    fn state(uri: &str, headers: HeaderMap) -> ReqState {
        let conf = ServerConf {
            id: 0,
            listens: vec![],
            names: vec![ServerName::Exact("example.com".into())],
            ssl: None,
            ssl_protocols: vec![],
            scope: ScopeConf::default(),
            locations: vec![],
            plugin_directives: vec![],
            display_name: "example.com".into(),
        };
        let server = Arc::new(ServerRuntime {
            conf: Arc::new(conf),
            access_log: Arc::new(rix_log::AccessLogger::default()),
            locations: vec![],
            file_cache: None,
            acme: None,
        });
        ReqState::new(
            server,
            Method::GET,
            uri.parse().unwrap(),
            Version::HTTP_11,
            headers,
            "10.0.0.1:5555".parse().unwrap(),
            "127.0.0.1:80".parse().unwrap(),
            "http",
            1,
            1,
        )
    }

    #[test]
    fn variables() {
        let mut h = HeaderMap::new();
        h.insert(HOST, HeaderValue::from_static("example.com:8080"));
        h.insert("user-agent", HeaderValue::from_static("curl/8"));
        h.insert("cookie", HeaderValue::from_static("a=1; sid=xyz"));
        let s = state("/path/x?a=hello&b=2", h);
        assert_eq!(s.var_get("remote_addr"), Some("10.0.0.1".into()));
        assert_eq!(s.var_get("host"), Some("example.com".into()));
        assert_eq!(s.var_get("http_user_agent"), Some("curl/8".into()));
        assert_eq!(s.var_get("arg_a"), Some("hello".into()));
        assert_eq!(s.var_get("cookie_sid"), Some("xyz".into()));
        assert_eq!(s.var_get("uri"), Some("/path/x".into()));
        assert_eq!(s.var_get("request_uri"), Some("/path/x?a=hello&b=2".into()));
        assert_eq!(s.var_get("is_args"), Some("?".into()));
        assert_eq!(s.var_get("scheme"), Some("http".into()));
    }
}
