//! Request pipeline: vhost → location → rewrite → access → content → filter → log.

use std::net::SocketAddr;
use std::sync::Arc;

use http::header::{CONTENT_LENGTH, LOCATION};
use http::{HeaderMap, HeaderValue, Method, Response, StatusCode, Uri, Version};
use http_body_util::BodyExt;
use hyper::upgrade::OnUpgrade;

use rix_core::config::{IfAction, IfCond, IfOp, ReturnConf, RewriteConf, RewriteFlag, ScopeConf};
use rix_core::http_util::status_allows_body;
use rix_core::vars::expand;

use super::body::{empty, error_page_body, status_response, RixBody};
use super::filter;
use super::proxy;
use super::request::ReqState;
use super::static_file;
use crate::runtime::HttpRuntime;
use crate::security;

/// Upper bound for reading a request body that no handler consumes, so an
/// oversized chunked upload can still be rejected with 413.
const BODY_DRAIN_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

pub struct ReqInput {
    pub method: Method,
    pub uri: Uri,
    pub version: Version,
    pub headers: HeaderMap,
    pub peer: SocketAddr,
    pub local: SocketAddr,
    pub scheme: &'static str,
    pub conn_id: u64,
    pub conn_requests: u64,
}

pub async fn handle(
    rt: Arc<HttpRuntime>,
    input: ReqInput,
    body: RixBody,
    on_upgrade: Option<OnUpgrade>,
) -> Response<RixBody> {
    let mut leftover = Some(body);
    // ACME HTTP-01 validation is answered before vhost/plugin processing so it
    // works even while the certificate for the domain is still pending. No
    // server is selected yet, so the http-level body limit applies.
    if input.method == Method::GET {
        if let Some(key_authorization) = crate::acme::challenge_response(input.uri.path()) {
            let limit = effective_body_limit(&rt, &rt.http.scope);
            if early_body_too_large(&input.headers, &mut leftover, limit).await {
                return error_page_body(413);
            }
            return super::body::text_response(200, key_authorization, "text/plain");
        }
    }
    let host = input
        .headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_default();
    let Some(server) = rt.router.select_server(input.local.port(), &host) else {
        let limit = effective_body_limit(&rt, &rt.http.scope);
        if early_body_too_large(&input.headers, &mut leftover, limit).await {
            return error_page_body(413);
        }
        return error_page_body(404);
    };
    let mut req = ReqState::new(
        server,
        input.method,
        input.uri,
        input.version,
        input.headers,
        input.peer,
        input.local,
        input.scheme,
        input.conn_id,
        input.conn_requests,
    );

    apply_maps(&rt, &mut req);
    let mut applied_limit: Option<u64> = None;
    let (mut resp, logger) = if let Some(short) = rt.plugins.on_request(&mut req) {
        // The plugin answers before location matching, so the server scope's
        // body limit applies to the unread request body.
        let limit = effective_body_limit(&rt, &req.server.conf.scope);
        let resp = if early_body_too_large(&req.headers, &mut leftover, limit).await {
            error_page_body(413)
        } else {
            super::body::text_response(short.status, short.body, &short.content_type)
        };
        (resp, req.server.access_log.clone())
    } else {
        serve(&rt, &mut req, &mut leftover, &mut applied_limit, on_upgrade).await
    };

    // Handlers that do not read the request body (static files, `return`, ...)
    // still have to reject oversized streaming bodies with 413. `serve` has
    // already checked `Content-Length`; only a body without a length is read,
    // so a slow upload with a declared length cannot delay the response.
    if let Some(limit) = applied_limit {
        if read_oversize(&req.headers, leftover.take(), limit).await {
            resp = error_page_body(413);
        }
    }

    rt.plugins.on_response(&mut req, &mut resp);
    req.status = resp.status().as_u16();
    req.request_time = Some(req.start.elapsed());
    // `body_bytes_sent` can only be known once the body has actually been sent
    // (gzip removes Content-Length; proxy responses stream), so the access log
    // entry is written when the body finishes.
    let mut log_req = req;
    let body = std::mem::replace(resp.body_mut(), super::body::empty());
    *resp.body_mut() = super::body::with_on_end(body, move |bytes| {
        log_req.body_bytes_sent = bytes;
        log_req.bytes_sent = bytes + 128;
        logger.log(&log_req);
    });
    resp
}

