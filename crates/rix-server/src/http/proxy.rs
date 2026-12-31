//! Reverse proxy: upstream selection, connection pooling, header rewriting,
//! retries, sticky cookies and WebSocket tunnelling.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http::header::{CONNECTION, CONTENT_LENGTH, HOST, SET_COOKIE, TRANSFER_ENCODING, UPGRADE};
use http::{HeaderMap, HeaderValue, Request, Response, StatusCode, Uri, Version};
use http_body_util::BodyExt;
use hyper::upgrade::OnUpgrade;
use hyper_util::client::legacy::connect::Connection;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use rix_core::config::{LocationMatcher, LogLevel, NextUpstream, ProxyPass, ScopeConf};
use rix_core::vars::expand;

use super::body::{empty, error_page_body, BoxError, RixBody};
use super::request::ReqState;
use crate::lb::{ActiveGuard, Upstream};
use crate::runtime::HttpRuntime;

/// Connection-establishment probe for the current request.
///
/// `proxy_connect_timeout` and `$upstream_connect_time` need to observe the
/// connector, which hyper drives inside the request future, so the probe is
/// carried in task-local storage and read from [`UpstreamConnector::call`].
#[derive(Debug)]
struct ConnectProbe {
    timeout: Duration,
    elapsed: Mutex<Option<Duration>>,
}

impl ConnectProbe {
    fn new(timeout: Duration) -> Arc<Self> {
        Arc::new(ConnectProbe {
            timeout,
            elapsed: Mutex::new(None),
        })
    }

    fn record(&self, d: Duration) {
        if let Ok(mut slot) = self.elapsed.lock() {
            *slot = Some(d);
        }
    }

    fn take(&self) -> Option<Duration> {
        self.elapsed.lock().ok().and_then(|mut slot| slot.take())
    }
}

tokio::task_local! {
    static CONNECT_PROBE: Arc<ConnectProbe>;
}

/// Debug logging for the proxy path. Enabled with `error_log ... debug;`; the
/// level check happens before formatting so it is free when disabled.
macro_rules! proxy_debug {
    ($rt:expr, $($arg:tt)*) => {
        if $rt.error_log.enabled(LogLevel::Debug) {
            $rt.error_log.debug(&format!($($arg)*));
        }
    };
}

pub struct ProxyClient {
    pub client: Client<UpstreamConnector, RixBody>,
}

impl ProxyClient {
    #[allow(deprecated)]
    pub fn new() -> anyhow::Result<Arc<Self>> {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let config = rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
        let connector = UpstreamConnector {
            tls: TlsConnector::from(Arc::new(config)),
        };
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(60))
            .pool_max_idle_per_host(64)
            .build(connector);
        Ok(Arc::new(ProxyClient { client }))
    }
}

#[derive(Clone)]
pub struct UpstreamConnector {
    tls: TlsConnector,
}

