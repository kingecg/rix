//! End-to-end tests for the HTTP/1.1 front end: static files, conditional and
//! range requests, gzip, custom error pages, access control, auth and rewrites.

mod common;

use common::*;

fn static_config(port: u16) -> String {
    format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 128; }}

http {{
    default_type text/plain;
    types {{
        text/html html;
        text/css css;
        application/javascript js;
    }}
    gzip on;
    gzip_types application/javascript text/css;
    gzip_min_length 100;
    gzip_comp_level 5;
    gzip_vary on;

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
        location ~ /\. {{
            deny all;
        }}

        error_page 404 /404.html;
        location = /404.html {{
            internal;
        }}
    }}
}}
"#
    )
}

fn big_js() -> String {
    let mut s = String::from("// generated test asset\n");
    while s.len() < 1024 {
        s.push_str("window.rix = window.rix || {}; window.rix.ready = true;\n");
    }
    s
}

#[test]
fn static_files_conditional_range_and_gzip() {
    let port = free_port();
    let js = big_js();
    let files = [
        ("html/index.html", "<h1>RIX</h1>"),
        ("html/404.html", "<h1>custom not found</h1>"),
        ("html/assets/app.js", js.as_str()),
        ("html/.secret", "hidden"),
    ];
    let srv = Server::start(&files, &static_config(port), port);

    let r = get(port, "/");
    assert_eq!(r.status, 200);
    assert!(r.text().contains("RIX"), "body: {}", r.text());
    assert_eq!(r.header("content-type"), Some("text/html"));

    let r = get(port, "/health");
    assert_eq!((r.status, r.text().as_str()), (200, "ok\n"));

    let r = get(port, "/nope");
    assert_eq!(r.status, 404, "custom error page keeps 404 status");
    assert!(r.text().contains("custom not found"), "body: {}", r.text());

    let r = get(port, "/.secret");
    assert_eq!(r.status, 403);

    let r = get(port, "/assets");
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location"), Some("/assets/"));

    let r = get(port, "/assets/");
    assert_eq!(r.status, 403, "directory without index and autoindex off");

    let plain = get(port, "/assets/app.js");
    assert_eq!(plain.status, 200);
    assert_eq!(plain.header("accept-ranges"), Some("bytes"));
    let etag = plain.header("etag").expect("etag").to_string();
    let len = plain.body.len() as u64;
    assert!(len >= 1024);

    let r = get_with(port, "/assets/app.js", &[("Accept-Encoding", "gzip")]);
    assert_eq!(r.status, 200);
    assert_eq!(r.header("content-encoding"), Some("gzip"));
    assert_eq!(r.header("vary"), Some("Accept-Encoding"));
    assert!(
        r.header("content-length").is_none(),
        "length is unknown when streamed"
    );
    assert!(
        r.header("etag").is_none(),
        "the gzip representation must not reuse the strong ETag"
    );

    let r = get_with(port, "/assets/app.js", &[("Range", "bytes=0-9")]);
    assert_eq!(r.status, 206);
    assert_eq!(
        r.header("content-range"),
        Some(format!("bytes 0-9/{len}").as_str())
    );
    assert_eq!(r.body.len(), 10);

    let r = get_with(port, "/assets/app.js", &[("If-None-Match", etag.as_str())]);
    assert_eq!(r.status, 304);
    assert!(r.body.is_empty());

    let r = get_with(port, "/assets/app.js", &[("Range", "bytes=99999-")]);
    assert_eq!(r.status, 416);

    // access log records the requests
    wait_until(
        || srv.log("logs/access.log").contains("\"GET /health"),
        "access log",
    );
}

#[test]
fn open_file_cache_serves_cached_bodies_and_gzip() {
    let port = free_port();
    let js = big_js();
    let files = [
        ("html/index.html", "<h1>RIX</h1>"),
        ("html/assets/app.js", js.as_str()),
    ];
    let conf = static_config(port).replace(
        "    gzip on;",
        "    open_file_cache max=64 inactive=60s;\n    open_file_cache_valid 60s;\n\n    gzip on;",
    );
    let _srv = Server::start(&files, &conf, port);

    let r = get(port, "/assets/app.js");
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), js, "cached body must match the file");
    let r = get(port, "/assets/app.js");
    assert_eq!((r.status, r.text()), (200, js.clone()));
    assert_eq!(
        r.header("content-length"),
        Some(js.len().to_string().as_str())
    );

    // Ranges are sliced out of the cached body.
    let r = get_with(port, "/assets/app.js", &[("Range", "bytes=0-9")]);
    assert_eq!(r.status, 206);
    assert_eq!(r.body.len(), 10);

    // The first gzip request streams and warms the compressed cache; the next
    // one is served from memory with a known length.
    let first = get_with(port, "/assets/app.js", &[("Accept-Encoding", "gzip")]);
    assert_eq!(first.header("content-encoding"), Some("gzip"));
    let mut cached = None;
    for _ in 0..100 {
        let r = get_with(port, "/assets/app.js", &[("Accept-Encoding", "gzip")]);
        if r.header("content-length").is_some() {
            cached = Some(r);
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let cached = cached.expect("gzip cache should be warmed");
    assert_eq!(cached.header("content-encoding"), Some("gzip"));
    assert_eq!(
        cached.header("content-length"),
        Some(cached.body.len().to_string().as_str())
    );
    assert!(
        cached.body.len() < js.len(),
        "compressed body should be smaller than the source"
    );
    assert_eq!(&cached.body[..2], &[0x1f, 0x8b], "gzip magic");
}

#[test]
fn auth_basic_deny_and_rate_limit() {
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 128; }}

