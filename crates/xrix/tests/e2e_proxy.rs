//! End-to-end tests for reverse proxying, load balancing, sticky sessions and
//! WebSocket tunnelling.

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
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
            add_header X-Proxy-By xrix always;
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
        assert_eq!(r.header("x-proxy-by"), Some("xrix"));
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

/// Backend answering with the request line, so tests can assert the exact URI
/// that a variable proxy_pass produced.
fn request_line_backend() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind path backend");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = stream;
            let mut buf = [0u8; 8192];
            let n = stream.read(&mut buf).unwrap_or(0);
            let line = String::from_utf8_lossy(&buf[..n])
                .lines()
                .next()
                .unwrap_or("")
                .to_string();
            let body = format!("{line}\n");
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    port
}

#[test]
fn proxy_pass_with_variables() {
    let b1 = backend("b1");
    let b2 = backend("b2");
    let paths = request_line_backend();
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 64; }}

http {{
    upstream pool {{
        server 127.0.0.1:{b1};
        server 127.0.0.1:{b2};
    }}
    map $http_x_backend $backend {{
        default http://127.0.0.1:{b1};
        special http://pool;
    }}

    server {{
        listen 127.0.0.1:{port};

        location /map/ {{
            proxy_pass $backend;
        }}
        location /uri/ {{
            proxy_pass http://127.0.0.1:{paths}$request_uri;
        }}
        location /broken/ {{
            proxy_pass $http_x_missing;
        }}
    }}
}}
"#,
        b1 = b1.port,
        b2 = b2.port,
        paths = paths
    );
    let _srv = Server::start(&[], &conf, port);

    let r = get(port, "/map/api");
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert_eq!(r.header("x-backend"), Some("b1"));

    // The expanded host names an upstream group, so it is load balanced.
    let r = get_with(port, "/map/api", &[("X-Backend", "special")]);
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert!(matches!(r.header("x-backend"), Some("b1") | Some("b2")));

    // The variable URI is used verbatim, including the query string.
    let r = get(port, "/uri/some/path?x=1");
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert_eq!(r.text(), "GET /uri/some/path?x=1 HTTP/1.1\n");

    // An empty expansion leaves no upstream host and yields 502.
    let r = get(port, "/broken/");
    assert_eq!(r.status, 502, "body: {}", r.text());
}

#[test]
fn set_assigns_variables_used_by_proxy_pass() {
    let b1 = backend("b1");
    let b2 = backend("b2");
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port};

        location /default/ {{
            set $backend http://127.0.0.1:{b1};
            if ($http_x_route = special) {{
                set $backend http://127.0.0.1:{b2};
            }}
            proxy_pass $backend;
        }}

        # A later assignment wins, even over one made inside `if`.
        location /order/ {{
            if ($http_x_route = special) {{
                set $backend http://127.0.0.1:{b2};
            }}
            set $backend http://127.0.0.1:{b1};
            proxy_pass $backend;
        }}
    }}
}}
"#,
        b1 = b1.port,
        b2 = b2.port
    );
    let _srv = Server::start(&[], &conf, port);

    let r = get(port, "/default/api");
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert_eq!(r.header("x-backend"), Some("b1"));

    let r = get_with(port, "/default/api", &[("X-Route", "special")]);
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert_eq!(r.header("x-backend"), Some("b2"));

    for headers in [&[][..], &[("X-Route", "special")][..]] {
        let r = get_with(port, "/order/api", headers);
        assert_eq!(r.status, 200, "body: {}", r.text());
        assert_eq!(r.header("x-backend"), Some("b1"), "declaration order wins");
    }
}

