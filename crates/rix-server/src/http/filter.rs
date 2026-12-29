//! Response filters: `add_header`, `expires`, cookie rewriting, gzip, Server.

use std::sync::Arc;

use async_compression::tokio::bufread::GzipEncoder;
use async_compression::Level;
use futures_util::TryStreamExt;
use http::header::{
    CACHE_CONTROL, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_TYPE, ETAG, EXPIRES, LAST_MODIFIED,
    SERVER, SET_COOKIE, VARY,
};
use http::{HeaderValue, Response};
use http_body_util::{BodyExt, StreamBody};
use tokio_util::io::{ReaderStream, StreamReader};

use rix_core::config::{ExpiresConf, ScopeConf};
use rix_core::cookie::{add_flags, rewrite_domain, rewrite_path, SetCookie};
use rix_core::vars::expand;

use super::body::RixBody;
use super::request::ReqState;
use crate::runtime::HttpRuntime;

pub fn apply(
    rt: &Arc<HttpRuntime>,
    req: &mut ReqState,
    resp: &mut Response<RixBody>,
    scope: &ScopeConf,
    override_status: Option<u16>,
) {
    if let Some(code) = override_status {
        if let Ok(s) = http::StatusCode::from_u16(code) {
            *resp.status_mut() = s;
        }
    }
    let is_error = resp.status().is_client_error() || resp.status().is_server_error();
    let ops: Vec<_> = scope
        .add_headers
        .iter()
        .chain(req.if_headers.iter())
        .cloned()
        .collect();
    for op in ops {
        if is_error && !op.always {
            continue;
        }
        let value = expand(&op.value, req);
        if value.is_empty() {
            continue;
        }
        if let (Ok(name), Ok(val)) = (
            http::header::HeaderName::from_bytes(op.name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            resp.headers_mut().append(name, val);
        }
    }

    if let Some(exp) = scope.expires {
        apply_expires(exp, resp);
    }

    rewrite_cookies(resp, scope);

    maybe_gzip(req, resp, scope, rt);

    let tokens = scope.server_tokens.unwrap_or(true);
    let value = if tokens {
        HeaderValue::from_str(concat!("rix/", env!("CARGO_PKG_VERSION")))
            .unwrap_or(HeaderValue::from_static("rix"))
    } else {
        HeaderValue::from_static("rix")
    };
    resp.headers_mut().insert(SERVER, value);
}

fn apply_expires(exp: ExpiresConf, resp: &mut Response<RixBody>) {
    let now = std::time::SystemTime::now();
    match exp {
        ExpiresConf::Off => {}
        ExpiresConf::Epoch => {
            if let Ok(v) = HeaderValue::from_str(&rix_core::http_util::http_date(
                std::time::UNIX_EPOCH + std::time::Duration::from_secs(1),
            )) {
                resp.headers_mut().insert(EXPIRES, v);
            }
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        }
        ExpiresConf::Max => {
            let modified = resp
                .headers()
                .get(LAST_MODIFIED)
                .and_then(|v| v.to_str().ok())
                .and_then(rix_core::http_util::parse_http_date)
                .unwrap_or(now);
            let t = modified + std::time::Duration::from_secs(31_536_000);
            if let Ok(v) = HeaderValue::from_str(&rix_core::http_util::http_date(t)) {
                resp.headers_mut().insert(EXPIRES, v);
            }
            resp.headers_mut()
                .insert(CACHE_CONTROL, HeaderValue::from_static("max-age=31536000"));
        }
        ExpiresConf::Duration(secs) => {
            let t = if secs >= 0 {
                now + std::time::Duration::from_secs(secs as u64)
            } else {
                now - std::time::Duration::from_secs((-secs) as u64)
            };
            if let Ok(v) = HeaderValue::from_str(&rix_core::http_util::http_date(t)) {
                resp.headers_mut().insert(EXPIRES, v);
            }
            if let Ok(v) = HeaderValue::from_str(&format!("max-age={secs}")) {
                resp.headers_mut().insert(CACHE_CONTROL, v);
            }
        }
    }
}

fn rewrite_cookies(resp: &mut Response<RixBody>, scope: &ScopeConf) {
    let rules = &scope.proxy;
    if rules.cookie_domain.is_empty()
        && rules.cookie_path.is_empty()
        && rules.cookie_flags.is_empty()
    {
        return;
    }
    let values: Vec<String> = resp
        .headers()
        .get_all(SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok().map(str::to_string))
        .collect();
    if values.is_empty() {
        return;
    }
    resp.headers_mut().remove(SET_COOKIE);
    for raw in values {
        if let Some(mut c) = SetCookie::parse(&raw) {
            for (from, to) in &rules.cookie_domain {
                if to != "off" {
                    rewrite_domain(&mut c, from, to);
                }
            }
            for (from, to) in &rules.cookie_path {
                if to != "off" {
                    rewrite_path(&mut c, from, to);
                }
            }
            for (name, flags) in &rules.cookie_flags {
                let applies = match name {
                    Some(n) => {
                        if let Some(re) = n.strip_prefix('~') {
                            regex::Regex::new(re)
                                .map(|r| r.is_match(&c.name))
                                .unwrap_or(false)
                        } else {
                            *n == c.name
                        }
                    }
                    None => true,
                };
                if applies {
                    add_flags(&mut c, flags);
                }
            }
            if let Ok(v) = HeaderValue::from_str(&c.serialize()) {
                resp.headers_mut().append(SET_COOKIE, v);
            }
        } else if let Ok(v) = HeaderValue::from_str(&raw) {
            resp.headers_mut().append(SET_COOKIE, v);
        }
    }
}

fn maybe_gzip(
    req: &ReqState,
    resp: &mut Response<RixBody>,
    scope: &ScopeConf,
    _rt: &Arc<HttpRuntime>,
) {
    let g = scope.gzip.effective();
    if !g.on || req.method == http::Method::HEAD {
        return;
    }
    if resp.status() != http::StatusCode::OK {
        return;
    }
    if resp.headers().contains_key(CONTENT_ENCODING) {
        return;
    }
    let accepts = req
        .headers
        .get_all("accept-encoding")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| {
            v.split(',')
                .any(|part| part.trim().split(';').next().map(str::trim) == Some("gzip"))
        });
    if !accepts {
        return;
    }
    let ctype = resp
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    if !g.allows_type(&ctype) {
        return;
    }
    if let Some(len) = resp
        .headers()
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok())
    {
        if len < g.min_length {
            return;
        }
    }

    let placeholder = super::body::empty();
    let (parts, body) = std::mem::replace(resp, Response::new(placeholder)).into_parts();
    let stream = body.into_data_stream().map_err(std::io::Error::other);
    let reader = StreamReader::new(stream);
    let encoder = GzipEncoder::with_quality(reader, Level::Precise(g.comp_level as i32));
    let body: RixBody = http_body_util::BodyExt::boxed(http_body_util::BodyExt::map_err(
        StreamBody::new(ReaderStream::new(encoder).map_ok(http_body::Frame::data)),
        |e| Box::new(e) as super::body::BoxError,
    ));
    let mut new_resp = Response::from_parts(parts, body);
    new_resp.headers_mut().remove(CONTENT_LENGTH);
    new_resp
        .headers_mut()
        .insert(CONTENT_ENCODING, HeaderValue::from_static("gzip"));
    // The compressed representation differs from the identity one, so a strong
    // ETag would let caches/range requests mix them up.
    drop_etag(&mut new_resp);
    if g.vary {
        new_resp
            .headers_mut()
            .append(VARY, HeaderValue::from_static("Accept-Encoding"));
    }
    *resp = new_resp;
}

/// Remove the strong ETag when the representation is transformed.
pub fn drop_etag(resp: &mut Response<RixBody>) {
    resp.headers_mut().remove(ETAG);
}