fn apply_maps(rt: &HttpRuntime, req: &mut ReqState) {
    for m in &rt.http.maps {
        let src = expand(&m.source, &*req);
        let value = m
            .entries
            .iter()
            .find(|(k, _)| *k == src)
            .map(|(_, v)| v.clone())
            .or_else(|| m.default.clone())
            .unwrap_or_default();
        req.map_values.insert(m.dest.clone(), value);
    }
}

enum RwOutcome {
    Done,
    Last,
    Respond(Response<RixBody>),
}

async fn serve(
    rt: &Arc<HttpRuntime>,
    req: &mut ReqState,
    body: &mut Option<RixBody>,
    applied_limit: &mut Option<u64>,
    on_upgrade: Option<OnUpgrade>,
) -> (Response<RixBody>, Arc<rix_log::AccessLogger>) {
    let mut on_upgrade = on_upgrade;
    let mut uri = req.uri.clone();
    let mut internal = false;
    let mut hops = 0usize;
    let mut in_error_page = false;
    let mut override_status: Option<u16> = None;
    let mut logger = req.server.access_log.clone();
    let mut guards: Vec<security::ConnGuard> = Vec::new();
    let mut server_rewritten = false;

    loop {
        hops += 1;
        if hops > 12 {
            return (error_page_body(500), logger);
        }
        let server = Arc::clone(&req.server);
        let m = rt.router.match_location(&server, uri.path());
        if m.internal && !internal {
            return (error_page_body(404), logger);
        }
        if let Some(loc) = m.location {
            logger = loc.access_log.clone();
        }
        let scope = m.scope;
        // An internal redirect re-matches the location, so a proxy target
        // chosen by a previous location's `if` must not leak into this one.
        req.if_proxy_pass = None;

        // Request body size is rejected before any rewrite/handler phase runs,
        // mirroring nginx's request-header processing. The effective limit is
        // the scope's own setting (locations inherit server and http values at
        // config time) with the http-level default as fallback; a body without
        // `Content-Length` (chunked / HTTP2) is wrapped so the limit also
        // applies while streaming. An internal redirect to a stricter location
        // wraps again with the tighter limit.
        let limit = effective_body_limit(rt, scope);
        if limit > 0 {
            if let Some(cl) = req
                .header_str("content-length")
                .and_then(|v| v.parse::<u64>().ok())
            {
                if cl > limit {
                    return (error_page_body(413), logger);
                }
            }
            // `Option::is_none_or` would need Rust 1.82; MSRV is 1.80.
            #[allow(clippy::unnecessary_map_or)]
            if applied_limit.map_or(true, |applied| limit < applied) {
                *applied_limit = Some(limit);
                if let Some(b) = body.take() {
                    *body = Some(super::body::limit_body(b, limit));
                }
            }
        }

        // Server-level rewrite phase runs once.
        if !server_rewritten {
            server_rewritten = true;
            let sscope = &server.conf.scope;
            if let Some(refconf) = &sscope.valid_referers {
                if !referer_ok(refconf, req) {
                    req.invalid_referer = true;
                }
            }
            let before = uri.clone();
            if let Some(resp) = apply_ifs(req, sscope) {
                return (resp, logger);
            }
            if req.uri != before {
                uri = req.uri.clone();
                continue;
            }
            let mut srv_uri = uri.clone();
            match apply_rewrites(req, sscope, &mut srv_uri) {
                RwOutcome::Done => {
                    if srv_uri != uri {
                        uri = srv_uri;
                        req.uri = uri.clone();
                        internal = true;
                        continue;
                    }
                }
                RwOutcome::Last => {
                    uri = srv_uri;
                    req.uri = uri.clone();
                    internal = true;
                    continue;
                }
                RwOutcome::Respond(r) => return (r, logger),
            }
        }

        // Referer is evaluated before `if` so `if ($invalid_referer)` works.
        if let Some(refconf) = &scope.valid_referers {
            if !referer_ok(refconf, req) {
                req.invalid_referer = true;
            }
        }
        let before = uri.clone();
        if let Some(resp) = apply_ifs(req, scope) {
            return (resp, logger);
        }
        if req.uri != before {
            uri = req.uri.clone();
            internal = true;
            continue;
        }
        if let Some(r) = &scope.returns {
            return (build_return(r, req), logger);
        }
        let mut new_uri = uri.clone();
        match apply_rewrites(req, scope, &mut new_uri) {
            RwOutcome::Done => {
                if new_uri != uri {
                    uri = new_uri;
                    req.uri = uri.clone();
                }
            }
            RwOutcome::Last => {
                uri = new_uri;
                req.uri = uri.clone();
                internal = true;
                continue;
            }
            RwOutcome::Respond(r) => return (r, logger),
        }

        // ---------------------------------------------------------- access
        if !security::access_allowed(&scope.access, req.peer.ip()) {
            return (error_page_body(403), logger);
        }
        if let Some(auth) = &scope.auth_basic {
            if auth.file.as_os_str().is_empty() {
                // Misconfigured auth is treated as disabled.
            } else if !check_basic_auth(rt, req, &auth.file) {
                return (unauthorized(&auth.realm), logger);
            }
        }
        for lr in &scope.limit_reqs {
            if let Some(limiter) = rt.rate_limiters.get(&lr.zone) {
                let key = expand(&limiter.key, req);
                if !limiter.limiter.check(&key, lr.burst) {
                    return (error_page_body(503), logger);
                }
            }
        }
        for lc in &scope.limit_conns {
            if let Some(limiter) = rt.conn_limiters.get(&lc.zone) {
                let key = expand(&limiter.key, req);
                match limiter.limiter.acquire(key, lc.limit) {
                    Some(g) => guards.push(g),
                    None => return (error_page_body(503), logger),
                }
            }
        }

        // --------------------------------------------------------- content
        let pass = req
            .if_proxy_pass
            .clone()
            .or_else(|| scope.proxy.pass.clone());
        let mut resp = if let Some(pass) = pass {
            proxy::proxy(
                rt,
                req,
                body.take().unwrap_or_else(empty),
                on_upgrade.take(),
                &pass,
                scope,
                &m.prefix,
                &m.matcher,
            )
            .await
        } else if let Some(tf) = &scope.try_files {
            match static_file::try_files(req, scope, &m.prefix, &tf.items).await {
                static_file::TryFilesResult::File(path) => match tokio::fs::metadata(&path).await {
                    Ok(meta) => {
                        static_file::serve_file(req, &path, &meta, &rt.types, &rt.default_type)
                            .await
                    }
                    Err(_) => error_page_body(404),
                },
                static_file::TryFilesResult::Dir(path) => {
                    static_file::serve_dir(
                        req,
                        req.uri.path(),
                        &path,
                        scope,
                        &rt.types,
                        &rt.default_type,
                    )
                    .await
                }
                static_file::TryFilesResult::Redirect(target) => {
                    let Some(new_uri) = build_uri(&target, req) else {
                        return (error_page_body(500), logger);
                    };
                    uri = new_uri;
                    req.uri = uri.clone();
                    internal = true;
                    continue;
                }
                static_file::TryFilesResult::Status(code) => error_page_body(code),
                static_file::TryFilesResult::None => error_page_body(404),
            }
        } else {
            static_file::serve(
                req,
                scope,
                &rt.types,
                &rt.default_type,
                &m.prefix,
                &m.matcher,
            )
            .await
        };

        // ------------------------------------------------------ error_page
        let status = resp.status().as_u16();
        if let Some(ep) = scope.error_pages.iter().find(|e| e.codes.contains(&status)) {
            if !in_error_page && hops < 8 {
                if ep.target.starts_with("http://") || ep.target.starts_with("https://") {
                    let mut r = status_response(302);
                    if let Ok(v) = HeaderValue::from_str(&ep.target) {
                        r.headers_mut().insert(LOCATION, v);
                    }
                    resp = r;
                } else {
                    if let Some(code) = ep.override_status {
                        override_status = Some(code);
                    } else {
                        // nginx keeps the original error status unless `=code` is given.
                        override_status.get_or_insert(status);
                    }
                    let Some(new_uri) = build_uri(&ep.target, req) else {
                        return (resp, logger);
                    };
                    uri = new_uri;
                    req.uri = uri.clone();
                    internal = true;
                    in_error_page = true;
                    continue;
                }
            }
        }

        filter::apply(rt, req, &mut resp, scope, override_status);
        drop(guards);
        return (resp, logger);
    }
}

