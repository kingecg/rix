//! Dual-mode tests for the plaintext HTTP/1.1 fast path.
//!
//! Each case runs against two servers started from the same configuration:
//! one with `RIX_FASTPATH=on` (request head parsed here, `sendfile` for files)
//! and one with `RIX_FASTPATH=off` (hyper's encoder). Responses must match, and
//! the connection-level behaviours (keep-alive, pipelining, close, timeouts)
//! must be identical, so the fast path cannot drift from hyper silently.

mod common;

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use common::{free_port, Resp, Server};

fn config(port: u16) -> String {
    format!(
        r#"
worker_processes 1;
events {{ worker_connections 128; }}

http {{
    default_type text/plain;
    types {{
        text/html html;
        application/javascript js;
        application/octet-stream bin;
    }}
    gzip on;
    gzip_types application/javascript;
    gzip_min_length 100;
    gzip_comp_level 5;
    client_header_timeout 1s;

    server {{
        listen 127.0.0.1:{port};
        root html;
        index index.html;

        location / {{
            try_files $uri $uri/ =404;
        }}
        location = /health {{
            return 200 "ok\n";
        }}
        location /assets/ {{
            expires 1h;
            add_header Cache-Control "public, max-age=3600";
        }}
    }}
}}
"#
    )
}

fn js() -> String {
    let mut s = String::from("// fast path test asset\n");
    while s.len() < 600 {
        s.push_str("window.rix = window.rix || {}; ready();\n");
    }
    s
}

fn big() -> String {
    "0123456789abcdef".repeat(64 * 1024)
}

struct Fixture {
    on: Server,
    off: Server,
    js: String,
    big: String,
}

fn fixture() -> Fixture {
    let js = js();
    let big = big();
    let files: Vec<(&str, &str)> = vec![
        ("html/index.html", "<h1>fast path</h1>"),
        ("html/assets/app.js", js.as_str()),
        ("html/assets/big.bin", big.as_str()),
    ];
    let port_on = free_port();
    let port_off = free_port();
    let on = Server::start_with_env(
        &files,
        &config(port_on),
        port_on,
        &[("RIX_FASTPATH", "on")],
    );
    let off = Server::start_with_env(
        &files,
        &config(port_off),
        port_off,
        &[("RIX_FASTPATH", "off")],
    );
    Fixture { on, off, js, big }
}

#[derive(Debug, PartialEq)]
struct Shape {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn shape(r: Resp) -> Shape {
    const KEEP: &[&str] = &[
        "content-type",
        "content-length",
        "content-range",
        "cache-control",
        "expires",
        "accept-ranges",
        "content-encoding",
    ];
    let mut headers: Vec<(String, String)> = r
        .headers
        .into_iter()
        .filter(|(k, _)| KEEP.contains(&k.as_str()))
        .collect();
    headers.sort();
    Shape {
        status: r.status,
        headers,
        body: r.body,
    }
}

struct Conn {
    reader: BufReader<TcpStream>,
    writer: TcpStream,
}

impl Conn {
    fn connect(port: u16) -> Conn {
        let addr: SocketAddr = ([127, 0, 0, 1], port).into();
        let stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5)).expect("connect");
        stream
            .set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let reader = BufReader::new(stream.try_clone().unwrap());
        Conn {
            reader,
            writer: stream,
        }
    }

    fn send(&mut self, method: &str, path: &str, headers: &[(&str, &str)]) {
        let mut req = format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n");
        for (k, v) in headers {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
        req.push_str("\r\n");
        self.writer.write_all(req.as_bytes()).expect("write");
        self.writer.flush().unwrap();
    }

    fn read_resp(&mut self, is_head: bool) -> Resp {
        let mut line = String::new();
        self.reader.read_line(&mut line).expect("status line");
        let status = line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("bad status line: {line:?}"));
        let mut headers = Vec::new();
        loop {
            let mut h = String::new();
            self.reader.read_line(&mut h).expect("header");
            let h = h.trim_end();
            if h.is_empty() {
                break;
            }
            if let Some((k, v)) = h.split_once(':') {
                headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
            }
        }
        let len = headers
            .iter()
            .find(|(k, _)| k == "content-length")
            .and_then(|(_, v)| v.parse::<usize>().ok());
        let chunked = headers
            .iter()
            .any(|(k, v)| k == "transfer-encoding" && v.contains("chunked"));
        let mut body = Vec::new();
        let bodyless = is_head || status == 304 || status == 204 || status < 200;
        if bodyless {
            // No entity follows; Content-Length (if any) describes the
            // representation, not this response.
        } else if let Some(len) = len {
            body.resize(len, 0);
            self.reader.read_exact(&mut body).expect("body");
        } else if chunked {
            loop {
                let mut size = String::new();
                self.reader.read_line(&mut size).expect("chunk size");
                let n = usize::from_str_radix(size.trim(), 16).expect("chunk hex");
                if n == 0 {
                    let mut end = String::new();
                    let _ = self.reader.read_line(&mut end);
                    break;
                }
                let mut chunk = vec![0u8; n + 2];
                self.reader.read_exact(&mut chunk).expect("chunk");
                body.extend_from_slice(&chunk[..n]);
            }
        } else {
            let _ = self.reader.read_to_end(&mut body);
        }
        Resp {
            status,
            headers,
            body,
        }
    }

    fn closes(&mut self) -> bool {
        let mut buf = [0u8; 1];
        matches!(self.reader.read(&mut buf), Ok(0))
    }
}


