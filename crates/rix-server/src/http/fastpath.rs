//! Plaintext HTTP/1.1 fast path.
//!
//! hyper's HTTP/1 encoder owns the connection's write half, so a file body is
//! always copied through userspace buffers and `sendfile(2)` is unreachable.
//! For plaintext `GET`/`HEAD` this module parses the request head itself, runs
//! the pipeline once, and writes the response directly: static file ranges go
//! out through `sendfile`, everything else is streamed with proper framing.
//!
//! Requests that need hyper's state machine (bodies, upgrades, h2c, other
//! methods) fall back before anything is consumed or written, and the buffered
//! bytes are replayed to hyper. The access-log entry is emitted only after a
//! response has actually been written.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use arc_swap::ArcSwap;
use bytes::{Buf, BytesMut};
use http::header::{self, HeaderName, HeaderValue};
use http::{Method, StatusCode, Version};
use http_body::Body as _;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;

use super::body::RixBody;
use super::conn::ConnInit;
use super::handler;
use crate::runtime::HttpRuntime;

const MAX_HEAD: usize = 32 * 1024;
const MAX_HEADERS: usize = 96;
/// Upper bound per `sendfile` call; keeps one syscall from monopolising a
/// worker while still amortising the call overhead.
const SENDFILE_CHUNK: u64 = 1 << 20;
/// Bodies up to this size are coalesced into the head buffer and written with
/// a single syscall; above it, the head write is followed by `sendfile`.
const SMALL_BODY: u64 = 64 * 1024;

/// The fast path can be forced off with `RIX_FASTPATH=off`, which the e2e suite
/// uses to compare both code paths request by request.
pub fn enabled() -> bool {
    use std::sync::OnceLock;
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        !matches!(
            std::env::var("RIX_FASTPATH").as_deref(),
            Ok("off") | Ok("0") | Ok("no")
        )
    })
}

/// Connection IO that buffers request bytes so the fast path can be abandoned
/// without losing data.
pub struct ConnIo {
    stream: TcpStream,
    buf: BytesMut,
}

impl ConnIo {
    pub fn new(stream: TcpStream) -> Self {
        ConnIo {
            stream,
            buf: BytesMut::with_capacity(8 * 1024),
        }
    }

    fn buffered(&self) -> &[u8] {
        &self.buf
    }

    fn advance(&mut self, n: usize) {
        self.buf.advance(n);
    }

