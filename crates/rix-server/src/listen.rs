//! Listener planning and accept loops (TCP, TLS, QUIC).

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::net::TcpListener;

use crate::http::conn::{self, ConnConfig, ConnInit};
use crate::router::ServerRuntime;
use crate::runtime::HttpRuntime;

#[derive(Clone)]
struct Plan {
    addr: SocketAddr,
    ssl: bool,
    http2: bool,
    quic: bool,
    reuseport: bool,
    candidates: Vec<Arc<ServerRuntime>>,
}

fn plan(http: &HttpRuntime) -> Vec<Plan> {
    // Key: (addr, port, quic). TLS/HTTP2/reuseport are merged per address.
    let mut map: HashMap<(IpAddr, u16, bool), Plan> = HashMap::new();
    for srv in &http.servers {
        for l in &srv.conf.listens {
            let key = (l.addr, l.port, l.quic);
            let entry = map.entry(key).or_insert_with(|| Plan {
                addr: SocketAddr::new(l.addr, l.port),
                ssl: l.ssl,
                http2: l.http2,
                quic: l.quic,
                reuseport: l.reuseport,
                candidates: Vec::new(),
            });
            entry.ssl |= l.ssl;
            entry.http2 |= l.http2;
            entry.reuseport |= l.reuseport;
            if !entry.candidates.iter().any(|c| c.conf.id == srv.conf.id) {
                entry.candidates.push(Arc::clone(srv));
            }
        }
    }
    map.into_values().collect()
}

fn conn_config(http: &HttpRuntime) -> Arc<ConnConfig> {
    let s = &http.http.scope;
    Arc::new(ConnConfig {
        header_timeout: s
            .client_header_timeout
            .unwrap_or_else(|| Duration::from_secs(60)),
        keepalive_requests: s.keepalive_requests.unwrap_or(1000),
        http2_streams: http.http.http2_max_concurrent_streams,
        max_body: s.client_max_body_size.unwrap_or(1 << 20),
    })
}

fn bind_tcp(addr: SocketAddr, reuseport: bool) -> std::io::Result<TcpListener> {
    let domain = Domain::for_address(addr);
    let socket = Socket::new(domain, Type::STREAM, Some(Protocol::TCP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    if reuseport {
        socket.set_reuse_port(true)?;
    }
    socket.bind(&addr.into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    TcpListener::from_std(socket.into())
}

fn bind_udp(addr: SocketAddr, reuseport: bool) -> std::io::Result<std::net::UdpSocket> {
    let domain = Domain::for_address(addr);
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(unix)]
    if reuseport {
        socket.set_reuse_port(true)?;
    }
    socket.bind(&addr.into())?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

fn current_config(
    shared: &Arc<ArcSwap<HttpRuntime>>,
    fallback: Arc<ConnConfig>,
) -> Arc<ConnConfig> {
    let http = shared.load_full();
    let _ = &fallback;
    conn_config(&http)
}

pub async fn start(
    shared: Arc<ArcSwap<HttpRuntime>>,
    http: Arc<HttpRuntime>,
) -> anyhow::Result<Vec<tokio::task::JoinHandle<()>>> {
    let plans = plan(&http);
    if plans.is_empty() {
        anyhow::bail!("no listeners configured");
    }
    let conn_seq = Arc::new(AtomicU64::new(1));
    let mut handles = Vec::new();

    for p in plans {
        if p.quic {
            let tls_cfg = crate::tls::build_server_config(&p.candidates, &[b"h3"])?;
            let quic_cfg = crate::tls::build_quic_config(tls_cfg)?;
            let socket = bind_udp(p.addr, p.reuseport)?;
            let endpoint = quinn::Endpoint::new(
                quinn::EndpointConfig::default(),
                Some(quic_cfg),
                socket,
                Arc::new(quinn::TokioRuntime),
            )?;
            let shared = Arc::clone(&shared);
            handles.push(tokio::spawn(async move {
                if let Err(e) = crate::http3::serve(endpoint, shared).await {
                    eprintln!("rix: http3 listener {} failed: {e}", p.addr);
                }
            }));
            continue;
        }

        let listener = match bind_tcp(p.addr, p.reuseport) {
            Ok(l) => l,
            Err(e) => {
                http.error_log
                    .warn(&format!("cannot bind {}: {e} (listener skipped)", p.addr));
                continue;
            }
        };
        let acceptor = if p.ssl {
            let alpn: &[&[u8]] = if p.http2 {
                &[b"h2", b"http/1.1"]
            } else {
                &[b"http/1.1"]
            };
            let cfg = crate::tls::build_server_config(&p.candidates, alpn)?;
            Some(crate::tls::acceptor(cfg))
        } else {
            None
        };
        let scheme: &'static str = if p.ssl { "https" } else { "http" };
        let shared = Arc::clone(&shared);
        let seq = Arc::clone(&conn_seq);
        let fallback = conn_config(&http);
        let bind_addr = p.addr;
        let http2 = p.http2;
        handles.push(tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, peer)) => {
                        let local = stream.local_addr().unwrap_or(bind_addr);
                        let _ = stream.set_nodelay(true);
                        let id = seq.fetch_add(1, Ordering::Relaxed);
                        let cfg = current_config(&shared, Arc::clone(&fallback));
                        let init = ConnInit {
                            peer,
                            local,
                            conn_id: id,
                            scheme,
                            http2,
                            config: cfg,
                        };
                        let state = Arc::clone(&shared);
                        let acceptor = acceptor.clone();
                        tokio::spawn(async move {
                            conn::serve(stream, state, init, acceptor).await;
                        });
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                }
            }
        }));
    }
    Ok(handles)
}