pub enum MaybeTlsStream {
    Plain(TcpStream),
    /// Boxed: a TLS session is much larger than a plain socket, and every
    /// proxied connection stores one of these.
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for MaybeTlsStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            MaybeTlsStream::Plain(s) => Pin::new(s).poll_read(cx, buf),
            MaybeTlsStream::Tls(s) => Pin::new(&mut **s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MaybeTlsStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            MaybeTlsStream::Plain(s) => Pin::new(s).poll_write(cx, buf),
            MaybeTlsStream::Tls(s) => Pin::new(&mut **s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            MaybeTlsStream::Plain(s) => Pin::new(s).poll_flush(cx),
            MaybeTlsStream::Tls(s) => Pin::new(&mut **s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            MaybeTlsStream::Plain(s) => Pin::new(s).poll_shutdown(cx),
            MaybeTlsStream::Tls(s) => Pin::new(&mut **s).poll_shutdown(cx),
        }
    }
}

impl Connection for MaybeTlsStream {
    fn connected(&self) -> hyper_util::client::legacy::connect::Connected {
        hyper_util::client::legacy::connect::Connected::new()
    }
}

#[derive(Debug)]
pub struct ConnectError(String);

impl std::fmt::Display for ConnectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ConnectError {}

impl tower_service::Service<Uri> for UpstreamConnector {
    type Response = TokioIo<MaybeTlsStream>;
    type Error = ConnectError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, uri: Uri) -> Self::Future {
        let tls = self.tls.clone();
        Box::pin(async move {
            let probe = CONNECT_PROBE.try_with(Arc::clone).ok();
            let started = Instant::now();
            let connect = async move {
                let host = uri
                    .host()
                    .ok_or_else(|| ConnectError("missing host in upstream URI".into()))?
                    .to_string();
                let https = uri.scheme_str() == Some("https");
                let port = uri.port_u16().unwrap_or(if https { 443 } else { 80 });
                let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
                    .await
                    .map_err(|e| ConnectError(format!("resolve {host}:{port}: {e}")))?
                    .collect();
                let mut last_err = None;
                let mut tcp = None;
                for addr in addrs {
                    match TcpStream::connect(addr).await {
                        Ok(s) => {
                            tcp = Some(s);
                            break;
                        }
                        Err(e) => last_err = Some(e),
                    }
                }
                let tcp = tcp.ok_or_else(|| {
                    ConnectError(format!(
                        "connect {host}:{port}: {}",
                        last_err
                            .map(|e| e.to_string())
                            .unwrap_or_else(|| "no address".into())
                    ))
                })?;
                let _ = tcp.set_nodelay(true);
                if https {
                    let server_name = rustls::pki_types::ServerName::try_from(host.clone())
                        .map_err(|e| ConnectError(format!("invalid TLS SNI `{host}`: {e}")))?;
                    let stream = tls
                        .connect(server_name, tcp)
                        .await
                        .map_err(|e| ConnectError(format!("TLS handshake failed: {e}")))?;
                    Ok(TokioIo::new(MaybeTlsStream::Tls(Box::new(stream))))
                } else {
                    Ok(TokioIo::new(MaybeTlsStream::Plain(tcp)))
                }
            };
            let result = match probe.as_ref().map(|p| p.timeout) {
                Some(limit) => match tokio::time::timeout(limit, connect).await {
                    Ok(r) => r,
                    Err(_) => Err(ConnectError(format!("connect timeout after {limit:?}"))),
                },
                None => connect.await,
            };
            if result.is_ok() {
                if let Some(p) = &probe {
                    p.record(started.elapsed());
                }
            }
            result
        })
    }
}

enum SendError {
    Timeout,
    Other(String),
}

fn hop_by_hop(name: &str) -> bool {
    matches!(
        name,
        "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
    )
}

/// Expand a variable `proxy_pass` template for this request and resolve the
/// resulting target, either to a named upstream group or through the system
/// resolver (nginx would use its `resolver` directive here).
async fn resolve_dynamic(
    rt: &Arc<HttpRuntime>,
    req: &ReqState,
    pass: &ProxyPass,
) -> Result<ProxyPass, String> {
    let template = pass.dynamic.as_deref().unwrap_or_default();
    let url = expand(template, req);
    let (scheme, rest) = match url.split_once("://") {
        Some((s, r)) => (s, r),
        None => ("http", url.as_str()),
    };
    if scheme != "http" && scheme != "https" {
        return Err(format!("unsupported proxy_pass scheme `{scheme}`"));
    }
    let (authority, path) = match rest.find('/') {
        Some(i) => (&rest[..i], Some(rest[i..].to_string())),
        None => (rest, None),
    };
    if authority.is_empty() {
        return Err(format!("proxy_pass `{url}` has no upstream host"));
    }
    let default_port = if scheme == "https" { 443 } else { 80 };
    let (host, port) = if authority.starts_with('[') {
        // IPv6 literal: only `]:` introduces a port.
        match authority.split_once("]:") {
            Some((h, p)) => {
                let port = p
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port in proxy_pass `{url}`"))?;
                (format!("{h}]"), port)
            }
            None => (authority.to_string(), default_port),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((h, p)) => {
                let port = p
                    .parse::<u16>()
                    .map_err(|_| format!("invalid port in proxy_pass `{url}`"))?;
                (h.to_string(), port)
            }
            None => (authority.to_string(), default_port),
        }
    };
    if host.is_empty() {
        return Err(format!("proxy_pass `{url}` has no upstream host"));
    }
    let (upstream, addrs): (Option<String>, Vec<SocketAddr>) = if let Some(up) = rt.upstreams.get(&host) {
        let addrs = up.conf.nodes.iter().map(|n| n.addr).collect();
        (Some(host.clone()), addrs)
    } else {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|e| format!("cannot resolve `{host}`: {e}"))?
            .collect();
        (None, addrs)
    };
    if addrs.is_empty() {
        return Err(format!("proxy_pass `{url}` resolved to no address"));
    }
    proxy_debug!(
        rt,
        "proxy: dynamic target `{url}` -> scheme={scheme} host={host} port={port} upstream={} addrs={:?}",
        upstream.as_deref().unwrap_or("-"),
        addrs
    );
    Ok(ProxyPass {
        scheme: scheme.to_string(),
        host,
        port,
        uri: path,
        upstream,
        addrs,
        dynamic: pass.dynamic.clone(),
    })
}

