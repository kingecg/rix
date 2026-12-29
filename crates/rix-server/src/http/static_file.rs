//! Static file serving: root/alias mapping, index, autoindex, validators,
//! conditional requests and single-range support.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use bytes::Bytes;
use futures_util::TryStreamExt;
use http::header::{
    ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, LAST_MODIFIED, LOCATION,
};
use http::{HeaderValue, Response, StatusCode};
use http_body_util::StreamBody;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::ReaderStream;

use rix_core::config::{LocationMatcher, ScopeConf};
use rix_core::http_util::{self, RangeSpec};
use rix_core::path::{decode_and_normalize, is_hidden, map_alias, map_root, strip_prefix};

use super::body::{error_page_body, full, status_response, RixBody};
use super::request::ReqState;

pub async fn serve(
    req: &mut ReqState,
    scope: &ScopeConf,
    types: &HashMap<String, String>,
    default_type: &str,
    prefix: &str,
    matcher: &LocationMatcher,
) -> Response<RixBody> {
    let raw_path = req.uri.path().to_string();
    let Some(norm) = decode_and_normalize(&raw_path) else {
        return error_page_body(400);
    };
    if is_hidden(&norm.path) {
        return error_page_body(403);
    }
    let mapped: Option<PathBuf> = if let Some(alias) = &scope.alias {
        if matches!(matcher, LocationMatcher::Regex | LocationMatcher::RegexCi) {
            None
        } else {
            Some(map_alias(alias, strip_prefix(&norm.path, prefix)))
        }
    } else {
        scope.root.as_ref().map(|root| map_root(root, &norm.path))
    };
    let Some(path) = mapped else {
        return error_page_body(404);
    };

    let meta = match tokio::fs::metadata(&path).await {
        Ok(m) => m,
        Err(_) => return error_page_body(404),
    };
    if meta.is_dir() {
        return serve_dir(req, &raw_path, &path, scope, types, default_type).await;
    }
    serve_file(req, &path, &meta, types, default_type).await
}

/// Serve a directory: redirect to a trailing-slash URI, then index or autoindex.
pub async fn serve_dir(
    req: &ReqState,
    raw_path: &str,
    path: &Path,
    scope: &ScopeConf,
    types: &HashMap<String, String>,
    default_type: &str,
) -> Response<RixBody> {
    if !raw_path.ends_with('/') {
        let mut target = format!("{raw_path}/");
        if let Some(q) = req.uri.query() {
            target.push('?');
            target.push_str(q);
        }
        let mut resp = status_response(301);
        if let Ok(v) = HeaderValue::from_str(&target) {
            resp.headers_mut().insert(LOCATION, v);
        }
        return resp;
    }
    let index = scope
        .index
        .clone()
        .unwrap_or_else(|| vec!["index.html".to_string()]);
    for name in index {
        let candidate = path.join(&name);
        if let Ok(m) = tokio::fs::metadata(&candidate).await {
            if m.is_file() {
                return serve_file(req, &candidate, &m, types, default_type).await;
            }
        }
    }
    if scope.autoindex == Some(true) {
        return autoindex(req, path).await;
    }
    error_page_body(403)
}

pub async fn serve_file(
    req: &ReqState,
    path: &Path,
    meta: &std::fs::Metadata,
    types: &HashMap<String, String>,
    default_type: &str,
) -> Response<RixBody> {
    let len = meta.len();
    let modified = meta.modified().ok();
    let etag = http_util::etag_for(meta);

    // Conditional requests
    if let Some(inm) = req.header_str("if-none-match") {
        if etag_matches(inm, &etag) {
            return not_modified(&etag, modified);
        }
    } else if let (Some(ims), Some(m)) = (req.header_str("if-modified-since"), modified) {
        if let Some(t) = http_util::parse_http_date(ims) {
            if m <= t + std::time::Duration::from_secs(1) {
                return not_modified(&etag, modified);
            }
        }
    }

    let ctype = content_type(path, types, default_type);
    let range = http_util::parse_range(req.header_str("range"), len);
    let (status, start, end) = match range {
        RangeSpec::Full => (200u16, 0u64, len.saturating_sub(1)),
        RangeSpec::Single { start, end } => (206, start, end),
        RangeSpec::Unsatisfiable => {
            let mut resp = status_response(416);
            resp.headers_mut().insert(
                CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{len}")).unwrap(),
            );
            return resp;
        }
    };
    let body_len = if len == 0 { 0 } else { end - start + 1 };

    let file = match tokio::fs::File::open(path).await {
        Ok(f) => f,
        Err(_) => return error_page_body(404),
    };
    let mut file = file;
    if start > 0 && file.seek(std::io::SeekFrom::Start(start)).await.is_err() {
        return error_page_body(500);
    }
    let reader = file.take(body_len);
    let body: RixBody = if req.method == http::Method::HEAD {
        full(Bytes::new())
    } else {
        http_body_util::BodyExt::boxed(http_body_util::BodyExt::map_err(
            StreamBody::new(ReaderStream::new(reader).map_ok(http_body::Frame::data)),
            |e| Box::new(e) as super::body::BoxError,
        ))
    };

    let mut resp = Response::new(body);
    *resp.status_mut() = StatusCode::from_u16(status).unwrap();
    let h = resp.headers_mut();
    h.insert(CONTENT_TYPE, HeaderValue::from_str(&ctype).unwrap());
    h.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    h.insert(ETAG, HeaderValue::from_str(&etag).unwrap());
    if let Some(m) = modified {
        if let Ok(v) = HeaderValue::from_str(&http_util::http_date(m)) {
            h.insert(LAST_MODIFIED, v);
        }
    }
    if status == 206 {
        h.insert(
            CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {start}-{end}/{len}")).unwrap(),
        );
    }
    h.insert(
        CONTENT_LENGTH,
        HeaderValue::from_str(&body_len.to_string()).unwrap(),
    );
    resp
}

