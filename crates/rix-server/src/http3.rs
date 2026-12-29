//! HTTP/3 (QUIC) support built on `quinn` + `h3`.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use arc_swap::ArcSwap;
use http::Response;
use http_body_util::BodyExt;

use crate::http::body::full;
use crate::http::handler::{self, ReqInput};
use crate::runtime::HttpRuntime;

static CONN_SEQ: AtomicU64 = AtomicU64::new(1);

pub async fn serve(
    endpoint: quinn::Endpoint,
    shared: Arc<ArcSwap<HttpRuntime>>,
) -> anyhow::Result<()> {
    let local = endpoint.local_addr().ok();
    while let Some(incoming) = endpoint.accept().await {
        let shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let peer = incoming.remote_address();
            let Ok(conn) = incoming.await else {
                return;
            };
            let h3_conn = h3::server::Connection::new(h3_quinn::Connection::new(conn)).await;
            let Ok(mut h3_conn) = h3_conn else {
                return;
            };
            let local = local.unwrap_or(peer);
            let conn_id = CONN_SEQ.fetch_add(1, Ordering::Relaxed);
            let mut requests = 0u64;
            loop {
                match h3_conn.accept().await {
                    Ok(Some(resolver)) => {
                        requests += 1;
                        let shared = Arc::clone(&shared);
                        let n = requests;
                        tokio::spawn(async move {
                            handle_request(shared, resolver, peer, local, conn_id, n).await;
                        });
                    }
                    Ok(None) => break,
                    Err(_) => break,
                }
            }
        });
    }
    Ok(())
}

async fn handle_request(
    shared: Arc<ArcSwap<HttpRuntime>>,
    resolver: h3::server::RequestResolver<h3_quinn::Connection, bytes::Bytes>,
    peer: std::net::SocketAddr,
    local: std::net::SocketAddr,
    conn_id: u64,
    conn_requests: u64,
) {
    let Ok((req, mut stream)) = resolver.resolve_request().await else {
        return;
    };
    let rt = shared.load_full();
    let (parts, _) = req.into_parts();
    // Resolve the vhost/location up front so `client_max_body_size` from the
    // server and location blocks also applies to HTTP/3 bodies.
    let configured = body_limit(&rt, local, &parts);
    // HTTP/3 aggregates the body in memory (unlike the streaming h1/h2 path),
    // so `client_max_body_size 0` (unlimited) still gets a hard buffer cap.
    let limit = if configured == 0 {
        H3_BUFFER_LIMIT
    } else {
        configured
    };
    let input = ReqInput {
        method: parts.method,
        uri: parts.uri,
        version: http::Version::HTTP_3,
        headers: parts.headers,
        peer,
        local,
        scheme: "https",
        conn_id,
        conn_requests,
    };
    let mut body: Vec<u8> = Vec::new();
    let mut too_large = false;
    loop {
        match stream.recv_data().await {
            Ok(Some(chunk)) => {
                use bytes::Buf;
                let c = chunk.chunk();
                body.extend_from_slice(c);
                if body.len() as u64 > limit {
                    too_large = true;
                    break;
                }
            }
            Ok(None) => break,
            Err(_) => return,
        }
    }
    // A protocol-level 413 still runs through error_page, filters, plugins
    // and the access log like every other 413.
    let resp = if too_large {
        handler::handle_body_too_large(rt, input).await
    } else {
        handler::handle(rt, input, full(body), None).await
    };
    send_response(&mut stream, resp).await;
}

/// Upper bound for the in-memory HTTP/3 request body when
/// `client_max_body_size 0` (unlimited) is configured. h3 buffers the whole
/// body before dispatch, so an explicit unlimited setting must not translate
/// into unbounded memory use; h1/h2 keep streaming and are not affected.
const H3_BUFFER_LIMIT: u64 = 1 << 20;

/// `client_max_body_size` for this request. A matched location inherits server
/// (and http) settings at config time, so its value wins; otherwise the server
/// scope (matched when no location applies) or the http-level default is used.
/// `0` means unlimited.
fn body_limit(rt: &HttpRuntime, local: std::net::SocketAddr, parts: &http::request::Parts) -> u64 {
    let host = parts
        .headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default();
    let mut limit = rt.http.scope.client_max_body_size.unwrap_or(1 << 20);
    if let Some(server) = rt.router.select_server(local.port(), host) {
        if let Some(v) = rt
            .router
            .match_location(&server, parts.uri.path())
            .scope
            .client_max_body_size
        {
            limit = v;
        }
    }
    limit
}

async fn send_response<S, B>(
    stream: &mut h3::server::RequestStream<S, B>,
    resp: Response<crate::http::body::RixBody>,
) where
    S: h3::quic::SendStream<B> + h3::quic::RecvStream,
    B: bytes::Buf + From<bytes::Bytes>,
{
    let (parts, mut body) = resp.into_parts();
    let mut head = Response::new(());
    *head.status_mut() = parts.status;
    *head.headers_mut() = parts.headers;
    if stream.send_response(head).await.is_err() {
        return;
    }
    while let Some(frame) = body.frame().await {
        let Ok(frame) = frame else { break };
        if let Ok(data) = frame.into_data() {
            if stream.send_data(B::from(data)).await.is_err() {
                return;
            }
        }
    }
    let _ = stream.finish().await;
}
