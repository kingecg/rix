//! HTTP connection drivers: HTTP/1.1, HTTP/2 and TLS ALPN negotiation.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use http::{Request, Response};
use http_body_util::BodyExt;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use tokio::net::TcpStream;
use tokio_rustls::TlsAcceptor;

use crate::http::body::{BoxError, RixBody};
#[cfg(target_os = "linux")]
use crate::http::fastpath;
use crate::http::handler::{self, ReqInput};
use crate::runtime::HttpRuntime;

pub struct ConnConfig {
    pub header_timeout: Duration,
    pub keepalive_requests: u64,
    pub http2_streams: u32,
}

#[derive(Clone)]
pub struct ConnInit {
    pub peer: SocketAddr,
    pub local: SocketAddr,
    pub conn_id: u64,
    pub scheme: &'static str,
    /// Cleartext listeners marked `http2` accept both HTTP/1.1 and prior-knowledge h2c.
    pub http2: bool,
    pub config: Arc<ConnConfig>,
}

pub async fn serve(
    stream: TcpStream,
    state: Arc<ArcSwap<HttpRuntime>>,
    init: ConnInit,
    tls: Option<TlsAcceptor>,
) {
    match tls {
        Some(acceptor) => {
            let handshake = tokio::time::timeout(Duration::from_secs(10), acceptor.accept(stream));
            let tls_stream = match handshake.await {
                Ok(Ok(s)) => s,
                _ => return,
            };
            let alpn = tls_stream
                .get_ref()
                .1
                .alpn_protocol()
                .map(|p| p.to_vec())
                .unwrap_or_default();
            let io = TokioIo::new(tls_stream);
            if alpn == b"h2" {
                serve_h2(io, state, init).await;
            } else {
                serve_h1(io, state, init).await;
            }
        }
        None => {
            // Cleartext: `listen ... http2` enables prior-knowledge h2c while
            // keeping HTTP/1.1 working on the same port (nginx only does h2
            // over TLS, so h2c is opt-in via the preface sniff below).
            if init.http2 && is_h2c_preface(&stream, init.config.header_timeout).await {
                serve_h2(TokioIo::new(stream), state, init).await;
                return;
            }
            // Plain HTTP/1.1 can bypass hyper: the fast path parses GET/HEAD
            // itself and hands static file ranges to sendfile(2).
            #[cfg(target_os = "linux")]
            {
                if fastpath::enabled() {
                    let io = fastpath::ConnIo::new(stream);
                    let io = match fastpath::try_serve(io, Arc::clone(&state), &init).await {
                        Ok(()) => return,
                        Err(io) => io,
                    };
                    serve_h1(io, state, init).await;
                } else {
                    serve_h1(TokioIo::new(stream), state, init).await;
                }
            }
            #[cfg(not(target_os = "linux"))]
            serve_h1(TokioIo::new(stream), state, init).await;
        }
    }
}

/// Peek at the start of a cleartext connection for the HTTP/2 connection
/// preface (`PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n`).
///
/// The preface may arrive split across TCP segments, so this loops until
/// enough bytes are visible or the header timeout expires; a mismatch fails
/// immediately so HTTP/1.1 clients (and idle connections that never send the
/// preface) fall through as before.
async fn is_h2c_preface(stream: &TcpStream, timeout: Duration) -> bool {
    const PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
    let deadline = tokio::time::Instant::now() + timeout;
    let mut buf = [0u8; 24];
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        match tokio::time::timeout(remaining, stream.peek(&mut buf)).await {
            Ok(Ok(n)) => {
                let n = n.min(PREFACE.len());
                if buf[..n] != PREFACE[..n] {
                    return false;
                }
                if n == PREFACE.len() {
                    return true;
                }
                // Partial prefix: wait for the rest without consuming bytes.
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
            _ => return false,
        }
    }
}

async fn serve_h1<I>(io: I, state: Arc<ArcSwap<HttpRuntime>>, init: ConnInit)
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let counter = Arc::new(AtomicU64::new(0));
    let svc_state = Arc::clone(&state);
    let svc_init = Arc::new(init);
    let header_timeout = svc_init.config.header_timeout;
    let base = Arc::clone(&svc_init);
    let service = service_fn(move |req: Request<Incoming>| {
        let state = Arc::clone(&svc_state);
        let init = Arc::clone(&base);
        let counter = Arc::clone(&counter);
        async move {
            let resp = dispatch(req, state, init, counter).await;
            Ok::<_, std::convert::Infallible>(resp)
        }
    });
    let mut builder = hyper::server::conn::http1::Builder::new();
    builder
        .keep_alive(true)
        .half_close(true)
        .timer(TokioTimer::new())
        .header_read_timeout(header_timeout);
    let conn = builder.serve_connection(io, service).with_upgrades();
    let _ = conn.await;
}

async fn serve_h2<I>(io: I, state: Arc<ArcSwap<HttpRuntime>>, init: ConnInit)
where
    I: hyper::rt::Read + hyper::rt::Write + Unpin + Send + 'static,
{
    let counter = Arc::new(AtomicU64::new(0));
    let svc_state = Arc::clone(&state);
    let svc_init = Arc::new(init);
    let streams = svc_init.config.http2_streams;
    let base = Arc::clone(&svc_init);
    let service = service_fn(move |req: Request<Incoming>| {
        let state = Arc::clone(&svc_state);
        let init = Arc::clone(&base);
        let counter = Arc::clone(&counter);
        async move {
            let resp = dispatch(req, state, init, counter).await;
            Ok::<_, std::convert::Infallible>(resp)
        }
    });
    let mut builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
    builder
        .timer(TokioTimer::new())
        .max_concurrent_streams(streams)
        .keep_alive_interval(Some(Duration::from_secs(30)));
    let conn = builder.serve_connection(io, service);
    let _ = conn.await;
}

async fn dispatch(
    mut req: Request<Incoming>,
    state: Arc<ArcSwap<HttpRuntime>>,
    init: Arc<ConnInit>,
    counter: Arc<AtomicU64>,
) -> Response<RixBody> {
    let on_upgrade = hyper::upgrade::on(&mut req);
    let n = counter.fetch_add(1, Ordering::Relaxed) + 1;
    let (parts, body) = req.into_parts();
    let version = parts.version;
    let body: RixBody = RixBody::erased(body.map_err(|e| Box::new(e) as BoxError));
    let rt = state.load_full();
    let input = ReqInput {
        method: parts.method,
        uri: parts.uri,
        version: parts.version,
        headers: parts.headers,
        peer: init.peer,
        local: init.local,
        scheme: init.scheme,
        conn_id: init.conn_id,
        conn_requests: n,
    };
    let mut resp = handler::handle(rt, input, body, Some(on_upgrade)).await;
    // `Connection` is a hop-by-hop header and forbidden in HTTP/2; there the
    // stream limit alone decides reuse.
    if version != http::Version::HTTP_2
        && init.config.keepalive_requests > 0
        && n >= init.config.keepalive_requests
    {
        resp.headers_mut().insert(
            http::header::CONNECTION,
            http::HeaderValue::from_static("close"),
        );
    }
    resp
}