    /// Read until the request head terminator is buffered.
    ///
    /// `Ok(None)` means the peer closed or stayed idle for `timeout`, which
    /// ends the connection exactly like hyper's header timeout.
    async fn read_head(&mut self, timeout: Duration) -> io::Result<Option<usize>> {
        loop {
            if let Some(end) = find_head_end(&self.buf) {
                return Ok(Some(end));
            }
            if self.buf.len() >= MAX_HEAD {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "request head too large",
                ));
            }
            let n = match tokio::time::timeout(timeout, self.stream.read_buf(&mut self.buf)).await {
                Err(_) => return Ok(None),
                Ok(Ok(n)) => n,
                Ok(Err(e)) => return Err(e),
            };
            if n == 0 {
                return Ok(None);
            }
        }
    }

    async fn write_all(&mut self, data: &[u8]) -> io::Result<()> {
        self.stream.write_all(data).await
    }

    /// Hold outgoing packets until the whole response is queued, so the head
    /// and `sendfile` payload travel in fewer, fuller segments.
    fn set_cork(&mut self, on: bool) {
        use std::os::unix::io::AsRawFd;

        let value: libc::c_int = i32::from(on);
        unsafe {
            libc::setsockopt(
                self.stream.as_raw_fd(),
                libc::IPPROTO_TCP,
                libc::TCP_CORK,
                &value as *const libc::c_int as *const libc::c_void,
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }

    /// Copy `len` bytes starting at `offset` straight from the file to the
    /// socket; returns the number of body bytes transferred.
    async fn send_file(
        &mut self,
        file: &std::fs::File,
        offset: u64,
        mut len: u64,
    ) -> io::Result<u64> {
        use std::os::unix::io::AsRawFd;

        let sock = self.stream.as_raw_fd();
        let fd = file.as_raw_fd();
        let mut pos = offset;
        let mut sent = 0u64;
        while len > 0 {
            self.stream.writable().await?;
            let want = len.min(SENDFILE_CHUNK) as usize;
            let mut off: libc::off_t = pos as libc::off_t;
            let result = self.stream.try_io(tokio::io::Interest::WRITABLE, || {
                let n = unsafe { libc::sendfile(sock, fd, &mut off, want) };
                if n < 0 {
                    Err(io::Error::last_os_error())
                } else {
                    Ok(n as usize)
                }
            });
            match result {
                Ok(0) => {
                    return Err(io::Error::new(
                        io::ErrorKind::WriteZero,
                        "sendfile wrote no bytes",
                    ))
                }
                Ok(n) => {
                    pos += n as u64;
                    len -= n as u64;
                    sent += n as u64;
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => continue,
                Err(e) if e.raw_os_error() == Some(libc::EINTR) => continue,
                Err(e) => return Err(e),
            }
        }
        Ok(sent)
    }

    /// Stream a type-erased body with the framing chosen by the caller.
    async fn write_streaming(&mut self, body: &mut RixBody, framing: Framing) -> io::Result<u64> {
        let mut sent = 0u64;
        let mut remaining = match framing {
            Framing::Length(n) => n,
            _ => u64::MAX,
        };
        loop {
            let frame =
                std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await;
            let Some(frame) = frame else { break };
            let Ok(frame) = frame else {
                return Err(io::Error::other("response body failed"));
            };
            let Ok(data) = frame.into_data() else {
                // Trailers are not re-emitted; static and proxied GET responses
                // do not rely on them for framing.
                continue;
            };
            if data.is_empty() {
                continue;
            }
            if matches!(framing, Framing::Chunked) {
                self.write_chunk(&data).await?;
            } else {
                self.write_all(&data).await?;
            }
            sent += data.len() as u64;
            if remaining != u64::MAX {
                remaining = remaining.saturating_sub(data.len() as u64);
            }
        }
        match framing {
            Framing::Chunked => self.write_all(b"0\r\n\r\n").await?,
            Framing::Length(_) if remaining != 0 => {
                return Err(io::Error::other("response body shorter than Content-Length"))
            }
            _ => {}
        }
        Ok(sent)
    }

    async fn write_chunk(&mut self, data: &[u8]) -> io::Result<()> {
        let mut framed = Vec::with_capacity(data.len() + 8);
        framed.extend_from_slice(format!("{:x}\r\n", data.len()).as_bytes());
        framed.extend_from_slice(data);
        framed.extend_from_slice(b"\r\n");
        self.write_all(&framed).await
    }
}

impl hyper::rt::Read for ConnIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        mut buf: hyper::rt::ReadBufCursor<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.buf.is_empty() {
            let mut read = tokio::io::ReadBuf::uninit(unsafe { buf.as_mut() });
            match Pin::new(&mut this.stream).poll_read(cx, &mut read) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Ready(Ok(())) => {
                    let n = read.filled().len();
                    unsafe { buf.advance(n) };
                    return Poll::Ready(Ok(()));
                }
            }
        }
        let n = this.buf.len().min(buf.remaining());
        let dst = unsafe { buf.as_mut() };
        // `MaybeUninit<u8>` has the same layout as `u8`, so the copy is sound.
        unsafe {
            std::ptr::copy_nonoverlapping(this.buf.as_ptr(), dst.as_mut_ptr() as *mut u8, n);
            buf.advance(n);
        }
        this.buf.advance(n);
        Poll::Ready(Ok(()))
    }
}

impl hyper::rt::Write for ConnIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().stream).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().stream).poll_shutdown(cx)
    }
}