fn build_uri(target: &str, req: &ReqState) -> Option<Uri> {
    let expanded = expand(target, req);
    expanded.parse::<Uri>().ok()
}

fn apply_ifs(req: &mut ReqState, scope: &ScopeConf) -> Option<Response<RixBody>> {
    for c in &scope.ifs {
        if !matches_cond(&c.cond, req) {
            continue;
        }
        for action in &c.actions {
            match action {
                IfAction::Return(r) => return Some(build_return(r, req)),
                IfAction::AddHeader(h) => req.if_headers.push(h.clone()),
                IfAction::ProxyPass(p) => req.if_proxy_pass = Some(Arc::clone(p)),
                IfAction::Set { name, value } => {
                    let v = expand(value, &*req);
                    req.map_values.insert(name.clone(), v);
                }
                IfAction::Rewrite(rw) => {
                    if let Some(resp) = apply_one_rewrite(req, rw) {
                        return Some(resp);
                    }
                }
            }
        }
    }
    None
}

fn matches_cond(cond: &IfCond, req: &ReqState) -> bool {
    let left = expand(&cond.left, req);
    match &cond.op {
        IfOp::Truthy => !left.is_empty() && left != "0",
        IfOp::Eq => left == expand(cond.right.as_deref().unwrap_or(""), req),
        IfOp::Ne => left != expand(cond.right.as_deref().unwrap_or(""), req),
        IfOp::Regex(re) => re.is_match(&left),
        IfOp::NotRegex(re) => !re.is_match(&left),
    }
}

