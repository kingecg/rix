//! Layer-4 proxying (`stream` blocks) for TCP and UDP.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use dashmap::DashMap;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;

use rix_core::config::{ListenConf, ProxyPass, StreamConf};
use rix_log::AccessLogger;

use crate::lb::{ActiveGuard, Upstream};

pub struct StreamServer {
    pub listen: ListenConf,
    pub pass: Arc<ProxyPass>,
    pub proxy_timeout: Duration,
    pub connect_timeout: Duration,
}

pub struct StreamRuntime {
    pub servers: Vec<Arc<StreamServer>>,
    pub upstreams: HashMap<String, Arc<Upstream>>,
    pub access_log: Arc<AccessLogger>,
}

pub fn build(conf: &StreamConf) -> anyhow::Result<Arc<StreamRuntime>> {
    let mut upstreams = HashMap::new();
    for (name, u) in &conf.upstreams {
        upstreams.insert(name.clone(), Arc::new(Upstream::new(Arc::clone(u))));
    }
    let access_log = if conf.access_log.is_empty() {
        Arc::new(AccessLogger::default())
    } else {
        Arc::new(AccessLogger::new(&conf.access_log, &conf.log_formats)?)
    };
    let servers = conf
        .servers
        .iter()
        .map(|s| {
            Arc::new(StreamServer {
                listen: s.listen.clone(),
                pass: Arc::new(s.proxy_pass.clone()),
                proxy_timeout: s.proxy_timeout,
                connect_timeout: s.connect_timeout,
            })
        })
        .collect();
    Ok(Arc::new(StreamRuntime {
        servers,
        upstreams,
        access_log,
    }))
}

fn pick(rt: &StreamRuntime, srv: &StreamServer) -> Option<Pick> {
    if let Some(name) = &srv.pass.upstream {
        if let Some(up) = rt.upstreams.get(name) {
            let idx = up.select("", &[])?;
            let addr = up.addr(idx)?;
            return Some(Pick {
                addr,
                guard: Some(ActiveGuard::new(Arc::clone(up), idx)),
            });
        }
    }
    srv.pass
        .addrs
        .first()
        .copied()
        .map(|addr| Pick { addr, guard: None })
}

/// Chosen upstream for one layer-4 session. The guard keeps the node counted by
/// `least_conn` until the session ends.
struct Pick {
    addr: std::net::SocketAddr,
    guard: Option<ActiveGuard>,
}

pub async fn run(rt: Arc<StreamRuntime>) -> anyhow::Result<Vec<tokio::task::JoinHandle<()>>> {
    let mut handles = Vec::new();
    for srv in &rt.servers {
        let addr = srv.listen.socket_addr();
        if srv.listen.udp {
            let sock = Arc::new(UdpSocket::bind(addr).await?);
            let rt = Arc::clone(&rt);
            let srv = Arc::clone(srv);
            handles.push(tokio::spawn(async move {
                if let Err(e) = serve_udp(rt, srv, sock).await {
                    eprintln!("xrix: stream udp {addr} failed: {e}");
                }
            }));
        } else {
            let listener = TcpListener::bind(addr).await?;
            let rt = Arc::clone(&rt);
            let srv = Arc::clone(srv);
            handles.push(tokio::spawn(async move {
                if let Err(e) = serve_tcp(rt, srv, listener).await {
                    eprintln!("xrix: stream tcp {addr} failed: {e}");
                }
            }));
        }
    }
    Ok(handles)
}

async fn serve_tcp(
    rt: Arc<StreamRuntime>,
    srv: Arc<StreamServer>,
    listener: TcpListener,
) -> anyhow::Result<()> {
    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(v) => v,
            Err(_) => {
                tokio::time::sleep(Duration::from_millis(20)).await;
                continue;
            }
        };
        let rt = Arc::clone(&rt);
        let srv = Arc::clone(&srv);
        tokio::spawn(async move {
            let Some(pick) = pick(&rt, &srv) else {
                return;
            };
            let addr = pick.addr;
            let _guard = pick.guard;
            let start = std::time::Instant::now();
            let Ok(Ok(mut upstream)) =
                tokio::time::timeout(srv.connect_timeout, TcpStream::connect(addr)).await
            else {
                rt.access_log.log(&StreamLog {
                    protocol: "TCP",
                    peer: peer.to_string(),
                    addr: addr.to_string(),
                    status: "502",
                    bytes_sent: 0,
                    bytes_received: 0,
                    session_time: start.elapsed(),
                });
                return;
            };
            let mut client = stream;
            let timeout = srv.proxy_timeout.max(Duration::from_secs(1));
            let (bytes_received, bytes_sent) = copy_idle(&mut client, &mut upstream, timeout).await;
            let _ = upstream.shutdown().await;
            rt.access_log.log(&StreamLog {
                protocol: "TCP",
                peer: peer.to_string(),
                addr: addr.to_string(),
                status: "200",
                bytes_sent,
                bytes_received,
                session_time: start.elapsed(),
            });
        });
    }
}

