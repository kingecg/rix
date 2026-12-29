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