fn upstream_path(
    req: &ReqState,
    pass: &ProxyPass,
    prefix: &str,
    matcher: &LocationMatcher,
) -> String {
    let path = req.uri.path();
    if pass.dynamic.is_some() {
        // A variable proxy_pass already carries the final request URI, so no
        // location-prefix replacement and no implicit query are applied.
        if let Some(u) = &pass.uri {
            return u.clone();
        }
        let mut out = path.to_string();
        if let Some(q) = req.uri.query() {
            out.push('?');
            out.push_str(q);
        }
        return out;
    }
    let mut out = match (&pass.uri, matcher) {
        (Some(_pu), LocationMatcher::Regex | LocationMatcher::RegexCi) => path.to_string(),
        (Some(pu), _) => {
            let rest = path.strip_prefix(prefix).unwrap_or(path);
            format!("{pu}{rest}")
        }
        (None, _) => path.to_string(),
    };
    if out.is_empty() {
        out.push('/');
    }
    if let Some(q) = req.uri.query() {
        out.push('?');
        out.push_str(q);
    }
    out
}

/// Authority used in the upstream URI for a direct `proxy_pass` target.
///
/// Keeping the configured host instead of a single pre-resolved address lets
/// `UpstreamConnector` fall back to the next resolved address when the first
/// one refuses the connection. Requests that carry a body (socket.io polling
/// POST, upgrade handshakes) cannot be replayed once handed to the client, so
/// the fallback has to happen while connecting.
fn host_authority(host: &str, port: u16) -> String {
    format!("{host}:{port}")
}

fn set_header(map: &mut HeaderMap, name: &str, value: &str) {
    if let (Ok(n), Ok(v)) = (
        http::header::HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        map.insert(n, v);
    }
}

fn remove_header(map: &mut HeaderMap, name: &str) {
    if let Ok(n) = http::header::HeaderName::from_bytes(name.as_bytes()) {
        map.remove(n);
    }
}

fn should_retry(conf: &[NextUpstream], status: u16, timeout: bool, error: bool) -> bool {
    for c in conf {
        match c {
            NextUpstream::Off => return false,
            NextUpstream::Timeout if timeout => return true,
            NextUpstream::Error if error => return true,
            NextUpstream::InvalidHeader if error => return true,
            NextUpstream::Http500 if status == 500 => return true,
            NextUpstream::Http502 if status == 502 => return true,
            NextUpstream::Http503 if status == 503 => return true,
            NextUpstream::Http504 if status == 504 => return true,
            NextUpstream::Http403 if status == 403 => return true,
            NextUpstream::Http404 if status == 404 => return true,
            _ => {}
        }
    }
    false
}

