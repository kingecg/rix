//! Response body types and helpers.

use bytes::Bytes;
use http::{header, HeaderValue, Response, StatusCode};
use http_body::Frame;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};

use super::file_cache::FileBody;

pub type BoxError = Box<dyn std::error::Error + Send + Sync>;
/// Type-erased body used for every response that is not a static file.
pub type ErasedBody = BoxBody<Bytes, BoxError>;

/// Response body.
///
/// Almost everything is type-erased, but static file responses keep their
/// descriptor and range so a connection driver can hand the fd to
/// `sendfile(2)` instead of copying the file through userspace.
pub enum RixBody {
    Erased(ErasedBody),
    File(FileBody),
}

impl RixBody {
    /// Erase any body into [`RixBody::Erased`].
    pub fn erased<B>(body: B) -> Self
    where
        B: http_body::Body<Data = Bytes> + Send + Sync + 'static,
        B::Error: Into<BoxError>,
    {
        RixBody::Erased(BoxBody::new(body.map_err(|e| e.into())))
    }

    pub fn from_file(body: FileBody) -> Self {
        RixBody::File(body)
    }

    /// The file range behind this body, if it is a static file response.
    pub fn file(&self) -> Option<&FileBody> {
        match self {
            RixBody::File(f) => Some(f),
            RixBody::Erased(_) => None,
        }
    }
}

impl http_body::Body for RixBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        match self.get_mut() {
            RixBody::Erased(body) => Pin::new(body).poll_frame(cx),
            RixBody::File(body) => Pin::new(body).poll_frame(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            RixBody::Erased(body) => body.is_end_stream(),
            RixBody::File(body) => body.is_end_stream(),
        }
    }

    fn size_hint(&self) -> http_body::SizeHint {
        match self {
            RixBody::Erased(body) => body.size_hint(),
            RixBody::File(body) => body.size_hint(),
        }
    }
}

fn never(e: Infallible) -> BoxError {
    match e {}
}

pub fn empty() -> RixBody {
    RixBody::erased(Full::new(Bytes::new()).map_err(never))
}

pub fn full(data: impl Into<Bytes>) -> RixBody {
    RixBody::erased(Full::new(data.into()).map_err(never))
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

/// Marker error returned when a request body exceeds `client_max_body_size`.
///
/// The error travels through the proxy as a body error; `proxy` walks the error
/// chain to translate it into a 413 instead of a 502.
#[derive(Debug)]
pub struct BodyTooLarge;

impl std::fmt::Display for BodyTooLarge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("request body too large")
    }
}

impl std::error::Error for BodyTooLarge {}

/// True when an error chain contains [`BodyTooLarge`].
pub fn is_body_too_large(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur = Some(err);
    while let Some(e) = cur {
        if e.is::<BodyTooLarge>() {
            return true;
        }
        cur = e.source();
    }
    false
}

struct LimitedBody {
    inner: RixBody,
    remaining: u64,
}

impl http_body::Body for LimitedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    let len = data.len() as u64;
                    if len > this.remaining {
                        this.remaining = 0;
                        return Poll::Ready(Some(Err(Box::new(BodyTooLarge))));
                    }
                    this.remaining -= len;
                }
                Poll::Ready(Some(Ok(frame)))
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Cap the number of body bytes that may pass through. `limit == 0` disables it.
pub fn limit_body(body: RixBody, limit: u64) -> RixBody {
    if limit == 0 {
        return body;
    }
    RixBody::erased(LimitedBody {
        inner: body,
        remaining: limit,
    })
}

/// Handle used to change the limit of a [`limit_body_shared`] wrapper in place.
///
/// An internal redirect can move a request to a location with a stricter *or*
/// looser `client_max_body_size`; because the wrapper is installed once, the
/// effective limit is read on every frame from this shared value.
#[derive(Clone)]
pub struct LimitHandle {
    limit: Arc<AtomicU64>,
}

impl LimitHandle {
    pub fn set(&self, limit: u64) {
        self.limit.store(limit, Ordering::Relaxed);
    }

    pub fn get(&self) -> u64 {
        self.limit.load(Ordering::Relaxed)
    }
}

struct SharedLimitedBody {
    inner: RixBody,
    limit: Arc<AtomicU64>,
    seen: u64,
}