async fn serve_udp(
    rt: Arc<StreamRuntime>,
    srv: Arc<StreamServer>,
    sock: Arc<UdpSocket>,
) -> anyhow::Result<()> {
    let sessions: Arc<DashMap<std::net::SocketAddr, mpsc::Sender<Vec<u8>>>> =
        Arc::new(DashMap::new());
    let mut buf = vec![0u8; 65_535];
    loop {
        let (n, peer) = match sock.recv_from(&mut buf).await {
            Ok(v) => v,
            Err(_) => continue,
        };
        let data = buf[..n].to_vec();
        if let Some(tx) = sessions.get(&peer) {
            let _ = tx.try_send(data);
            continue;
        }
        let Some(pick) = pick(&rt, &srv) else {
            continue;
        };
        let addr = pick.addr;
        let guard = pick.guard;
        let upstream = match UdpSocket::bind(("0.0.0.0", 0)).await {
            Ok(s) => s,
            Err(_) => continue,
        };
        if upstream.connect(addr).await.is_err() {
            continue;
        }
        let (tx, mut rx) = mpsc::channel::<Vec<u8>>(256);
        sessions.insert(peer, tx);
        let initial_len = data.len() as u64;
        let _ = sessions
            .get(&peer)
            .map(|t| t.try_send(data).ok())
            .unwrap_or(None);
        let sock2 = Arc::clone(&sock);
        let sessions2 = Arc::clone(&sessions);
        let idle = srv.proxy_timeout.max(Duration::from_secs(5));
        let start = std::time::Instant::now();
        let log_rt = Arc::clone(&rt);
        tokio::spawn(async move {
            let _guard = guard;
            let mut up_buf = vec![0u8; 65_535];
            let mut bytes_received = initial_len;
            let mut bytes_sent = 0u64;
            loop {
                tokio::select! {
                    msg = rx.recv() => {
                        match msg {
                            Some(d) => {
                                bytes_received += d.len() as u64;
                                if upstream.send(&d).await.is_err() {
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    r = upstream.recv(&mut up_buf) => {
                        match r {
                            Ok(n) => {
                                bytes_sent += n as u64;
                                let _ = sock2.send_to(&up_buf[..n], peer).await;
                            }
                            Err(_) => break,
                        }
                    }
                    _ = tokio::time::sleep(idle) => break,
                }
            }
            sessions2.remove(&peer);
            log_rt.access_log.log(&StreamLog {
                protocol: "UDP",
                peer: peer.to_string(),
                addr: addr.to_string(),
                status: "200",
                bytes_sent,
                bytes_received,
                session_time: start.elapsed(),
            });
        });
    }
}

/// Bidirectional copy that closes the session after `idle` without traffic.
///
/// nginx's `proxy_timeout` is a per-read idle timeout, not a cap on the whole
/// connection, so long-lived but active sessions must not be cut. Both
/// directions are pumped independently so a blocked write on one side cannot
/// stall the other, and every read/write is bounded by `idle`. Byte counts are
/// returned even when a side fails, so the access log stays accurate.
async fn copy_idle(client: &mut TcpStream, upstream: &mut TcpStream, idle: Duration) -> (u64, u64) {
    let (client_rx, client_tx) = tokio::io::split(client);
    let (upstream_rx, upstream_tx) = tokio::io::split(upstream);
    let (from_client, from_upstream) = tokio::join!(
        pump(client_rx, upstream_tx, idle),
        pump(upstream_rx, client_tx, idle)
    );
    (from_client, from_upstream)
}

/// Move bytes one way until EOF, error or `idle` without progress.
async fn pump<R, W>(mut reader: R, mut writer: W, idle: Duration) -> u64
where
    R: tokio::io::AsyncRead + Unpin,
    W: tokio::io::AsyncWrite + Unpin,
{
    let mut sent = 0u64;
    let mut buf = vec![0u8; 16 * 1024];
    loop {
        let n = match tokio::time::timeout(idle, reader.read(&mut buf)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
            Ok(Ok(n)) => n,
        };
        match tokio::time::timeout(idle, writer.write_all(&buf[..n])).await {
            Ok(Ok(())) => sent += n as u64,
            Ok(Err(_)) | Err(_) => break,
        }
    }
    let _ = writer.shutdown().await;
    sent
}

struct StreamLog {
    protocol: &'static str,
    peer: String,
    addr: String,
    status: &'static str,
    bytes_sent: u64,
    bytes_received: u64,
    session_time: Duration,
}

impl rix_core::vars::VarSource for StreamLog {
    fn var_get(&self, name: &str) -> Option<String> {
        Some(match name {
            "remote_addr" => self.peer.clone(),
            "upstream_addr" => self.addr.clone(),
            "status" => self.status.to_string(),
            "protocol" => self.protocol.to_string(),
            "bytes_sent" => self.bytes_sent.to_string(),
            "bytes_received" => self.bytes_received.to_string(),
            "session_time" => format!("{:.3}", self.session_time.as_secs_f64()),
            "time_local" => rix_core::datetime::format_time_local(std::time::SystemTime::now()),
            "time_iso8601" => rix_core::datetime::format_time_iso8601(std::time::SystemTime::now()),
            "msec" => rix_core::datetime::msec(std::time::SystemTime::now()),
            "hostname" => String::new(),
            _ => return None,
        })
    }
}