http {{
    limit_req_zone $binary_remote_addr zone=rps:1m rate=1r/s;

    server {{
        listen 127.0.0.1:{port};
        root html;

        location / {{
            try_files $uri $uri/ =404;
        }}
        location /private/ {{
            auth_basic "restricted";
            auth_basic_user_file conf/htpasswd;
        }}
        location /limited/ {{
            limit_req zone=rps burst=0 nodelay;
        }}
    }}
}}
"#
    );
    let files = [
        ("html/index.html", "home"),
        ("html/private/index.html", "secret area"),
        ("html/limited/index.html", "limited"),
        ("conf/htpasswd", "admin:{PLAIN}secret\n"),
    ];
    let _srv = Server::start(&files, &conf, port);

    let r = get(port, "/private/");
    assert_eq!(r.status, 401);
    assert!(r.header("www-authenticate").unwrap_or("").contains("Basic"));

    let r = get_with(
        port,
        "/private/",
        &[("Authorization", "Basic YWRtaW46c2VjcmV0")],
    );
    assert_eq!(r.status, 200, "body: {}", r.text());
    assert!(r.text().contains("secret area"));

    let r = get_with(
        port,
        "/private/",
        &[("Authorization", "Basic YWRtaW46d3Jvbmc=")],
    );
    assert_eq!(r.status, 401);

    assert_eq!(get(port, "/limited/").status, 200);
    assert_eq!(
        get(port, "/limited/").status,
        503,
        "second request exceeds rate"
    );
}

#[test]
fn rewrites_and_redirects() {
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 128; }}

http {{
    default_type text/plain;
    server {{
        listen 127.0.0.1:{port};
        root html;

        location /old/ {{
            rewrite ^/old/(.*)$ /new/$1 permanent;
        }}
        location /new/ {{
            return 200 "new location\n";
        }}
        location = /go {{
            return 302 https://example.com/;
        }}
        location = /local {{
            return 302 /new/;
        }}
        location / {{
            try_files $uri $uri/ =404;
        }}
    }}
}}
"#
    );
    let files = [("html/index.html", "home")];
    let _srv = Server::start(&files, &conf, port);

    let r = get(port, "/old/a");
    assert_eq!(r.status, 301);
    assert_eq!(r.header("location"), Some("/new/a"));

    let r = get(port, "/go");
    assert_eq!(r.status, 302);
    assert_eq!(r.header("location"), Some("https://example.com/"));

    // A redirect target must not be echoed as a body with its own length.
    let r = get(port, "/local");
    assert_eq!(r.status, 302);
    assert_eq!(r.header("location"), Some("/new/"));
    assert!(r.body.is_empty());
    assert!(matches!(r.header("content-length"), None | Some("0")));

    assert_eq!(get(port, "/missing").status, 404);
    assert_eq!(get(port, "/").status, 200);
}

#[test]
fn client_max_body_size_returns_413() {
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 128; }}

http {{
    server {{
        listen 127.0.0.1:{port};
        root html;
        client_max_body_size 16;
        location / {{
            return 200 "ok\n";
        }}
    }}
}}
"#
    );
    let files = [("html/index.html", "home")];
    let _srv = Server::start(&files, &conf, port);

    let r = request(port, "POST", "/", &[], &[b'x'; 64]);
    assert_eq!(r.status, 413);
}

#[test]
fn body_limit_413_uses_error_page_filter_and_log() {
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port};
        root html;
        client_max_body_size 16;
        add_header X-Body-Limit yes always;
        error_page 413 /413.html;
        location / {{
            return 200 "ok\n";
        }}
        location = /413.html {{
            internal;
        }}
    }}
}}
"#
    );
    let files = [("html/413.html", "<h1>too big</h1>")];
    let srv = Server::start(&files, &conf, port);

    // Declared Content-Length over the limit.
    let r = request(port, "POST", "/", &[], &[b'x'; 64]);
    assert_eq!(r.status, 413, "error_page keeps the original status");
    assert!(
        r.text().contains("too big"),
        "custom 413 page missing: {}",
        r.text()
    );
    assert_eq!(r.header("x-body-limit"), Some("yes"));

    // A chunked body over the limit takes the same path.
    let status = raw_chunked_status(port, &[b'a'; 64]);
    assert!(status.starts_with("HTTP/1.1 413"), "status: {status}");

    wait_until(
        || srv.log("logs/access.log").matches(" 413 ").count() >= 2,
        "413 responses in access log",
    );
}

#[test]
fn cleartext_h2c_prior_knowledge() {
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 128; }}

