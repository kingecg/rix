//! End-to-end tests for layer-4 proxying and dynamic module loading.

mod common;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, UdpSocket};
use std::path::PathBuf;
use std::time::Duration;

use common::*;

fn stream_config(port: u16, echo: u16, uport: u16, uecho: u16) -> String {
    format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 128; }}

stream {{
    log_format basic '$remote_addr $protocol $status $bytes_sent $bytes_received $upstream_addr';
    access_log logs/stream.log basic;

    server {{
        listen 127.0.0.1:{port};
        proxy_pass 127.0.0.1:{echo};
        proxy_timeout 10s;
    }}

    server {{
        listen 127.0.0.1:{uport} udp;
        proxy_pass 127.0.0.1:{uecho};
        proxy_timeout 5s;
    }}
}}
"#
    )
}

#[test]
fn stream_tcp_and_udp_proxying() {
    let echo = echo_tcp(false);
    let uecho = echo_udp();
    let port = free_port();
    let uport = free_port();
    let srv = Server::start(&[], &stream_config(port, echo, uport, uecho), port);

    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    tcp.write_all(b"tcp-hello").unwrap();
    let mut buf = [0u8; 16];
    let n = tcp.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"tcp-hello");
    drop(tcp);

    let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    sock.send_to(b"udp-hello", ("127.0.0.1", uport)).unwrap();
    let mut buf = [0u8; 64];
    let (n, _) = sock.recv_from(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"udp-hello");

    wait_until(
        || {
            let log = srv.log("logs/stream.log");
            log.contains("TCP 200") && log.contains("UDP 200")
        },
        "stream access log",
    );
}

fn plugin_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.parent()?;
    let path = dir.join("librix_mod_hello.so");
    path.exists().then_some(path)
}

#[test]
fn dynamic_module_hooks() {
    let Some(plugin) = plugin_path() else {
        eprintln!("skipping dynamic module test: librix_mod_hello.so not built");
        return;
    };
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
load_module {};

events {{ worker_connections 128; }}

http {{
    default_type text/plain;
    rix_module hello greeting=hi;

    server {{
        listen 127.0.0.1:{port};
        root html;
        client_max_body_size 16;
        add_header X-Body-Limit yes always;
        error_page 413 /413.html;
        location / {{
            try_files $uri $uri/ =404;
        }}
        location = /413.html {{
            internal;
            return 200 "too big\n";
        }}
    }}
}}
"#,
        plugin.display()
    );
    let srv = Server::start(&[("html/index.html", "home")], &conf, port);

    let r = get(port, "/");
    assert_eq!(r.status, 200);
    assert_eq!(r.header("x-rix-hello"), Some("1"));

    let r = get(port, "/hello");
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), "hi world\n");

    let r = get(port, "/hello?name=Bob");
    assert_eq!(r.text(), "hi Bob\n");

    // The plugin short response must still enforce client_max_body_size.
    let r = request(port, "POST", "/hello", &[], b"hi");
    assert_eq!(r.status, 200, "body: {}", r.text());
    let r = request(port, "POST", "/hello", &[], &[b'x'; 64]);
    assert_eq!(r.status, 413, "error_page keeps the 413 status");
    assert_eq!(r.text(), "too big\n");
    assert_eq!(r.header("x-body-limit"), Some("yes"));
    wait_until(
        || {
            srv.log("logs/access.log")
                .lines()
                .any(|l| l.contains("POST /hello") && l.contains(" 413 "))
        },
        "plugin 413 in access log",
    );

    // `-t` loads modules, so deployment mistakes fail validation.
    let status = std::process::Command::new(bin())
        .arg("-t")
        .arg("-c")
        .arg(srv.dir.join("nginx.conf"))
        .arg("-p")
        .arg(&srv.dir)
        .status()
        .unwrap();
    assert!(status.success(), "plugin config should pass -t");

    let bad = srv.dir.join("bad.conf");
    std::fs::write(
        &bad,
        "worker_processes 1;\nload_module missing/libnope.so;\nevents { worker_connections 8; }\n",
    )
    .unwrap();
    let out = std::process::Command::new(bin())
        .arg("-t")
        .arg("-c")
        .arg(&bad)
        .arg("-p")
        .arg(&srv.dir)
        .output()
        .unwrap();
    assert!(!out.status.success(), "missing module must fail -t");
    let msg = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        msg.contains("cannot load module"),
        "unexpected output: {msg}"
    );
}

#[test]
fn stream_proxy_timeout_is_idle_based() {
    let echo = echo_tcp(false);
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 128; }}

stream {{
    server {{
        listen 127.0.0.1:{port};
        proxy_pass 127.0.0.1:{echo};
        proxy_timeout 1s;
    }}
}}
"#
    );
    let _srv = Server::start(&[], &conf, port);

    let addr: SocketAddr = ([127, 0, 0, 1], port).into();
    let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).unwrap();
    tcp.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    tcp.set_nodelay(true).unwrap();

    // Total session time exceeds proxy_timeout, but no single idle gap does, so
    // the session must survive (nginx semantics: timeout per read).
    for _ in 0..6 {
        tcp.write_all(b"ping").unwrap();
        let mut buf = [0u8; 4];
        let n = tcp.read(&mut buf).unwrap();
        assert_eq!(&buf[..n], b"ping");
        std::thread::sleep(Duration::from_millis(400));
    }

    // Idle longer than proxy_timeout -> session is closed.
    std::thread::sleep(Duration::from_millis(1500));
    let mut buf = [0u8; 8];
    assert_eq!(
        tcp.read(&mut buf).unwrap_or(0),
        0,
        "idle session must close"
    );
}
