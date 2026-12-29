//! Request pipeline: vhost → location → rewrite → access → content → filter → log.

use std::net::SocketAddr;
use std::sync::Arc;

use http::header::LOCATION;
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
    // ACME HTTP-01 validation is answered before vhost/plugin processing so it
    // works even while the certificate for the domain is still pending.
    if input.method == Method::GET {
        if let Some(key_authorization) = crate::acme::challenge_response(input.uri.path()) {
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
    let mut leftover = Some(body);
    let mut applied_limit: Option<u64> = None;
    let (mut resp, logger) = if let Some(short) = rt.plugins.on_request(&mut req) {
        (
            super::body::text_response(short.status, short.body, &short.content_type),
            req.server.access_log.clone(),
        )
    } else {
        serve(&rt, &mut req, &mut leftover, &mut applied_limit, on_upgrade).await
    };

    // Handlers that do not read the request body (static files, `return`, ...)
    // still have to reject oversized streaming bodies with 413, so drain what is
    // left: the limiter wrapper stops reading at `limit + 1` bytes.
    if applied_limit.is_some() {
        if let Some(b) = leftover.take() {
            if let Ok(Err(e)) =
                tokio::time::timeout(std::time::Duration::from_secs(5), b.collect()).await
            {
                if crate::http::body::is_body_too_large(&*e) {
                    resp = error_page_body(413);
                }
            }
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