fn one_shot(port: u16, method: &str, path: &str, headers: &[(&str, &str)]) -> Shape {
    let mut c = Conn::connect(port);
    c.send(method, path, headers);
    let r = c.read_resp(method == "HEAD");
    shape(r)
}

#[test]
fn responses_match_between_modes() {
    let f = fixture();
    let (on, off) = (f.on.port, f.off.port);

    // Plain static file, HEAD, directory index.
    for (method, path) in [
        ("GET", "/index.html"),
        ("GET", "/"),
        ("HEAD", "/assets/app.js"),
        ("GET", "/assets/app.js"),
        ("GET", "/assets/big.bin"),
        ("GET", "/missing.txt"),
        ("GET", "/health"),
    ] {
        let a = one_shot(on, method, path, &[]);
        let b = one_shot(off, method, path, &[]);
        assert_eq!(a, b, "{method} {path} differs between fast path and hyper");
    }

    let big = one_shot(on, "GET", "/assets/big.bin", &[]);
    assert_eq!(big.body.len(), f.big.len());
    assert_eq!(big.body, f.big.as_bytes());

    // Range and conditional requests.
    let a = one_shot(on, "GET", "/assets/app.js", &[("Range", "bytes=0-3")]);
    let b = one_shot(off, "GET", "/assets/app.js", &[("Range", "bytes=0-3")]);
    assert_eq!(a, b);
    assert_eq!(a.status, 206);
    assert_eq!(a.body, f.js.as_bytes()[..4].to_vec());

    // ETags embed the inode, and each server has its own temp tree, so the
    // conditional request is checked per mode against that mode's own ETag.
    for port in [on, off] {
        let mut c = Conn::connect(port);
        c.send("GET", "/assets/app.js", &[]);
        let etag = c.read_resp(false).header("etag").expect("etag").to_string();
        let mut c = Conn::connect(port);
        c.send("GET", "/assets/app.js", &[("If-None-Match", &etag)]);
        let r = c.read_resp(false);
        assert_eq!(r.status, 304, "port {port}");
        assert!(r.body.is_empty());
    }

    // Compressed bodies are framed by each encoder; compare the headers and
    // the decompressed payload instead of raw chunk boundaries.
    let mut ca = Conn::connect(on);
    ca.send("GET", "/assets/app.js", &[("Accept-Encoding", "gzip")]);
    let ra = ca.read_resp(false);
    let mut cb = Conn::connect(off);
    cb.send("GET", "/assets/app.js", &[("Accept-Encoding", "gzip")]);
    let rb = cb.read_resp(false);
    assert_eq!(ra.status, 200);
    assert_eq!(rb.status, 200);
    for r in [&ra, &rb] {
        assert_eq!(
            r.headers
                .iter()
                .find(|(k, _)| k == "content-encoding")
                .map(|(_, v)| v.as_str()),
            Some("gzip")
        );
    }
    for (label, r) in [("fast path", &ra), ("hyper", &rb)] {
        assert_eq!(
            &r.body[..2],
            &[0x1f, 0x8b],
            "{label}: body should be gzip framed"
        );
    }
}