#[allow(clippy::too_many_arguments)]
pub async fn proxy(
    rt: &Arc<HttpRuntime>,
    req: &mut ReqState,
    body: RixBody,
    on_upgrade: Option<OnUpgrade>,
    pass: &Arc<ProxyPass>,
    scope: &ScopeConf,
    prefix: &str,
    matcher: &LocationMatcher,
) -> Response<RixBody> {
    proxy_debug!(
        rt,
        "proxy: start {} {} -> {}://{}:{} upstream={} dynamic={} upgrade={} set_headers={}",
        req.method,
        req.uri,
        pass.scheme,
        pass.host,
        pass.port,
        pass.upstream.as_deref().unwrap_or("-"),
        pass.dynamic.is_some(),
        req.header_str("upgrade").is_some(),
        scope.proxy.set_headers.len()
    );
    let resolved = if pass.dynamic.is_some() {
        match resolve_dynamic(rt, req, pass).await {
            Ok(p) => Some(p),
            Err(e) => {
                rt.error_log
                    .warn(&format!("dynamic proxy_pass failed: {e} (status 502)"));
                return error_page_body(502);
            }
        }
    } else {
        None
    };
    let pass: &ProxyPass = resolved.as_ref().unwrap_or_else(|| pass.as_ref());
    let upgrade_requested = req.header_str("upgrade").is_some();
    let had_body = req
        .header_str("content-length")
        .and_then(|v| v.parse::<u64>().ok())
        .map(|v| v > 0)
        .unwrap_or(false)
        || req.header_str("transfer-encoding").is_some();

    let upstream: Option<&Arc<Upstream>> = pass
        .upstream
        .as_ref()
        .and_then(|name| rt.upstreams.get(name));
    let sticky = upstream.and_then(|u| u.conf.sticky.as_ref());
    let sticky_token = sticky.and_then(|s| req.cookie(&s.cookie));
    let mut sticky_hit = false;

    let max_tries = if had_body {
        1
    } else {
        scope.proxy.next_upstream_tries.unwrap_or(3).max(1)
    };
    let read_timeout = scope
        .proxy
        .read_timeout
        .unwrap_or_else(|| Duration::from_secs(60));
    let connect_timeout = scope
        .proxy
        .connect_timeout
        .unwrap_or_else(|| Duration::from_secs(60));
    let retry_conf = scope
        .proxy
        .next_upstream
        .clone()
        .unwrap_or_else(|| vec![NextUpstream::Error, NextUpstream::Timeout]);

    let key = match upstream.map(|u| &u.conf.policy) {
        Some(rix_core::config::LbPolicy::IpHash) => req.peer.ip().to_string(),
        Some(rix_core::config::LbPolicy::Hash(tpl)) => expand(tpl, req),
        _ => String::new(),
    };

    let mut tried: Vec<usize> = Vec::new();
    let mut body = Some(body);
    let mut last_status: Option<u16> = None;
    let mut last_err: Option<SendError> = None;

    for attempt in 0..max_tries {
        let (addr, node_idx) = if let Some(up) = upstream {
            let preselected = sticky_token
                .as_deref()
                .and_then(|t| up.find_by_token(t))
                .filter(|i| up.is_node_alive(*i) && !tried.contains(i));
            let idx = match preselected {
                Some(i) => {
                    sticky_hit = true;
                    i
                }
                None => match up.select(&key, &tried) {
                    Some(i) => i,
                    None => break,
                },
            };
            tried.push(idx);
            match up.addr(idx) {
                Some(a) => (a, Some(idx)),
                None => break,
            }
        } else {
            match pass
                .addrs
                .get((attempt as usize).min(pass.addrs.len().saturating_sub(1)))
            {
                Some(a) => (*a, None),
                None => break,
            }
        };

        // Keep the node's active-connection count raised until this attempt's
        // response body is done, so `least_conn` reflects in-flight requests.
        let mut node_guard = match (node_idx, upstream) {
            (Some(i), Some(up)) => Some(ActiveGuard::new(Arc::clone(up), i)),
            _ => None,
        };

        // A direct `proxy_pass` host may resolve to several addresses (for
        // example `localhost` -> `[::1]` and `127.0.0.1`). Refer to it by name
        // so the connector can try them all; a request with a body gets only
        // one round through this loop, so per-address retries here cannot cover
        // the fallback.
        let target = if pass.upstream.is_none() && pass.addrs.len() > 1 {
            host_authority(&pass.host, pass.port)
        } else {
            addr.to_string()
        };
        let addr = target.as_str();

        let path = upstream_path(req, pass, prefix, matcher);
        proxy_debug!(
            rt,
            "proxy: attempt {}/{} addr={} node={:?} sticky={} path={}",
            attempt + 1,
            max_tries,
            addr,
            node_idx,
            sticky_hit,
            path
        );
        let uri_str = format!("{}://{}{}", pass.scheme, addr, path);
        let Ok(uri) = uri_str.parse::<Uri>() else {
            last_err = Some(SendError::Other(format!(
                "invalid upstream URI `{uri_str}`"
            )));
            continue;
        };

        let mut headers = HeaderMap::new();
        if scope.proxy.pass_request_headers.unwrap_or(true) {
            for (name, value) in req.headers.iter() {
                let n = name.as_str();
                if n == "host" {
                    continue;
                }
                if hop_by_hop(n) && !(upgrade_requested && (n == "connection" || n == "upgrade")) {
                    continue;
                }
                headers.append(name.clone(), value.clone());
            }
        }
        let mut xff_configured = false;
        for (name, value) in &scope.proxy.set_headers {
            let expanded = expand(value, req);
            remove_header(&mut headers, name);
            if name.eq_ignore_ascii_case("x-forwarded-for") {
                xff_configured = true;
            }
            if !expanded.is_empty() {
                set_header(&mut headers, name, &expanded);
            }
        }
        if !headers.contains_key(HOST) {
            let host = if pass.port == 80 || pass.port == 443 {
                pass.host.clone()
            } else {
                format!("{}:{}", pass.host, pass.port)
            };
            set_header(&mut headers, "host", &host);
        }
        if !headers.contains_key("x-real-ip") {
            set_header(&mut headers, "x-real-ip", &req.peer.ip().to_string());
        }
        if !xff_configured {
            if !headers.contains_key("x-forwarded-for") {
                set_header(&mut headers, "x-forwarded-for", &req.peer.ip().to_string());
            } else {
                let existing = headers
                    .get("x-forwarded-for")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("")
                    .to_string();
                set_header(
                    &mut headers,
                    "x-forwarded-for",
                    &format!("{existing}, {}", req.peer.ip()),
                );
            }
        }
        if !headers.contains_key("x-forwarded-proto") {
            set_header(&mut headers, "x-forwarded-proto", req.scheme);
        }
        if !upgrade_requested {
            remove_header(&mut headers, "connection");
        }
        if had_body {
            headers.remove(CONTENT_LENGTH);
            headers.remove(TRANSFER_ENCODING);
        }

        if rt.error_log.enabled(LogLevel::Debug) {
            let mut dump = String::new();
            for (name, value) in &headers {
                if !dump.is_empty() {
                    dump.push_str(", ");
                }
                dump.push_str(name.as_str());
                dump.push_str(": ");
                if is_sensitive_header(name.as_str()) {
                    dump.push_str("<redacted>");
                } else {
                    dump.push_str(value.to_str().unwrap_or("<binary>"));
                }
            }
            rt.error_log.debug(&format!(
                "proxy: upstream request {} {} headers=[{dump}]",
                req.method, uri_str
            ));
        }

        let mut builder = Request::builder()
            .method(req.method.clone())
            .uri(uri)
            .version(Version::HTTP_11);
        if let Some(h) = builder.headers_mut() {
            *h = headers;
        }
        let out = match builder.body(body.take().unwrap_or_else(empty)) {
            Ok(r) => r,
            Err(e) => {
                last_err = Some(SendError::Other(e.to_string()));
                continue;
            }
        };

        let started = Instant::now();
        // Time-box only the connection establishment with `proxy_connect_timeout`;
        // the overall request stays bounded by `proxy_read_timeout`.
        let probe = ConnectProbe::new(connect_timeout);
        let send = CONNECT_PROBE.scope(Arc::clone(&probe), rt.client.client.request(out));
        let result = match tokio::time::timeout(read_timeout, send).await {
            Ok(Ok(r)) => Ok(r),
            Ok(Err(e)) => {
                if crate::http::body::is_body_too_large(&e) {
                    return error_page_body(413);
                }
                Err(if e.is_connect() {
                    SendError::Other(format!("connect: {e}"))
                } else {
                    SendError::Other(e.to_string())
                })
            }
            Err(_) => Err(SendError::Timeout),
        };
        let connect_elapsed = probe.take();

        match result {
            Ok(mut resp) => {
                let status = resp.status().as_u16();
                let elapsed = started.elapsed().as_secs_f64();
                if let Some(idx) = node_idx {
                    if let Some(up) = upstream {
                        up.report_success(idx);
                    }
                }
                record_upstream(req, addr, status, elapsed, connect_elapsed);
                proxy_debug!(
                    rt,
                    "proxy: upstream {} responded status={} elapsed={:.3}s upgrade={}",
                    addr,
                    status,
                    elapsed,
                    upgrade_requested && status == 101
                );
                last_status = Some(status);

                if status >= 500
                    && should_retry(&retry_conf, status, false, false)
                    && attempt + 1 < max_tries
                    && !had_body
                {
                    proxy_debug!(
                        rt,
                        "proxy: retrying after status={} from {} (attempt {}/{})",
                        status,
                        addr,
                        attempt + 1,
                        max_tries
                    );
                    if let Some(idx) = node_idx {
                        if let Some(up) = upstream {
                            up.report_failure(idx);
                        }
                    }
                    continue;
                }

                // WebSocket / HTTP upgrade
                if upgrade_requested && status == 101 {
                    let upstream_upgrade = hyper::upgrade::on(&mut resp);
                    proxy_debug!(rt, "proxy: 101 from {addr}, starting client <-> upstream tunnel");
                    if let Some(client_upgrade) = on_upgrade {
                        let log_rt = Arc::clone(rt);
                        let tunnel_target = target.clone();
                        // The tunnel outlives the response, so the node stays
                        // counted as active until the connection closes.
                        let tunnel_guard = node_guard.take();
                        tokio::spawn(async move {
                            let _tunnel_guard = tunnel_guard;
                            match (client_upgrade.await, upstream_upgrade.await) {
                                (Ok(c), Ok(u)) => {
                                    let mut c = TokioIo::new(c);
                                    let mut u = TokioIo::new(u);
                                    match tokio::io::copy_bidirectional(&mut c, &mut u).await {
                                        Ok((c2u, u2c)) => log_rt.error_log.debug(&format!(
                                            "proxy: tunnel {tunnel_target} closed, client->upstream {c2u} bytes, upstream->client {u2c} bytes"
                                        )),
                                        Err(e) => log_rt.error_log.debug(&format!(
                                            "proxy: tunnel {tunnel_target} closed with error: {e}"
                                        )),
                                    }
                                }
                                (c_res, u_res) => {
                                    log_rt.error_log.debug(&format!(
                                        "proxy: upgrade failed for {tunnel_target}: client={} upstream={}",
                                        c_res.err().map(|e| e.to_string()).unwrap_or_else(|| "ok".into()),
                                        u_res.err().map(|e| e.to_string()).unwrap_or_else(|| "ok".into())
                                    ));
                                }
                            }
                        });
                    } else {
                        rt.error_log.debug(&format!(
                            "proxy: upstream {addr} sent 101 but the client request has no upgrade handle"
                        ));
                    }
                }

                let (parts, incoming) = resp.into_parts();
                let mut out_headers = parts.headers;
                for name in [
                    "connection",
                    "keep-alive",
                    "transfer-encoding",
                    "proxy-authenticate",
                    "proxy-authorization",
                ] {
                    out_headers.remove(name);
                }
                for h in &scope.proxy.hide_headers {
                    out_headers.remove(h.to_ascii_lowercase().as_str());
                }
                if status == 101 {
                    if let Ok(v) = HeaderValue::from_str("websocket") {
                        out_headers.insert(UPGRADE, v);
                    }
                    if let Ok(v) = HeaderValue::from_str("Upgrade") {
                        out_headers.insert(CONNECTION, v);
                    }
                }
                let body = if status == 101 {
                    empty()
                } else {
                    RixBody::erased(incoming.map_err(|e| Box::new(e) as BoxError))
                };
                let mut out = Response::new(body);
                *out.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
                *out.headers_mut() = out_headers;
                if let Some(guard) = node_guard.take() {
                    let body = std::mem::replace(out.body_mut(), empty());
                    *out.body_mut() = crate::http::body::with_guard(body, guard);
                }

                if let (Some(sticky_conf), Some(idx), false) = (sticky, node_idx, sticky_hit) {
                    if let Some(up) = upstream {
                        if let Some(token) = up.token(idx) {
                            let mut cookie = format!("{}={token}", sticky_conf.cookie);
                            if let Some(path) = &sticky_conf.path {
                                cookie.push_str("; Path=");
                                cookie.push_str(path);
                            }
                            if sticky_conf.httponly {
                                cookie.push_str("; HttpOnly");
                            }
                            if sticky_conf.secure {
                                cookie.push_str("; Secure");
                            }
                            if let Some(same) = &sticky_conf.samesite {
                                cookie.push_str("; SameSite=");
                                cookie.push_str(same);
                            }
                            if let Ok(v) = HeaderValue::from_str(&cookie) {
                                out.headers_mut().append(SET_COOKIE, v);
                            }
                        }
                    }
                }
                return out;
            }
            Err(e) => {
                // No connect duration recorded and the budget already spent
                // means the connection itself timed out -> 504 like nginx.
                let timeout = matches!(e, SendError::Timeout)
                    || (connect_elapsed.is_none() && started.elapsed() >= connect_timeout);
                if let Some(idx) = node_idx {
                    if let Some(up) = upstream {
                        up.report_failure(idx);
                    }
                }
                let msg = match &e {
                    SendError::Timeout => "upstream timed out".to_string(),
                    SendError::Other(m) => m.clone(),
                };
                record_upstream(
                    req,
                    addr,
                    0,
                    started.elapsed().as_secs_f64(),
                    connect_elapsed,
                );
                proxy_debug!(
                    rt,
                    "proxy: upstream {addr} attempt {}/{} failed: {msg} (will_retry={})",
                    attempt + 1,
                    max_tries,
                    attempt + 1 < max_tries
                        && should_retry(&retry_conf, 0, timeout, true)
                        && !had_body
                );
                last_err = Some(e);
                if attempt + 1 < max_tries
                    && should_retry(&retry_conf, 0, timeout, true)
                    && !had_body
                {
                    continue;
                }
                let status = if timeout { 504 } else { 502 };
                rt.error_log
                    .warn(&format!("upstream {addr} failed: {msg} (status {status})"));
                return error_page_body(status);
            }
        }
    }

    if let Some(status) = last_status {
        if status > 0 {
            return error_page_body(status);
        }
    }
    if let Some(e) = last_err {
        rt.error_log.warn(&format!(
            "no live upstream for `{}`: {}",
            pass.host,
            match e {
                SendError::Timeout => "timeout".to_string(),
                SendError::Other(m) => m,
            }
        ));
    }
    error_page_body(502)
}