http {{
    server {{
        listen 127.0.0.1:{port} http2;
        location / {{
            return 200 "ok\n";
        }}
    }}
}}
"#
    );
    let _srv = Server::start(&[], &conf, port);

    // HTTP/1.1 must keep working on the same cleartext listener.
    assert_eq!(get(port, "/").status, 200);

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let status = rt.block_on(async move {
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let (mut sender, conn) = hyper::client::conn::http2::handshake(
            hyper_util::rt::TokioExecutor::new(),
            hyper_util::rt::TokioIo::new(stream),
        )
        .await
        .unwrap();
        tokio::spawn(async move {
            let _ = conn.await;
        });
        let req = http::Request::builder()
            .uri(format!("http://127.0.0.1:{port}/"))
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .unwrap();
        let resp = sender.send_request(req).await.unwrap();
        assert_eq!(resp.version(), http::Version::HTTP_2);
        resp.status().as_u16()
    });
    assert_eq!(status, 200);
}

/// Send a raw chunked POST and return the status line.
fn raw_chunked_status(port: u16, payload: &[u8]) -> String {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    // 服务器刚起来时端口可能尚未稳定接受连接（master 先 bind、worker 随后就绪），
    // 直接 connect 会在 CI 上偶发 ConnectionRefused。这里做有限重试消除竞态。
    let mut sock = None;
    for _ in 0..50 {
        match TcpStream::connect(("127.0.0.1", port)) {
            Ok(s) => {
                sock = Some(s);
                break;
            }
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(40)),
        }
    }
    let mut sock = sock.expect("connect");
    sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("timeout");
    let _ =
        sock.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n");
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
fn chunked_body_over_limit_on_non_proxy_route() {
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port};
        client_max_body_size 16;
        location / {{
            return 200 "ok\n";
        }}
    }}
}}
"#
    );
    let _srv = Server::start(&[], &conf, port);
    // Handlers that never read the body must still reject it with 413.
    assert_eq!(
        raw_chunked_status(port, &[b'a'; 32]),
        "HTTP/1.1 413 Payload Too Large"
    );
}

#[test]
fn slow_upload_does_not_delay_response() {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port};
        location /health {{
            return 200 "ok\n";
        }}
    }}
}}
"#
    );
    let _srv = Server::start(&[], &conf, port);

    let mut sock = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    sock.set_read_timeout(Some(Duration::from_secs(2)))
        .expect("timeout");
    // Announce a body and send only one byte of it. The declared length is
    // within the limit, so the response must go out without waiting for the
    // rest of the upload.
    sock.write_all(
        b"POST /health HTTP/1.1\r\nHost: localhost\r\nContent-Length: 100\r\nConnection: close\r\n\r\nx",
    )
    .expect("write");
    sock.flush().unwrap();

    let start = Instant::now();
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
    let elapsed = start.elapsed();
    let text = String::from_utf8_lossy(&head);
    assert!(text.starts_with("HTTP/1.1 200"), "response: {text}");
    assert!(
        elapsed < Duration::from_secs(1),
        "response was delayed by the unread body: {elapsed:?}"
    );
}

#[test]
fn h2c_preface_split_across_segments() {
    use std::io::{Read, Write};
    use std::net::TcpStream;

    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port} http2;
        location / {{
            return 200 "ok\n";
        }}
    }}
}}
"#
    );
    let _srv = Server::start(&[], &conf, port);

    let mut sock = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    sock.set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .expect("timeout");
    // Deliver the 24-byte preface in two segments.
    sock.write_all(b"PRI * HTTP").expect("write");
    sock.flush().expect("flush");
    std::thread::sleep(std::time::Duration::from_millis(100));
    sock.write_all(b"/2.0\r\n\r\nSM\r\n\r\n").expect("write");

    let mut frame = [0u8; 9];
    sock.read_exact(&mut frame).expect("server preface");
    assert_eq!(frame[3], 0x04, "first server frame must be SETTINGS");
}

#[test]
fn stalled_chunked_body_does_not_hold_the_response() {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log warn;
events {{ worker_connections 64; }}

http {{
    server {{
        listen 127.0.0.1:{port};
        client_max_body_size 1m;
        location / {{
            return 200 "ok\n";
        }}
    }}
}}
"#
    );
    let _srv = Server::start(&[], &conf, port);

    let mut sock = TcpStream::connect(("127.0.0.1", port)).expect("connect");
    sock.set_read_timeout(Some(Duration::from_secs(3)))
        .expect("timeout");
    let _ =
        sock.write_all(b"POST / HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n");
    // Send one chunk, then stall without the terminating zero chunk.
    let _ = sock.write_all(b"4\r\nping\r\n");
    let _ = sock.flush();

    let started = Instant::now();
    let mut head = Vec::new();
    let mut buf = [0u8; 256];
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
    let elapsed = started.elapsed();
    let text = String::from_utf8_lossy(&head);
    assert!(text.starts_with("HTTP/1.1 200"), "response: {text}");
    assert!(
        elapsed < Duration::from_secs(2),
        "response must not wait for the stalled body, took {elapsed:?}"
    );
}
