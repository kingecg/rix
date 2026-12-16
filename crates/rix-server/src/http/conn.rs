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
use crate::http::handler::{self, ReqInput};
use crate::runtime::HttpRuntime;

pub struct ConnConfig {
    pub header_timeout: Duration,
    pub keepalive_requests: u64,
    pub http2_streams: u32,
    pub max_body: u64,
}

#[derive(Clone)]
pub struct ConnInit {
    pub peer: SocketAddr,
    pub local: SocketAddr,
    pub conn_id: u64,
    pub scheme: &'static str,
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
            serve_h1(TokioIo::new(stream), state, init).await;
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
    let body: RixBody = body.map_err(|e| Box::new(e) as BoxError).boxed();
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
    if init.config.keepalive_requests > 0 && n >= init.config.keepalive_requests {
        resp.headers_mut().insert(
            http::header::CONNECTION,
            http::HeaderValue::from_static("close"),
        );
    }
    resp
}