fn record_upstream(
    req: &mut ReqState,
    target: &str,
    status: u16,
    elapsed: f64,
    connect: Option<Duration>,
) {
    if !req.upstream_addr.is_empty() {
        req.upstream_addr.push_str(", ");
        req.upstream_status.push_str(", ");
        req.upstream_response_time.push_str(", ");
        req.upstream_connect_time.push_str(", ");
    }
    req.upstream_addr.push_str(target);
    req.upstream_status.push_str(&status.to_string());
    req.upstream_response_time
        .push_str(&format!("{elapsed:.3}"));
    match connect {
        Some(d) => req
            .upstream_connect_time
            .push_str(&format!("{:.3}", d.as_secs_f64())),
        // Reused pooled connection or failed handshake: nginx logs "-".
        None => req.upstream_connect_time.push('-'),
    }
}

/// Headers whose values must not be written to the error log.
fn is_sensitive_header(name: &str) -> bool {
    matches!(
        name,
        "authorization"
            | "proxy-authorization"
            | "cookie"
            | "set-cookie"
            | "x-api-key"
            | "x-auth-token"
    )
}

#[cfg(test)]
mod tests {
    use super::is_sensitive_header;

    #[test]
    fn sensitive_headers_are_redacted() {
        assert!(is_sensitive_header("authorization"));
        assert!(is_sensitive_header("proxy-authorization"));
        assert!(is_sensitive_header("cookie"));
        assert!(is_sensitive_header("set-cookie"));
        assert!(!is_sensitive_header("accept"));
        assert!(!is_sensitive_header("x-forwarded-for"));
    }
}