fn apply_one_rewrite(req: &mut ReqState, rw: &RewriteConf) -> Option<Response<RixBody>> {
    let path = req.uri.path().to_string();
    let expanded = rix_core::rewrite::expand_replacement(&rw.regex, &rw.replacement, &path)?;
    let expanded = expand(&expanded, req);
    if expanded.starts_with("http://") || expanded.starts_with("https://") {
        let mut r = status_response(if rw.flag == RewriteFlag::Permanent {
            301
        } else {
            302
        });
        if let Ok(v) = HeaderValue::from_str(&expanded) {
            r.headers_mut().insert(LOCATION, v);
        }
        return Some(r);
    }
    if let Ok(u) = expanded.parse::<Uri>() {
        req.uri = u;
    }
    None
}

fn apply_rewrites(req: &mut ReqState, scope: &ScopeConf, uri: &mut Uri) -> RwOutcome {
    for rw in &scope.rewrites {
        let path = uri.path().to_string();
        let Some(expanded) =
            rix_core::rewrite::expand_replacement(&rw.regex, &rw.replacement, &path)
        else {
            continue;
        };
        let expanded = expand(&expanded, req);
        let is_external = expanded.starts_with("http://") || expanded.starts_with("https://");
        match rw.flag {
            RewriteFlag::Redirect | RewriteFlag::Permanent => {
                let mut r = status_response(if rw.flag == RewriteFlag::Permanent {
                    301
                } else {
                    302
                });
                if let Ok(v) = HeaderValue::from_str(&expanded) {
                    r.headers_mut().insert(LOCATION, v);
                }
                return RwOutcome::Respond(r);
            }
            _ if is_external => {
                let mut r = status_response(302);
                if let Ok(v) = HeaderValue::from_str(&expanded) {
                    r.headers_mut().insert(LOCATION, v);
                }
                return RwOutcome::Respond(r);
            }
            RewriteFlag::Last => {
                if let Ok(u) = expanded.parse::<Uri>() {
                    *uri = u;
                    req.uri = uri.clone();
                    return RwOutcome::Last;
                }
                return RwOutcome::Done;
            }
            RewriteFlag::Break | RewriteFlag::None => {
                if let Ok(u) = expanded.parse::<Uri>() {
                    *uri = u;
                    req.uri = uri.clone();
                }
                if rw.flag == RewriteFlag::Break {
                    return RwOutcome::Done;
                }
            }
        }
    }
    RwOutcome::Done
}