/// 304 response carrying the validators, so caches can revalidate.
fn not_modified(etag: &str, modified: Option<SystemTime>) -> Response<RixBody> {
    let mut resp = status_response(304);
    if let Ok(v) = HeaderValue::from_str(etag) {
        resp.headers_mut().insert(ETAG, v);
    }
    if let Some(m) = modified {
        if let Ok(v) = HeaderValue::from_str(&http_util::http_date(m)) {
            resp.headers_mut().insert(LAST_MODIFIED, v);
        }
    }
    resp
}

fn etag_matches(header: &str, etag: &str) -> bool {
    header.split(',').any(|v| {
        let v = v.trim();
        let v = v.strip_prefix("W/").unwrap_or(v);
        v == etag || v == "*"
    })
}

pub fn content_type(path: &Path, types: &HashMap<String, String>, default_type: &str) -> String {
    if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
        let ext = ext.to_ascii_lowercase();
        if let Some(t) = types.get(&ext) {
            return t.clone();
        }
        if let Some(g) = mime_guess::from_ext(&ext).first() {
            return g.essence_str().to_string();
        }
    }
    default_type.to_string()
}

async fn autoindex(req: &ReqState, dir: &Path) -> Response<RixBody> {
    let mut entries: Vec<(String, bool)> = Vec::new();
    let mut rd = match tokio::fs::read_dir(dir).await {
        Ok(rd) => rd,
        Err(_) => return error_page_body(403),
    };
    while let Ok(Some(entry)) = rd.next_entry().await {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type().await.map(|t| t.is_dir()).unwrap_or(false);
        entries.push((name, is_dir));
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    let mut html = String::from("<html><head><title>Index of ");
    html.push_str(&escape(req.uri.path()));
    html.push_str("</title></head><body><h1>Index of ");
    html.push_str(&escape(req.uri.path()));
    html.push_str("</h1><hr><pre><a href=\"../\">../</a>\n");
    for (name, is_dir) in entries {
        let suffix = if is_dir { "/" } else { "" };
        let display = format!("{name}{suffix}");
        html.push_str(&format!(
            "<a href=\"{}\">{}</a>\n",
            percent_encoding::utf8_percent_encode(&display, percent_encoding::NON_ALPHANUMERIC),
            escape(&display)
        ));
    }
    html.push_str("</pre><hr></body></html>");
    super::body::text_response(200, html, "text/html; charset=utf-8")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Try files in order; returns `(found_path, status_override)` or an internal
/// redirect target.
pub enum TryFilesResult {
    File(PathBuf),
    Dir(PathBuf),
    Redirect(String),
    Status(u16),
    None,
}

pub async fn try_files(
    req: &ReqState,
    scope: &ScopeConf,
    prefix: &str,
    items: &[String],
) -> TryFilesResult {
    use rix_core::vars::{expand, VarSource};
    if decode_and_normalize(req.uri.path()).is_none() {
        return TryFilesResult::None;
    }
    for (i, item) in items.iter().enumerate() {
        let expanded = expand(item, req as &dyn VarSource);
        let last = i == items.len() - 1;
        if last {
            if let Some(code) = expanded.strip_prefix('=') {
                return match code.parse::<u16>() {
                    Ok(c) => TryFilesResult::Status(c),
                    Err(_) => TryFilesResult::Status(404),
                };
            }
            return TryFilesResult::Redirect(expanded);
        }
        let candidate = expanded.trim_end_matches('/');
        let uri_part = if candidate.is_empty() { "/" } else { candidate };
        let Some(norm) = decode_and_normalize(uri_part) else {
            continue;
        };
        if is_hidden(&norm.path) {
            continue;
        }
        let fs_path = if let Some(alias) = &scope.alias {
            Some(map_alias(alias, strip_prefix(&norm.path, prefix)))
        } else {
            scope.root.as_ref().map(|r| map_root(r, &norm.path))
        };
        let Some(fs_path) = fs_path else { continue };
        if expanded.ends_with('/') {
            let index = scope
                .index
                .clone()
                .unwrap_or_else(|| vec!["index.html".to_string()]);
            for name in index {
                let cand = fs_path.join(&name);
                if tokio::fs::metadata(&cand)
                    .await
                    .map(|m| m.is_file())
                    .unwrap_or(false)
                {
                    return TryFilesResult::File(cand);
                }
            }
            // A directory match without an index file: let the static module
            // issue the trailing-slash redirect or render autoindex.
            if tokio::fs::metadata(&fs_path)
                .await
                .map(|m| m.is_dir())
                .unwrap_or(false)
            {
                return TryFilesResult::Dir(fs_path);
            }
        } else if tokio::fs::metadata(&fs_path)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return TryFilesResult::File(fs_path);
        }
    }
    TryFilesResult::None
}

/// Modify an existing `Last-Modified` time for the `expires` directive.
pub fn system_time_plus(base: SystemTime, secs: i64) -> SystemTime {
    if secs >= 0 {
        base + std::time::Duration::from_secs(secs as u64)
    } else {
        base - std::time::Duration::from_secs((-secs) as u64)
    }
}