#[test]
fn proxy_debug_logging_records_routing_and_upgrades() {
    let b1 = backend("b1");
    let ws = common::ws::backend();
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log debug;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port};
        location /api/ {{
            proxy_pass http://127.0.0.1:{b1};
        }}
        location /ws {{
            proxy_pass http://127.0.0.1:{ws};
            proxy_set_header Upgrade $http_upgrade;
            proxy_set_header Connection "upgrade";
        }}
        location /down/ {{
            proxy_pass http://127.0.0.1:1;
            proxy_connect_timeout 1s;
            proxy_read_timeout 2s;
            proxy_next_upstream_tries 1;
        }}
    }}
}}
"#,
        b1 = b1.port
    );
    let srv = Server::start(&[], &conf, port);

    assert_eq!(get(port, "/api/x").status, 200);
    let r = common::ws::roundtrip(port, "/ws", b"hi").expect("websocket client");
    assert!(r.status.contains("101"), "handshake: {}", r.head);
    assert_eq!(get(port, "/down/x").status, 502);

    wait_until(
        || {
            let log = srv.log("logs/error.log");
            [
                "proxy: start GET /api/x",
                "proxy: attempt 1/",
                "proxy: upstream request GET",
                "host: ",
                "responded status=200",
                "starting client <-> upstream tunnel",
                "proxy: tunnel",
                "will_retry=",
            ]
            .iter()
            .all(|needle| log.contains(needle))
        },
        "proxy debug log lines",
    );
}

#[test]
fn websocket_handshake_and_frames() {
    let ws = common::ws::backend();
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 64; }}

http {{
    map $http_upgrade $connection_upgrade {{
        default upgrade;
        "" close;
    }}
    upstream wspool {{
        server 127.0.0.1:{ws};
    }}

    server {{
        listen 127.0.0.1:{port};

        # Plain target, original URI is preserved.
        location /ws {{
            proxy_pass http://127.0.0.1:{ws};
            proxy_http_version 1.1;
            proxy_set_header Upgrade $http_upgrade;
            proxy_set_header Connection $connection_upgrade;
            proxy_set_header Host $host;
        }}

        # URI replacement must still reach the backend as a websocket.
        location /rewritten/ {{
            proxy_pass http://127.0.0.1:{ws}/;
            proxy_set_header Upgrade $http_upgrade;
            proxy_set_header Connection $connection_upgrade;
        }}

        # Variable target through an upstream group.
        location /dynamic {{
            set $target http://wspool;
            proxy_pass $target;
            proxy_set_header Upgrade $http_upgrade;
            proxy_set_header Connection $connection_upgrade;
        }}
    }}
}}
"#
    );
    let _srv = Server::start(&[], &conf, port);

    let r = common::ws::roundtrip(port, "/ws", b"hello websocket").expect("websocket client");
    assert!(r.status.contains("101"), "handshake: {}", r.head);
    assert_eq!(r.accept, common::ws::accept_key(common::ws::CLIENT_KEY));
    assert_eq!(r.request_line, "GET /ws HTTP/1.1");
    assert_eq!(r.echo, b"hello websocket");

    let r = common::ws::roundtrip(port, "/rewritten/chat", b"uri").expect("websocket client");
    assert!(r.status.contains("101"), "handshake: {}", r.head);
    assert_eq!(r.request_line, "GET /chat HTTP/1.1");
    assert_eq!(r.echo, b"uri");

    let r = common::ws::roundtrip(port, "/dynamic", b"dyn").expect("websocket client");
    assert!(r.status.contains("101"), "handshake: {}", r.head);
    assert_eq!(r.accept, common::ws::accept_key(common::ws::CLIENT_KEY));
    assert_eq!(r.echo, b"dyn");
}

/// `localhost` commonly resolves to `[::1]` before `127.0.0.1`. A request that
/// carries a body gets a single proxy attempt, so the connector itself has to
/// fall back to the next resolved address; otherwise socket.io's polling POST
/// (and any upgrade with a body) fails with 502 when the backend is IPv4-only.
#[test]
fn post_body_falls_back_across_resolved_addresses() {
    let b = backend("multiaddr");
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port};
        location /socket.io/ {{
            proxy_http_version 1.1;
            proxy_set_header Upgrade $http_upgrade;
            proxy_set_header Connection "upgrade";
            proxy_pass http://localhost:{backend};
        }}
    }}
}}
"#,
        backend = b.port
    );
    let _srv = Server::start(&[], &conf, port);

    let r = request(
        port,
        "POST",
        "/socket.io/?EIO=4&transport=polling",
        &[("Content-Type", "text/plain;charset=UTF-8")],
        b"40",
    );
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert_eq!(r.header("x-backend"), Some("multiaddr"));
}