impl http_body::Body for SharedLimitedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.seen += data.len() as u64;
                    let limit = this.limit.load(Ordering::Relaxed);
                    if limit != 0 && this.seen > limit {
                        return Poll::Ready(Some(Err(Box::new(BodyTooLarge))));
                    }
                }
                Poll::Ready(Some(Ok(frame)))
            }
            other => other,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Wrap a body with a limit that can be adjusted later via the returned handle.
/// Wrapping always happens (even for `limit == 0`, i.e. unlimited) so a later
/// stricter location can tighten it without replacing the body.
pub fn limit_body_shared(body: RixBody, limit: u64) -> (RixBody, LimitHandle) {
    let shared = Arc::new(AtomicU64::new(limit));
    (
        RixBody::erased(SharedLimitedBody {
            inner: body,
            limit: Arc::clone(&shared),
            seen: 0,
        }),
        LimitHandle { limit: shared },
    )
}

/// Body wrapper that counts data bytes and invokes a callback once the body is
/// finished (or dropped after an aborted response). Used to log the real
/// `body_bytes_sent`, which `Content-Length` cannot provide for gzip or
/// streamed proxy responses.
struct TailBody {
    inner: RixBody,
    bytes: u64,
    on_end: Option<Box<dyn FnOnce(u64) + Send + Sync>>,
}

impl TailBody {
    fn finish(&mut self) {
        if let Some(f) = self.on_end.take() {
            f(self.bytes);
        }
    }
}

impl Drop for TailBody {
    fn drop(&mut self) {
        self.finish();
    }
}

impl http_body::Body for TailBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        let out = Pin::new(&mut this.inner).poll_frame(cx);
        match &out {
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    this.bytes += data.len() as u64;
                }
            }
            Poll::Ready(Some(Err(_))) | Poll::Ready(None) => this.finish(),
            Poll::Pending => {}
        }
        out
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Wrap a body so `on_end` receives the number of data bytes actually sent.
pub fn with_on_end(body: RixBody, on_end: impl FnOnce(u64) + Send + Sync + 'static) -> RixBody {
    RixBody::erased(TailBody {
        inner: body,
        bytes: 0,
        on_end: Some(Box::new(on_end)),
    })
}

/// Body wrapper that owns a guard value until the response body is done.
struct GuardedBody<G> {
    inner: RixBody,
    _guard: G,
}

impl<G: Unpin> http_body::Body for GuardedBody<G> {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<http_body::Frame<Bytes>, BoxError>>> {
        Pin::new(&mut self.get_mut().inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> http_body::SizeHint {
        self.inner.size_hint()
    }
}

/// Keep `guard` alive for as long as the body is being sent.
pub fn with_guard<G: Send + Sync + Unpin + 'static>(body: RixBody, guard: G) -> RixBody {
    RixBody::erased(GuardedBody {
        inner: body,
        _guard: guard,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::Arc;

    #[tokio::test]
    async fn limit_body_rejects_streams_over_limit() {
        let body = limit_body(full(Bytes::from_static(b"0123456789")), 4);
        let err = body.collect().await.unwrap_err();
        assert!(is_body_too_large(&*err));
    }

    #[tokio::test]
    async fn limit_body_allows_streams_within_limit() {
        let body = limit_body(full(Bytes::from_static(b"0123")), 4);
        let got = body.collect().await.unwrap().to_bytes();
        assert_eq!(got, Bytes::from_static(b"0123"));
    }

    #[tokio::test]
    async fn with_on_end_reports_sent_bytes() {
        let seen = Arc::new(AtomicU64::new(0));
        let target = Arc::clone(&seen);
        let body = with_on_end(full(Bytes::from_static(b"hello")), move |n| {
            target.store(n, Ordering::SeqCst);
        });
        let got = body.collect().await.unwrap().to_bytes();
        assert_eq!(got, Bytes::from_static(b"hello"));
        assert_eq!(seen.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn file_bodies_stay_identifiable() {
        let dir = std::env::temp_dir().join(format!("rix-body-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.txt");
        std::fs::write(&path, b"abc").unwrap();
        let body = RixBody::from_file(crate::http::file_cache::FileBody::new(
            Arc::new(std::fs::File::open(&path).unwrap()),
            1,
            2,
        ));
        let file = body.file().expect("file body");
        assert_eq!(file.range(), (1, 2));
        assert!(full("x").file().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
