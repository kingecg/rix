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
    wrap_logged(handle_inner(rt, input, Some(body), None, false, on_upgrade).await)
}

/// Run the pipeline without attaching the access-log callback to the body.
///
/// The plaintext fast path needs to inspect the body before committing to a
/// response; it logs through [`PendingLog`] once `sendfile` finishes, and drops
/// the result untouched when it falls back to hyper (which would log again).
pub async fn handle_finished(rt: Arc<HttpRuntime>, input: ReqInput) -> Finished {
    handle_inner(rt, input, Some(super::body::empty()), None, false, None).await
}

/// Access-log entry deferred until the body has been written.
pub struct PendingLog {
    req: ReqState,
    logger: Arc<rix_log::AccessLogger>,
}

impl PendingLog {
    pub fn finish(mut self, body_bytes: u64) {
        self.req.body_bytes_sent = body_bytes;
        self.req.bytes_sent = body_bytes + 128;
        self.logger.log(&self.req);
    }
}

pub struct Finished {
    pub resp: Response<RixBody>,
    pub log: PendingLog,
}

fn wrap_logged(finished: Finished) -> Response<RixBody> {
    let Finished { mut resp, log } = finished;
    let body = std::mem::replace(resp.body_mut(), super::body::empty());
    *resp.body_mut() = super::body::with_on_end(body, move |bytes| log.finish(bytes));
    resp
}

/// Run the normal response pipeline for a request whose body was already
/// rejected as too large (for protocols that stop reading early, like HTTP/3).
pub async fn handle_body_too_large(rt: Arc<HttpRuntime>, input: ReqInput) -> Response<RixBody> {
    // The limit that rejected the body came from the matched location, so the
    // 413 is rendered with that location's error_page/add_header as well.
    wrap_logged(
        handle_inner(rt, input, None, Some(error_page_body(413)), true, None).await,
    )
}