#[test]
fn chunked_body_over_limit_returns_413() {
    let b = backend("limit");
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port};
        client_max_body_size 16;
        location / {{
            proxy_pass http://127.0.0.1:{backend};
        }}
    }}
}}
"#,
        backend = b.port
    );
    let _srv = Server::start(&[], &conf, port);

    // A body without Content-Length must still be capped while streaming.
    let mut sock = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    sock.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let _ = sock.write_all(
        b"POST /upload HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n",
    );
    let _ = sock.write_all(b"20\r\n");
    let _ = sock.write_all(&[b'a'; 32]);
    let _ = sock.write_all(b"\r\n0\r\n\r\n");

    let mut head = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        match sock.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                head.extend_from_slice(&buf[..n]);
                if head.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    let text = String::from_utf8_lossy(&head);
    assert!(text.starts_with("HTTP/1.1 413"), "response: {text}");
    // nginx buffers proxied bodies before contacting the upstream, so the
    // oversize body is rejected without the backend ever seeing the request.
    assert_eq!(
        b.hits.load(std::sync::atomic::Ordering::Relaxed),
        0,
        "upstream must not be contacted for an oversized body"
    );
}

#[test]
fn access_log_reports_upstream_timing_and_body_bytes() {
    let b = backend("log");
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 64; }}

http {{
    log_format up '$upstream_addr $upstream_status $upstream_connect_time $upstream_response_time $body_bytes_sent';
    access_log logs/up.log up;

    server {{
        listen 127.0.0.1:{port};
        location / {{
            proxy_pass http://127.0.0.1:{backend};
        }}
    }}
}}
"#,
        backend = b.port
    );
    let srv = Server::start(&[], &conf, port);
    let r = get(port, "/");
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), "backend=log\n");

    wait_until(
        || !srv.log("logs/up.log").trim().is_empty(),
        "access log entry",
    );
    let log = srv.log("logs/up.log");
    let line = log.lines().next().unwrap_or_default();
    let fields: Vec<&str> = line.split_whitespace().collect();
    assert_eq!(fields.len(), 5, "line: {line}");
    assert_eq!(fields[1], "200", "line: {line}");
    // A fresh upstream connection: the connect time must be measured, not "-".
    assert!(
        fields[2].parse::<f64>().is_ok(),
        "connect time must be numeric: {line}"
    );
    assert!(
        fields[3].parse::<f64>().is_ok(),
        "response time must be numeric: {line}"
    );
    assert_eq!(fields[4], "12", "body_bytes_sent: {line}");
}

#[test]
fn location_body_limit_can_relax_http_limit() {
    let b = backend("relax");
    let port = free_port();
    // http-level cap is 8 bytes, the location explicitly disables the limit:
    // the location setting must win instead of the two being ANDed together.
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 64; }}

http {{
    client_max_body_size 8;
    server {{
        listen 127.0.0.1:{port};
        location / {{
            client_max_body_size 0;
            proxy_pass http://127.0.0.1:{backend};
        }}
    }}
}}
"#,
        backend = b.port
    );
    let _srv = Server::start(&[], &conf, port);
    let r = request(port, "POST", "/", &[], &[b'x'; 32]);
    assert_eq!(r.status, 200, "location limit 0 must mean unlimited");
}

/// Send a chunked POST and return the status line.
fn raw_chunked_post(port: u16, path: &str, payload: &[u8]) -> String {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    sock.set_read_timeout(Some(Duration::from_secs(5)))
        .expect("timeout");
    let _ = sock.write_all(
        format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n")
            .as_bytes(),
    );
    let _ = sock.write_all(format!("{:x}\r\n", payload.len()).as_bytes());
    let _ = sock.write_all(payload);
    let _ = sock.write_all(b"\r\n0\r\n\r\n");

    let mut head = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        match sock.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                head.extend_from_slice(&buf[..n]);
                if head.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&head)
        .lines()
        .next()
        .unwrap_or_default()
        .to_string()
}

#[test]
fn rewrite_to_looser_location_relaxes_body_limit() {
    let b = backend("relax2");
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port};
        location /strict {{
            client_max_body_size 8;
            rewrite ^/strict$ /loose last;
        }}
        location /loose {{
            client_max_body_size 0;
            proxy_pass http://127.0.0.1:{backend};
        }}
    }}
}}
"#,
        backend = b.port
    );
    let _srv = Server::start(&[], &conf, port);
    let status = raw_chunked_post(port, "/strict", &[b'x'; 32]);
    assert!(
        status.starts_with("HTTP/1.1 200"),
        "looser location must relax the limit, got: {status}"
    );
}