/// Declared request body length, when the client sent a valid
/// `Content-Length`. Hyper has already validated the header syntax.
fn declared_content_length(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.trim().parse().ok())
}

/// Reject an oversized request body for a response produced without a handler
/// reading the body (ACME challenge, unknown virtual host, plugin short
/// response).
///
/// A declared `Content-Length` decides immediately, so a slow upload never
/// delays the response. Only a body without a length (chunked / HTTP/2) is
/// read to detect an oversized stream.
async fn early_body_too_large(
    headers: &HeaderMap,
    body: &mut Option<RixBody>,
    limit: u64,
) -> bool {
    if limit == 0 {
        return false;
    }
    if let Some(cl) = declared_content_length(headers) {
        return cl > limit;
    }
    read_oversize(headers, body.take(), limit).await
}

/// Read an unread request body until it ends or exceeds `limit`.
///
/// Bodies with a declared `Content-Length` are not read: the header already
/// decided their size, and waiting for a slow upload would delay the response.
/// The read is bounded by [`BODY_DRAIN_TIMEOUT`]; on timeout or a transport
/// error the body seen so far was within the limit and the response goes out
/// unchanged.
async fn read_oversize(headers: &HeaderMap, body: Option<RixBody>, limit: u64) -> bool {
    if limit == 0 || declared_content_length(headers).is_some() {
        return false;
    }
    let Some(body) = body else {
        return false;
    };
    let limited = super::body::limit_body(body, limit);
    match tokio::time::timeout(BODY_DRAIN_TIMEOUT, limited.collect()).await {
        Ok(Err(e)) => super::body::is_body_too_large(&*e),
        _ => false,
    }
}

/// `client_max_body_size` in effect for this scope. Location/server values win
/// (they already carry inherited settings); otherwise nginx's 1 MiB default.
fn effective_body_limit(rt: &HttpRuntime, scope: &rix_core::config::ScopeConf) -> u64 {
    scope
        .client_max_body_size
        .or(rt.http.scope.client_max_body_size)
        .unwrap_or(1 << 20)
}

fn build_return(r: &ReturnConf, req: &ReqState) -> Response<RixBody> {
    let body = r.body.as_ref().map(|b| expand(b, req)).unwrap_or_default();
    let status = r.status;
    let mut resp = if !status_allows_body(status) {
        status_response(status)
    } else if (300..400).contains(&status) {
        let mut resp = status_response(status);
        if !body.is_empty() {
            let location = if body.starts_with('/') || body.starts_with("http") {
                body.clone()
            } else {
                format!("/{body}")
            };
            if let Ok(v) = HeaderValue::from_str(&location) {
                resp.headers_mut().insert(LOCATION, v);
            }
        }
        resp
    } else {
        let ctype = if body.trim_start().starts_with('<') {
            "text/html; charset=utf-8"
        } else {
            "text/plain; charset=utf-8"
        };
        super::body::text_response(status, body.clone(), ctype)
    };
    if let Ok(code) = StatusCode::from_u16(status) {
        *resp.status_mut() = code;
    }
    resp
}

fn check_basic_auth(rt: &Arc<HttpRuntime>, req: &mut ReqState, file: &std::path::Path) -> bool {
    let Some(auth) = req.header_str("authorization").map(str::to_string) else {
        return false;
    };
    let Some(encoded) = auth
        .strip_prefix("Basic ")
        .or_else(|| auth.strip_prefix("basic "))
    else {
        return false;
    };
    use base64::Engine;
    let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(encoded.trim()) else {
        return false;
    };
    let Ok(text) = String::from_utf8(raw) else {
        return false;
    };
    let Some((user, pass)) = text.split_once(':') else {
        return false;
    };
    let Some(htpasswd) = rt.htpasswd.get(file) else {
        return false;
    };
    if htpasswd.verify(user, pass) {
        req.remote_user = user.to_string();
        true
    } else {
        false
    }
}

fn unauthorized(realm: &str) -> Response<RixBody> {
    let mut resp = error_page_body(401);
    if let Ok(v) = HeaderValue::from_str(&format!("Basic realm=\"{realm}\"")) {
        resp.headers_mut().insert(http::header::WWW_AUTHENTICATE, v);
    }
    resp
}

