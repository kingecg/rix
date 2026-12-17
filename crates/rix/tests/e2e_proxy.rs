//! End-to-end tests for reverse proxying, load balancing, sticky sessions and
//! WebSocket tunnelling.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use common::*;

fn proxy_config(port: u16, backends: &[u16], ws_port: u16, sticky: bool) -> String {
    let servers = backends
        .iter()
        .map(|p| format!("        server 127.0.0.1:{p};"))
        .collect::<Vec<_>>()
        .join("\n");
    let sticky_line = if sticky {
        "        sticky cookie rix_sid path=/ httponly;"
    } else {
        ""
    };
    format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 128; }}

http {{
    map $http_upgrade $connection_upgrade {{
        default upgrade;
        ''      close;
    }}

    upstream pool {{
{servers}
{sticky_line}
    }}

    server {{
        listen 127.0.0.1:{port};

        location / {{
            proxy_pass http://pool/;
            proxy_set_header Host $host;
            proxy_set_header X-Real-IP $remote_addr;
            proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
            add_header X-Proxy-By rix always;
        }}

        location /ws {{
            proxy_pass http://127.0.0.1:{ws_port};
            proxy_read_timeout 30s;
            proxy_set_header Upgrade $http_upgrade;
            proxy_set_header Connection $connection_upgrade;
        }}
    }}
}}
"#
    )
}

#[test]
fn load_balances_across_backends() {
    let b1 = backend("b1");
    let b2 = backend("b2");
    let port = free_port();
    let ws = echo_tcp(true);
    let _srv = Server::start(
        &[],
        &proxy_config(port, &[b1.port, b2.port], ws, false),
        port,
    );

    let mut names = Vec::new();
    for _ in 0..6 {
        let r = get(port, "/api");
        assert_eq!(r.status, 200, "body: {}", r.text());
        assert_eq!(r.header("x-proxy-by"), Some("rix"));
        names.push(r.header("x-backend").unwrap_or("?").to_string());
    }
    assert!(b1.hits.load(std::sync::atomic::Ordering::Relaxed) > 0);
    assert!(b2.hits.load(std::sync::atomic::Ordering::Relaxed) > 0);
    assert!(names.iter().any(|n| n == "b1"));
    assert!(names.iter().any(|n| n == "b2"));
}

#[test]
fn sticky_cookie_pins_backend() {
    let b1 = backend("b1");
    let b2 = backend("b2");
    let port = free_port();
    let ws = echo_tcp(true);
    let _srv = Server::start(
        &[],
        &proxy_config(port, &[b1.port, b2.port], ws, true),
        port,
    );

    let first = get(port, "/api");
    assert_eq!(first.status, 200);
    let cookie = first
        .headers
        .iter()
        .find(|(k, v)| k == "set-cookie" && v.starts_with("rix_sid="))
        .map(|(_, v)| v.split(';').next().unwrap().to_string())
        .expect("sticky cookie");
    let pinned = first.header("x-backend").unwrap().to_string();

    for _ in 0..4 {
        let r = get_with(port, "/api", &[("Cookie", cookie.as_str())]);
        assert_eq!(r.header("x-backend"), Some(pinned.as_str()));
    }
}

#[test]
fn proxy_pass_inside_if_selects_the_upstream() {
    let default = backend("default");
    let special = backend("special");
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port};

        location /route/ {{
            if ($http_x_route = special) {{
                proxy_pass http://127.0.0.1:{special};
            }}
            proxy_pass http://127.0.0.1:{default};
        }}

        location /static/ {{
            root html;
            index index.html;
            if ($arg_debug = 1) {{
                proxy_pass http://127.0.0.1:{special};
            }}
        }}
    }}
}}
"#,
        special = special.port,
        default = default.port
    );
    let _srv = Server::start(&[("html/static/index.html", "static ok\n")], &conf, port);

    let r = get(port, "/route/api");
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert_eq!(r.header("x-backend"), Some("default"));

    let r = get_with(port, "/route/api", &[("X-Route", "special")]);
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert_eq!(r.header("x-backend"), Some("special"));

    // Without a matching condition the location serves its own content.
    let r = get(port, "/static/");
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert_eq!(r.text(), "static ok\n");

    let r = get(port, "/static/?debug=1");
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert_eq!(r.header("x-backend"), Some("special"));
}

#[test]
fn websocket_upgrade_is_tunnelled() {
    let b1 = backend("b1");
    let port = free_port();
    let ws = echo_tcp(true);
    let _srv = Server::start(&[], &proxy_config(port, &[b1.port], ws, false), port);

    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .write_all(
            b"GET /ws HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGVzdA==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .unwrap();

    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        let n = stream.read(&mut byte).expect("read handshake");
        assert_eq!(n, 1, "connection closed during handshake");
        head.push(byte[0]);
    }
    let head = String::from_utf8_lossy(&head).to_string();
    assert!(head.starts_with("HTTP/1.1 101"), "handshake: {head}");

    stream.write_all(b"ping").unwrap();
    let mut echoed = [0u8; 4];
    stream.read_exact(&mut echoed).unwrap();
    assert_eq!(&echoed, b"ping");
}