async fn handle_inner(
    rt: Arc<HttpRuntime>,
    input: ReqInput,
    body: Option<RixBody>,
    pre: Option<Response<RixBody>>,
    pre_matches_location: bool,
    on_upgrade: Option<OnUpgrade>,
) -> Finished {
    let mut leftover = body;
    // ACME HTTP-01 validation is answered before plugin/location processing so
    // it works even while the certificate for the domain is still pending.
    let acme_challenge = if input.method == Method::GET {
        crate::acme::challenge_response(input.uri.path())
    } else {
        None
    };
    let host = input
        .headers
        .get(http::header::HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
        .unwrap_or_default();
    let matched = rt.router.select_server(input.local.port(), &host);
    // A port without any server block still gets the http-level scope, so its
    // error_page, filters, plugins and access log also run.
    let server = matched.clone().unwrap_or_else(|| Arc::clone(&rt.fallback));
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
    let (mut resp, logger) = if let Some(pre) = pre {
        serve(
            &rt,
            &mut req,
            &mut leftover,
            None,
            Some(pre),
            pre_matches_location,
        )
        .await
    } else if let Some(key_authorization) = acme_challenge {
        let limit = effective_body_limit(&rt, &req.server.conf.scope);
        let pre = if early_body_too_large(&req.headers, &mut leftover, limit).await {
            error_page_body(413)
        } else {
            super::body::text_response(200, key_authorization, "text/plain")
        };
        serve(&rt, &mut req, &mut leftover, on_upgrade, Some(pre), false).await
    } else if matched.is_none() {
        let limit = effective_body_limit(&rt, &req.server.conf.scope);
        let pre = if early_body_too_large(&req.headers, &mut leftover, limit).await {
            error_page_body(413)
        } else {
            error_page_body(404)
        };
        serve(&rt, &mut req, &mut leftover, on_upgrade, Some(pre), false).await
    } else {
        apply_maps(&rt, &mut req);
        if let Some(short) = rt.plugins.on_request(&mut req) {
            // The plugin answers before location matching, so the server scope's
            // body limit applies to the unread request body.
            let limit = effective_body_limit(&rt, &req.server.conf.scope);
            let pre = if early_body_too_large(&req.headers, &mut leftover, limit).await {
                error_page_body(413)
            } else {
                super::body::text_response(short.status, short.body, &short.content_type)
            };
            serve(&rt, &mut req, &mut leftover, on_upgrade, Some(pre), false).await
        } else {
            serve(&rt, &mut req, &mut leftover, on_upgrade, None, false).await
        }
    };

    rt.plugins.on_response(&mut req, &mut resp);
    req.status = resp.status().as_u16();
    req.request_time = Some(req.start.elapsed());
    // `body_bytes_sent` can only be known once the body has actually been sent
    // (gzip removes Content-Length; proxy responses stream), so the access log
    // entry is written when the body finishes.
    Finished {
        resp,
        log: PendingLog { req, logger },
    }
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
    on_upgrade: Option<OnUpgrade>,
    mut pending: Option<Response<RixBody>>,
    pending_matches_location: bool,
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
    // The request body is wrapped once, with a limit that each location match
    // may tighten or relax (nginx applies the limit of the location that reads
    // the body, and an internal redirect can move to a looser one).
    let mut limit_handle: Option<super::body::LimitHandle> = None;

    'serve: loop {
        hops += 1;
        if hops > 12 {
            return (error_page_body(500), logger);
        }
        let server = Arc::clone(&req.server);
        let scope: &ScopeConf;
        let mut resp: Response<RixBody>;
        if let Some(r) = pending.take() {
            // A response produced before location matching (plugin short
            // response, ACME challenge, unknown server, protocol-level 413).
            // It still goes through error_page and filters. A protocol-level
            // 413 was produced from the matched location's limit, so it is
            // rendered with that location's scope as well.
            if pending_matches_location {
                let m = rt.router.match_location(&server, uri.path());
                if m.internal && !internal {
                    return (error_page_body(404), logger);
                }
                if let Some(loc) = m.location {
                    logger = loc.access_log.clone();
                }
                scope = m.scope;
            } else {
                scope = &server.conf.scope;
            }
            resp = r;
        } else {
            let m = rt.router.match_location(&server, uri.path());
            if m.internal && !internal {
                return (error_page_body(404), logger);
            }
            if let Some(loc) = m.location {
                logger = loc.access_log.clone();
            }
            scope = m.scope;
            // An internal redirect re-matches the location, so a proxy target
            // chosen by a previous location's `if` must not leak into this one.
            req.if_proxy_pass = None;
            let file_cache: Option<Arc<crate::http::file_cache::FileCache>> = m
                .location
                .and_then(|l| l.file_cache.clone())
                .or_else(|| server.file_cache.clone());

            resp = 'handle: {
                // Request body size is rejected before any rewrite/handler phase
                // runs, mirroring nginx's request-header processing. The
                // effective limit is the scope's own setting (locations inherit
                // server and http values at config time) with the http-level
                // default as fallback; a body without `Content-Length`
                // (chunked / HTTP2) is wrapped so the limit also applies while
                // streaming. An internal redirect to a stricter location wraps
                // again with the tighter limit.
                // An internal error_page redirect re-runs location matching but
                // must not reject the request again for its body size.
                let limit = effective_body_limit(rt, scope);
                if !in_error_page {
                    if limit > 0 {
                        if let Some(cl) = req
                            .header_str("content-length")
                            .and_then(|v| v.parse::<u64>().ok())
                        {
                            if cl > limit {
                                break 'handle error_page_body(413);
                            }
                        }
                    }
                    match &limit_handle {
                        // Internal redirect to a looser or stricter location:
                        // the single wrapper follows the current scope.
                        Some(handle) => handle.set(limit),
                        None => {
                            if let Some(b) = body.take() {
                                let (b, handle) = super::body::limit_body_shared(b, limit);
                                *body = Some(b);
                                limit_handle = Some(handle);
                            }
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
                        break 'handle resp;
                    }
                    if req.uri != before {
                        uri = req.uri.clone();
                        continue 'serve;
                    }
                    let mut srv_uri = uri.clone();
                    match apply_rewrites(req, sscope, &mut srv_uri) {
                        RwOutcome::Done => {
                            if srv_uri != uri {
                                uri = srv_uri;
                                req.uri = uri.clone();
                                internal = true;
                                continue 'serve;
                            }
                        }
                        RwOutcome::Last => {
                            uri = srv_uri;
                            req.uri = uri.clone();
                            internal = true;
                            continue 'serve;
                        }
                        RwOutcome::Respond(r) => break 'handle r,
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
                    break 'handle resp;
                }
                if req.uri != before {
                    uri = req.uri.clone();
                    internal = true;
                    continue 'serve;
                }
                if let Some(r) = &scope.returns {
                    break 'handle build_return(r, req);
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
                        continue 'serve;
                    }
                    RwOutcome::Respond(r) => break 'handle r,
                }

                // ------------------------------------------------------ access
                if !security::access_allowed(&scope.access, req.peer.ip()) {
                    break 'handle error_page_body(403);
                }
                if let Some(auth) = &scope.auth_basic {
                    if auth.file.as_os_str().is_empty() {
                        // Misconfigured auth is treated as disabled.
                    } else if !check_basic_auth(rt, req, &auth.file) {
                        break 'handle unauthorized(&auth.realm);
                    }
                }
                for lr in &scope.limit_reqs {
                    if let Some(limiter) = rt.rate_limiters.get(&lr.zone) {
                        let key = expand(&limiter.key, req);
                        if !limiter.limiter.check(&key, lr.burst) {
                            break 'handle error_page_body(503);
                        }
                    }
                }
                for lc in &scope.limit_conns {
                    if let Some(limiter) = rt.conn_limiters.get(&lc.zone) {
                        let key = expand(&limiter.key, req);
                        match limiter.limiter.acquire(key, lc.limit) {
                            Some(g) => guards.push(g),
                            None => break 'handle error_page_body(503),
                        }
                    }
                }

                // ----------------------------------------------------- content
                let pass = req
                    .if_proxy_pass
                    .clone()
                    .or_else(|| scope.proxy.pass.clone());
                if let Some(pass) = pass {
                    let buffered = match buffer_undeclared_body(req, body.take(), limit).await {
                        Ok(b) => b,
                        Err(()) => break 'handle error_page_body(413),
                    };
                    proxy::proxy(
                        rt,
                        req,
                        buffered.unwrap_or_else(empty),
                        on_upgrade.take(),
                        &pass,
                        scope,
                        &m.prefix,
                        &m.matcher,
                    )
                    .await
                } else if let Some(tf) = &scope.try_files {
                    match static_file::try_files(
                        req,
                        scope,
                        &m.prefix,
                        &tf.items,
                        file_cache.as_deref(),
                    )
                    .await
                    {
                        static_file::TryFilesResult::File(path) => {
                            static_file::serve_file(
                                req,
                                &path,
                                file_cache.as_deref(),
                                &rt.types,
                                &rt.default_type,
                            )
                            .await
                        }
                        static_file::TryFilesResult::Dir(path) => {
                            static_file::serve_dir(
                                req,
                                req.uri.path(),
                                &path,
                                scope,
                                &rt.types,
                                &rt.default_type,
                                file_cache.as_deref(),
                            )
                            .await
                        }
                        static_file::TryFilesResult::Redirect(target) => {
                            let Some(new_uri) = build_uri(&target, req) else {
                                break 'handle error_page_body(500);
                            };
                            uri = new_uri;
                            req.uri = uri.clone();
                            internal = true;
                            continue 'serve;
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
                        file_cache.as_deref(),
                    )
                    .await
                }
            };
        }

        // Handlers that do not read the request body (static files, `return`,
        // ...) still have to reject oversized streaming bodies with 413. The
        // probe reads only what is already buffered/arriving: if the upload is
        // still in flight the response goes out immediately and the rest of the
        // body is drained in the background, so a slow client cannot delay it.
        if limit_handle.is_some() && body.is_some() {
            match inspect_body(&req.headers, body.take(), BODY_LIMIT_PROBE).await {
                BodyCheck::Oversize => resp = error_page_body(413),
                BodyCheck::Pending(rest) => spawn_body_drain(rest),
                BodyCheck::Clean => {}
            }
        }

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
                    continue 'serve;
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

/// How long the 413 probe waits for a body without `Content-Length` before
/// letting the response go out; the rest of the body is then drained in the
/// background so a slow upload cannot delay the response.
const BODY_LIMIT_PROBE: std::time::Duration = std::time::Duration::from_millis(500);

enum BodyCheck {
    Clean,
    Oversize,
    /// The body is still arriving; the remainder must be drained later.
    Pending(RixBody),
}

/// Reject an oversized request body for a response produced without a handler
/// reading the body (ACME challenge, unknown virtual host, plugin short
/// response).
///
/// A declared `Content-Length` decides immediately, so a slow upload never
/// delays the response. Only a body without a length (chunked / HTTP/2) is
/// probed, and only for a short window; anything still in flight is drained in
/// the background instead of blocking the response.
async fn early_body_too_large(headers: &HeaderMap, body: &mut Option<RixBody>, limit: u64) -> bool {
    if limit == 0 {
        return false;
    }
    if let Some(cl) = declared_content_length(headers) {
        return cl > limit;
    }
    let Some(b) = body.take() else {
        return false;
    };
    let wrapped = super::body::limit_body(b, limit);
    match inspect_body(headers, Some(wrapped), BODY_LIMIT_PROBE).await {
        BodyCheck::Oversize => true,
        BodyCheck::Pending(rest) => {
            spawn_body_drain(rest);
            false
        }
        BodyCheck::Clean => false,
    }
}

/// Read the unread request body only while it keeps arriving and the probe
/// deadline holds. Bodies with a declared `Content-Length` are not read: the
/// header already decided their size.
async fn inspect_body(
    headers: &HeaderMap,
    body: Option<RixBody>,
    probe: std::time::Duration,
) -> BodyCheck {
    if declared_content_length(headers).is_some() {
        return BodyCheck::Clean;
    }
    let Some(mut body) = body else {
        return BodyCheck::Clean;
    };
    let deadline = tokio::time::Instant::now() + probe;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return BodyCheck::Pending(body);
        }
        match tokio::time::timeout(remaining, body.frame()).await {
            Err(_) => return BodyCheck::Pending(body),
            Ok(None) => return BodyCheck::Clean,
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(e))) => {
                return if super::body::is_body_too_large(&*e) {
                    BodyCheck::Oversize
                } else {
                    BodyCheck::Clean
                };
            }
        }
    }
}

