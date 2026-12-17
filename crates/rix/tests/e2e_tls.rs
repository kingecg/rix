//! End-to-end tests for TLS + HTTP/2 and HTTP/3 (QUIC).

mod common;

use std::io::Cursor;
use std::sync::Arc;

use bytes::{Buf, Bytes};
use http_body_util::{BodyExt, Empty};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::pki_types::ServerName;
use tokio_rustls::TlsConnector;

use common::*;

const CERT: &str = include_str!("data/server.crt");
const KEY: &str = include_str!("data/server.key");

fn tls_config(port: u16, http3: bool) -> String {
    let quic = if http3 {
        format!("        listen 127.0.0.1:{port} quic;\n")
    } else {
        String::new()
    };
    format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 128; }}

http {{
    default_type text/plain;
    server {{
        listen 127.0.0.1:{port} ssl http2;
{quic}        server_name localhost;
        ssl_certificate certs/server.crt;
        ssl_certificate_key certs/server.key;

        location / {{
            return 200 "secure\n";
        }}
        location = /health {{
            return 200 "ok\n";
        }}
    }}
}}
"#
    )
}

#[allow(deprecated)]
fn root_store() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    let mut cursor = Cursor::new(CERT.as_bytes());
    for cert in rustls_pemfile::certs(&mut cursor) {
        roots.add(cert.unwrap()).unwrap();
    }
    roots
}

#[allow(deprecated)]
fn client_config(alpn: &[u8]) -> rustls::ClientConfig {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(root_store())
        .with_no_client_auth();
    config.alpn_protocols = vec![alpn.to_vec()];
    config
}

fn start(port: u16, http3: bool) -> Server {
    let files = [("certs/server.crt", CERT), ("certs/server.key", KEY)];
    Server::start(&files, &tls_config(port, http3), port)
}

#[test]
fn http2_over_tls() {
    let port = free_port();
    let _srv = start(port, false);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let connector = TlsConnector::from(Arc::new(client_config(b"h2")));
        let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .expect("connect");
        let dns = ServerName::try_from("localhost").unwrap();
        let tls = connector.connect(dns, tcp).await.expect("tls handshake");
        assert_eq!(
            tls.get_ref().1.alpn_protocol(),
            Some(&b"h2"[..]),
            "ALPN must negotiate h2"
        );

        let (mut send, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
                .await
                .expect("h2 handshake");
        tokio::spawn(async move {
            let _ = conn.await;
        });

        let req = http::Request::builder()
            .method("GET")
            .uri(format!("https://localhost:{port}/"))
            .body(Empty::<Bytes>::new())
            .unwrap();
        let resp = send.send_request(req).await.expect("h2 request");
        assert_eq!(resp.status(), 200);
        let body = resp.into_body().collect().await.unwrap().to_bytes();
        assert_eq!(&body[..], b"secure\n");
    });
}

#[allow(deprecated)]
fn client_config_versions(
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> rustls::ClientConfig {
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(versions)
        .unwrap()
        .with_root_certificates(root_store())
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    config
}

async fn negotiated_version(
    port: u16,
    config: rustls::ClientConfig,
) -> Result<rustls::ProtocolVersion, String> {
    let connector = TlsConnector::from(Arc::new(config));
    let tcp = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| e.to_string())?;
    let dns = ServerName::try_from("localhost").unwrap();
    let tls = connector.connect(dns, tcp).await.map_err(|e| e.to_string())?;
    tls.get_ref()
        .1
        .protocol_version()
        .ok_or_else(|| "no negotiated version".to_string())
}

#[test]
fn ssl_protocols_limits_tls_versions() {
    let port = free_port();
    // http-level ssl_protocols is inherited by the server.
    let conf = tls_config(port, false).replace(
        "    default_type text/plain;",
        "    default_type text/plain;\n    ssl_protocols TLSv1.3;",
    );
    assert!(conf.contains("ssl_protocols TLSv1.3;"));
    let files = [("certs/server.crt", CERT), ("certs/server.key", KEY)];
    let _srv = Server::start(&files, &conf, port);

    let default_port = free_port();
    let _default_srv = start(default_port, false);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let v = negotiated_version(port, client_config_versions(&[&rustls::version::TLS13]))
            .await
            .expect("TLS 1.3 must be accepted");
        assert_eq!(v, rustls::ProtocolVersion::TLSv1_3);

        let err = negotiated_version(port, client_config_versions(&[&rustls::version::TLS12]))
            .await
            .expect_err("TLS 1.2 must be refused when only TLSv1.3 is configured");
        assert!(!err.is_empty());

        // Without ssl_protocols the default still allows TLS 1.2.
        let v = negotiated_version(
            default_port,
            client_config_versions(&[&rustls::version::TLS12]),
        )
        .await
        .expect("TLS 1.2 must stay enabled by default");
        assert_eq!(v, rustls::ProtocolVersion::TLSv1_2);
    });
}

#[test]
fn http3_over_quic() {
    let port = free_port();
    let _srv = start(port, true);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    rt.block_on(async move {
        let crypto = quinn::crypto::rustls::QuicClientConfig::try_from(client_config(b"h3"))
            .expect("quic client config");
        let client_config = quinn::ClientConfig::new(Arc::new(crypto));
        let mut endpoint = quinn::Endpoint::client("0.0.0.0:0".parse().unwrap()).unwrap();
        endpoint.set_default_client_config(client_config);

        let addr = format!("127.0.0.1:{port}").parse().unwrap();
        let conn = endpoint.connect(addr, "localhost").expect("quic connect");
        let conn = tokio::time::timeout(std::time::Duration::from_secs(10), conn)
            .await
            .expect("quic connect timeout")
            .expect("quic handshake");

        let (mut driver, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
            .await
            .expect("h3 client");
        let drive = tokio::spawn(async move {
            let _ = driver.wait_idle().await;
        });

        let req = http::Request::builder()
            .method("GET")
            .uri(format!("https://localhost:{port}/"))
            .body(())
            .unwrap();
        let mut stream = send_request.send_request(req).await.expect("h3 request");
        stream.finish().await.expect("finish request");
        let resp = stream.recv_response().await.expect("h3 response");
        assert_eq!(resp.status(), 200);

        let mut body = Vec::new();
        while let Some(mut chunk) = stream.recv_data().await.expect("h3 body") {
            while chunk.has_remaining() {
                let piece = chunk.chunk().to_vec();
                body.extend_from_slice(&piece);
                let n = piece.len();
                chunk.advance(n);
            }
        }
        assert_eq!(&body[..], b"secure\n");
        drive.abort();
    });
}