struct RequestHead {
    method: Method,
    uri: http::Uri,
    headers: http::HeaderMap,
    close: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Framing {
    /// No body may be written (HEAD, 1xx/204/304).
    None,
    Length(u64),
    Chunked,
}

/// Try to serve `io` without hyper.
///
/// `Ok(())` means the connection is finished (served to completion, closed or
/// timed out); `Err(io)` returns the untouched IO for hyper to take over.
pub async fn try_serve(
    mut io: ConnIo,
    state: Arc<ArcSwap<HttpRuntime>>,
    init: &ConnInit,
) -> Result<(), ConnIo> {
    let mut served: u64 = 0;
    let mut head_buf = Vec::with_capacity(1024);
    loop {
        let end = match io.read_head(init.config.header_timeout).await {
            Ok(Some(end)) => end,
            Ok(None) => return Ok(()),
            Err(_) => return Err(io),
        };
        let Some(head) = parse_head(io.buffered(), end) else {
            return Err(io);
        };
        let is_head = head.method == Method::HEAD;
        let n = served + 1;
        let input = handler::ReqInput {
            method: head.method,
            uri: head.uri,
            version: Version::HTTP_11,
            headers: head.headers,
            peer: init.peer,
            local: init.local,
            scheme: init.scheme,
            conn_id: init.conn_id,
            conn_requests: n,
        };
        let rt = state.load_full();
        let handler::Finished { resp, log } = handler::handle_finished(rt, input).await;

        let (parts, mut body) = resp.into_parts();
        let framing = framing_for(&parts, &body, is_head);
        let close = head.close
            || (init.config.keepalive_requests > 0 && n >= init.config.keepalive_requests)
            || response_closes(&parts);

        // Commit: from here on the request bytes are consumed.
        io.advance(end);
        served = n;
        serialize_head(&parts, framing, close, &mut head_buf);
        io.set_cork(true);
        let sent = match (&mut body, framing) {
            (_, Framing::None) => {
                if io.write_all(&head_buf).await.is_err() {
                    return Ok(());
                }
                0
            }
            (RixBody::File(file), Framing::Length(len)) if file.range().1 == len => {
                let (offset, len) = file.range();
                if len <= SMALL_BODY {
                    // One syscall for head + body: small responses are cheaper
                    // to copy than to pay a second write and a sendfile.
                    let Ok(data) = read_range(file.file(), offset, len) else {
                        return Ok(());
                    };
                    head_buf.extend_from_slice(&data);
                    if io.write_all(&head_buf).await.is_err() {
                        return Ok(());
                    }
                    len
                } else {
                    if io.write_all(&head_buf).await.is_err() {
                        return Ok(());
                    }
                    match io.send_file(file.file(), offset, len).await {
                        Ok(sent) => sent,
                        Err(_) => return Ok(()),
                    }
                }
            }
            (body, Framing::Length(len)) if len <= SMALL_BODY => {
                // Small in-memory bodies ride along with the head: one write.
                let got = match collect_into(body, &mut head_buf).await {
                    Ok(n) => n,
                    Err(_) => return Ok(()),
                };
                if got != len {
                    return Ok(());
                }
                if io.write_all(&head_buf).await.is_err() {
                    return Ok(());
                }
                got
            }
            (body, framing) => {
                if io.write_all(&head_buf).await.is_err() {
                    return Ok(());
                }
                match io.write_streaming(body, framing).await {
                    Ok(sent) => sent,
                    Err(_) => return Ok(()),
                }
            }
        };
        io.set_cork(false);
        log.finish(sent);
        if close {
            return Ok(());
        }
    }
}

fn framing_for(parts: &http::response::Parts, body: &RixBody, is_head: bool) -> Framing {
    let status = parts.status;
    if is_head || status == StatusCode::NOT_MODIFIED || status == StatusCode::NO_CONTENT
        || status.is_informational()
    {
        return Framing::None;
    }
    if let Some(len) = parts
        .headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
    {
        return Framing::Length(len);
    }
    match body.size_hint().exact() {
        Some(len) => Framing::Length(len),
        None => Framing::Chunked,
    }
}

fn response_closes(parts: &http::response::Parts) -> bool {
    parts
        .headers
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close")))
        .unwrap_or(false)
}

fn serialize_head(
    parts: &http::response::Parts,
    framing: Framing,
    close: bool,
    out: &mut Vec<u8>,
) {
    let status = parts.status;
    let reason = status.canonical_reason().unwrap_or("");
    out.clear();
    out.extend_from_slice(
        format!("{:?} {} {}\r\n", parts.version, status.as_u16(), reason).as_bytes(),
    );
    let has_len = parts.headers.contains_key(header::CONTENT_LENGTH);
    for (name, value) in parts.headers.iter() {
        if name == header::CONNECTION || name == header::TRANSFER_ENCODING {
            continue;
        }
        out.extend_from_slice(name.as_str().as_bytes());
        out.extend_from_slice(b": ");
        out.extend_from_slice(value.as_bytes());
        out.extend_from_slice(b"\r\n");
    }
    if let Framing::Length(len) = framing {
        if !has_len {
            out.extend_from_slice(format!("content-length: {len}\r\n").as_bytes());
        }
    }
    if framing == Framing::Chunked {
        out.extend_from_slice(b"transfer-encoding: chunked\r\n");
    }
    if !parts.headers.contains_key(header::DATE) {
        out.extend_from_slice(b"date: ");
        with_cached_date(|date| out.extend_from_slice(date.as_bytes()));
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(if close {
        b"connection: close\r\n"
    } else {
        b"connection: keep-alive\r\n"
    });
    out.extend_from_slice(b"\r\n");
}

/// `Date` changes once per second; formatting it per request costs measurable
/// CPU at tens of thousands of requests per second.
fn with_cached_date<R>(f: impl FnOnce(&str) -> R) -> R {
    use std::sync::{Mutex, OnceLock};
    static CACHE: OnceLock<Mutex<(u64, String)>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new((0, String::new())));
    let secs = SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let mut guard = cache.lock().unwrap();
    if guard.0 != secs {
        guard.0 = secs;
        guard.1 = httpdate::fmt_http_date(SystemTime::now());
    }
    f(&guard.1)
}

/// Parse a request head and reject everything that needs hyper's state machine.
fn parse_head(buf: &[u8], end: usize) -> Option<RequestHead> {
    let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
    let mut req = httparse::Request::new(&mut headers);
    match req.parse(&buf[..end]).ok()? {
        httparse::Status::Complete(_) => {}
        httparse::Status::Partial => return None,
    }
    if req.version? != 1 {
        return None;
    }
    let method = Method::from_bytes(req.method?.as_bytes()).ok()?;
    if method != Method::GET && method != Method::HEAD {
        return None;
    }
    let target = req.path?;
    if !target.starts_with('/') {
        return None;
    }
    let uri: http::Uri = target.parse().ok()?;
    let mut map = http::HeaderMap::with_capacity(req.headers.len());
    for h in req.headers {
        let name = HeaderName::from_bytes(h.name.as_bytes()).ok()?;
        let value = HeaderValue::from_bytes(h.value).ok()?;
        map.append(name, value);
    }
    // Bodies, upgrades and expectations need hyper's state machine.
    if map.contains_key(header::TRANSFER_ENCODING)
        || map.contains_key(header::UPGRADE)
        || map.contains_key(header::EXPECT)
    {
        return None;
    }
    if let Some(cl) = map.get(header::CONTENT_LENGTH) {
        if cl.as_bytes() != b"0" {
            return None;
        }
    }
    let mut close = false;
    if let Some(conn) = map.get(header::CONNECTION) {
        let conn = conn.to_str().ok()?;
        for token in conn.split(',') {
            let token = token.trim();
            if token.eq_ignore_ascii_case("upgrade") {
                return None;
            }
            if token.eq_ignore_ascii_case("close") {
                close = true;
            }
        }
    }
    Some(RequestHead {
        method,
        uri,
        headers: map,
        close,
    })
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|i| i + 4)
}

fn read_range(file: &std::fs::File, offset: u64, len: u64) -> io::Result<BytesMut> {
    use std::os::unix::fs::FileExt;

    let mut buf = BytesMut::zeroed(len as usize);
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = file.read_at(&mut buf[filled..], offset + filled as u64)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file truncated while sending",
            ));
        }
        filled += n;
    }
    Ok(buf)
}

/// Drain a body into `out`, returning the number of data bytes appended.
async fn collect_into(body: &mut RixBody, out: &mut Vec<u8>) -> io::Result<u64> {
    let mut total = 0u64;
    loop {
        let frame = std::future::poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await;
        let Some(frame) = frame else { break };
        let frame = frame.map_err(|_| io::Error::other("response body failed"))?;
        let Ok(data) = frame.into_data() else {
            continue;
        };
        out.extend_from_slice(&data);
        total += data.len() as u64;
    }
    Ok(total)
}
