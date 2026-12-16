//! Response body types and helpers.

use bytes::Bytes;
use http::{header, HeaderValue, Response, StatusCode};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use std::convert::Infallible;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type RixBody = BoxBody<Bytes, BoxError>;

pub fn empty() -> RixBody {
    Full::new(Bytes::new())
        .map_err(|e: Infallible| match e {})
        .boxed()
}

pub fn full(data: impl Into<Bytes>) -> RixBody {
    Full::new(data.into())
        .map_err(|e: Infallible| match e {})
        .boxed()
}

pub fn text_response(status: u16, body: impl Into<Bytes>, content_type: &str) -> Response<RixBody> {
    let body = body.into();
    let len = body.len();
    let mut resp = Response::new(full(body));
    *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    if let Ok(v) = HeaderValue::from_str(content_type) {
        resp.headers_mut().insert(header::CONTENT_TYPE, v);
    }
    resp.headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    resp
}

pub fn status_response(status: u16) -> Response<RixBody> {
    let mut resp = Response::new(empty());
    *resp.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    resp
}

pub fn error_page_body(status: u16) -> Response<RixBody> {
    let reason = StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("Error");
    let body = format!("<html><head><title>{status} {reason}</title></head><body><center><h1>{status} {reason}</h1></center><hr><center>rix</center></body></html>");
    text_response(status, body, "text/html; charset=utf-8")
}

/// Read a body into memory, with a hard cap.
pub async fn collect_limited(body: RixBody, limit: u64) -> Result<Bytes, &'static str> {
    use http_body_util::BodyExt as _;
    let limited = http_body_util::Limited::new(body, limit as usize);
    match limited.collect().await {
        Ok(c) => Ok(c.to_bytes()),
        Err(_) => Err("body too large"),
    }
}