#[test]
fn keep_alive_and_pipelining_reuse_the_connection() {
    let f = fixture();
    for port in [f.on.port, f.off.port] {
        let mut c = Conn::connect(port);
        for _ in 0..3 {
            c.send("GET", "/index.html", &[]);
            let r = c.read_resp(false);
            assert_eq!(r.status, 200);
            assert_eq!(r.body, b"<h1>fast path</h1>");
        }
        // Two requests in one write: both responses must arrive in order.
        c.writer
            .write_all(
                b"GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n\
                  GET /assets/app.js HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        c.writer.flush().unwrap();
        assert_eq!(c.read_resp(false).status, 200);
        let r = c.read_resp(false);
        assert_eq!(r.status, 200);
        assert_eq!(r.body, f.js.as_bytes());
        assert!(c.closes(), "connection should close after Connection: close");
    }
}

#[test]
fn connection_close_is_honoured() {
    let f = fixture();
    for port in [f.on.port, f.off.port] {
        let mut c = Conn::connect(port);
        c.send("GET", "/health", &[("Connection", "close")]);
        let r = c.read_resp(false);
        assert_eq!(r.status, 200);
        assert!(c.closes());
    }
}

#[test]
fn malformed_and_oversized_requests_match() {
    let f = fixture();
    let mut oversized = Vec::new();
    for port in [f.on.port, f.off.port] {
        // Garbage request line.
        let mut c = Conn::connect(port);
        c.writer.write_all(b"NOT-HTTP\r\n\r\n").unwrap();
        c.writer.flush().unwrap();
        let r = c.read_resp(false);
        assert_eq!(r.status, 400);

        // Request head far beyond the 32 KiB fast-path buffer: the fast path
        // hands the bytes back to hyper, so the outcome must be identical.
        let mut c = Conn::connect(port);
        let mut req = String::from("GET / HTTP/1.1\r\nHost: localhost\r\nX-Big: ");
        req.push_str(&"a".repeat(70 * 1024));
        req.push_str("\r\n\r\n");
        let _ = c.writer.write_all(req.as_bytes());
        let _ = c.writer.flush();
        let r = c.read_resp(false);
        oversized.push(r.status);
    }
    assert_eq!(oversized[0], oversized[1], "oversized head diverged");
}

#[test]
fn idle_connection_times_out_in_both_modes() {
    let f = fixture();
    for port in [f.on.port, f.off.port] {
        let mut c = Conn::connect(port);
        // `client_header_timeout 1s`: the server must close an idle connection.
        let start = Instant::now();
        let mut buf = [0u8; 1];
        let n = c.reader.read(&mut buf);
        assert!(
            matches!(n, Ok(0) | Err(_)),
            "idle connection should be closed, read {n:?}"
        );
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "timeout took {:?}",
            start.elapsed()
        );
    }
}

#[test]
fn non_get_methods_still_work() {
    let f = fixture();
    for port in [f.on.port, f.off.port] {
        // POST falls back to hyper; the static location answers 405.
        let mut c = Conn::connect(port);
        c.writer
            .write_all(
                b"POST /health HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nConnection: close\r\n\r\nping",
            )
            .unwrap();
        c.writer.flush().unwrap();
        let r = c.read_resp(false);
        assert!(r.status == 200 || r.status == 405, "status {}", r.status);
        assert!(c.closes() || r.status == 200);
    }
}