/// Buffer a proxied request body whose size is not declared.
///
/// nginx buffers proxied request bodies by default (`proxy_request_buffering`
/// on) and enforces `client_max_body_size` before the upstream is contacted.
/// Without that, a backend answering before the body has been forwarded would
/// let an oversized chunked upload through. Bodies that declare a
/// `Content-Length` are already checked against the limit and keep streaming,
/// as do requests with `client_max_body_size 0`.
async fn buffer_undeclared_body(
    req: &ReqState,
    body: Option<RixBody>,
    limit: u64,
) -> Result<Option<RixBody>, ()> {
    let Some(body) = body else {
        return Ok(None);
    };
    if limit == 0 || declared_content_length(&req.headers).is_some() {
        return Ok(Some(body));
    }
    match body.collect().await {
        Ok(collected) => Ok(Some(super::body::full(collected.to_bytes()))),
        Err(e) if super::body::is_body_too_large(&*e) => Err(()),
        // A truncated or malformed upload forwards as an empty body, matching
        // how the 413 probe treats non-limit read errors.
        Err(_) => Ok(None),
    }
}

/// Consume an unread body in the background so a keep-alive connection is not
/// stalled by data the handler ignored.
fn spawn_body_drain(body: RixBody) {    tokio::spawn(async move {
        let _ = tokio::time::timeout(BODY_DRAIN_TIMEOUT, async move {
            let mut body = body;
            while let Some(frame) = body.frame().await {
                if frame.is_err() {
                    break;
                }
            }
        })
        .await;
    });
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
        runtime_with(
            port,
            ScopeConf {
                client_max_body_size: Some(LIMIT),
                ..Default::default()
            },
        )
    }

    fn runtime_with(port: u16, scope: ScopeConf) -> Arc<HttpRuntime> {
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
            scope: scope.clone(),
            locations: vec![],
            plugin_directives: vec![],
            display_name: "example.com".into(),
        };
        let http = HttpConf {
            scope: scope.clone(),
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
    async fn early_413_goes_through_error_page_and_filter() {
        use rix_core::config::{ErrorPageConf, HeaderOp};
        crate::acme::set_test_challenge("tok413ep", "tok413ep.thumb");
        let rt = runtime_with(
            9103,
            ScopeConf {
                client_max_body_size: Some(LIMIT),
                error_pages: vec![ErrorPageConf {
                    codes: vec![413],
                    target: "http://example.com/too-large".into(),
                    override_status: None,
                }],
                add_headers: vec![HeaderOp {
                    name: "X-Filtered".into(),
                    value: "yes".into(),
                    always: true,
                }],
                ..Default::default()
            },
        );

        // ACME challenge path.
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("64"));
        let resp = handle(
            Arc::clone(&rt),
            input(
                9103,
                Method::GET,
                "/.well-known/acme-challenge/tok413ep",
                headers,
            ),
            super::super::body::full(vec![b'x'; 64]),
            None,
        )
        .await;
        assert_eq!(resp.status().as_u16(), 302);
        assert_eq!(
            resp.headers().get(LOCATION).unwrap(),
            "http://example.com/too-large"
        );
        assert_eq!(resp.headers().get("x-filtered").unwrap(), "yes");

        // Unknown-server path uses the http-level scope (fallback server).
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_LENGTH, HeaderValue::from_static("64"));
        let resp = handle(
            Arc::clone(&rt),
            input(9199, Method::POST, "/", headers),
            super::super::body::full(vec![b'x'; 64]),
            None,
        )
        .await;
        assert_eq!(resp.status().as_u16(), 302);
        assert_eq!(resp.headers().get("x-filtered").unwrap(), "yes");
        crate::acme::clear_test_challenge("tok413ep");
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