fn referer_ok(conf: &rix_core::config::RefererConf, req: &ReqState) -> bool {
    security::referer_allowed(
        conf,
        req.header_str("referer"),
        &req.host(),
        &req.server.conf.names,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin::PluginRegistry;
    use bytes::Bytes;
    use rix_core::config::{GzipConfig, HttpConf, ListenConf, LogLevel, ServerConf, ServerName};
    use rix_log::ErrorLog;

    const LIMIT: u64 = 16;

    fn runtime(port: u16) -> Arc<HttpRuntime> {
        let scope = ScopeConf {
            client_max_body_size: Some(LIMIT),
            ..Default::default()
        };
        let server = ServerConf {
            id: 0,
            listens: vec![ListenConf {
                addr: "127.0.0.1".parse().unwrap(),
                port,
                ssl: false,
                http2: false,
                quic: false,
                default_server: false,
                reuseport: false,
                udp: false,
                proxy_protocol: false,
            }],
            names: vec![ServerName::Exact("example.com".into())],
            ssl: None,
            ssl_protocols: vec![],
            scope,
            locations: vec![],
            plugin_directives: vec![],
            display_name: "example.com".into(),
        };
        let http = HttpConf {
            scope: rix_core::config::ScopeConf {
                client_max_body_size: Some(LIMIT),
                ..Default::default()
            },
            servers: vec![Arc::new(server)],
            upstreams: Default::default(),
            log_formats: Default::default(),
            limit_req_zones: Default::default(),
            limit_conn_zones: Default::default(),
            maps: vec![],
            types: Default::default(),
            gzip: GzipConfig::default(),
            http2_max_concurrent_streams: 128,
            default_type: "text/plain".into(),
            plugins: vec![],
        };
        crate::runtime::build_http_runtime(
            Arc::new(http),
            PluginRegistry::empty(),
            ErrorLog::stderr(LogLevel::Error),
            std::path::Path::new("/tmp"),
        )
        .expect("build runtime")
    }

    fn input(port: u16, method: Method, uri: &str, headers: HeaderMap) -> ReqInput {
        ReqInput {
            method,
            uri: uri.parse().unwrap(),
            version: Version::HTTP_11,
            headers,
            peer: "127.0.0.1:5555".parse().unwrap(),
            local: std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            scheme: "http",
            conn_id: 1,
            conn_requests: 1,
        }
    }

    async fn status(rt: Arc<HttpRuntime>, input: ReqInput, body: RixBody) -> u16 {
        handle(rt, input, body, None).await.status().as_u16()
    }

    #[tokio::test]
    async fn acme_challenge_rejects_oversized_body() {
        crate::acme::set_test_challenge("tok413", "tok413.thumb");
        let rt = runtime(9101);
        let path = "/.well-known/acme-challenge/tok413";

        assert_eq!(
            status(
                Arc::clone(&rt),
                input(9101, Method::GET, path, HeaderMap::new()),
                super::super::body::full(Bytes::new()),
            )
            .await,
            200
        );

        // Declared length over the limit: rejected without reading the body.
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("64"));
        assert_eq!(
            status(
                Arc::clone(&rt),
                input(9101, Method::GET, path, headers),
                super::super::body::full(vec![b'x'; 64]),
            )
            .await,
            413
        );

        // Length-less (chunked / HTTP/2) body over the limit is read and rejected.
        assert_eq!(
            status(
                Arc::clone(&rt),
                input(9101, Method::GET, path, HeaderMap::new()),
                super::super::body::full(vec![b'x'; 64]),
            )
            .await,
            413
        );
        crate::acme::clear_test_challenge("tok413");
    }

    #[tokio::test]
    async fn unknown_server_rejects_oversized_body() {
        let rt = runtime(9102);
        // Port 9199 has no server block, so the request takes the 404 path.
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("8"));
        assert_eq!(
            status(
                Arc::clone(&rt),
                input(9199, Method::POST, "/", headers),
                super::super::body::full(vec![b'x'; 8]),
            )
            .await,
            404
        );

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("64"));
        assert_eq!(
            status(
                Arc::clone(&rt),
                input(9199, Method::POST, "/", headers),
                super::super::body::full(vec![b'x'; 64]),
            )
            .await,
            413
        );
    }
}
