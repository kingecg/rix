//! Minimal real WebSocket backend/client used by the proxy e2e tests: the
//! handshake is actually computed (SHA-1 + base64) and frames are echoed, so a
//! broken upgrade cannot pass unnoticed.

use base64::{engine::general_purpose::STANDARD, Engine as _};
use sha1::{Digest, Sha1};
use std::io::{Read, Write};
use std::net::TcpStream;

pub const CLIENT_KEY: &str = "MDEyMzQ1Njc4OWFiY2RlZg==";

pub fn accept_key(key: &str) -> String {
    let mut h = Sha1::new();
    h.update(key.as_bytes());
    h.update(b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11");
    STANDARD.encode(h.finalize())
}

fn read_head(stream: &mut TcpStream) -> Option<String> {
    let mut data = Vec::new();
    let mut byte = [0u8; 1];
    while !data.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte).ok()? == 0 {
            return None;
        }
        data.push(byte[0]);
        if data.len() > 64 * 1024 {
            return None;
        }
    }
    Some(String::from_utf8_lossy(&data).to_string())
}

/// Backend performing a genuine websocket handshake and echoing frames. The
/// request line is reported back in `x-request-line` so tests can assert the
/// URI the proxy produced.
pub fn backend() -> u16 {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind ws backend");
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            std::thread::spawn(move || serve(stream));
        }
    });
    port
}

fn serve(mut stream: TcpStream) {
    let Some(head) = read_head(&mut stream) else {
        return;
    };
    let request_line = head.lines().next().unwrap_or("").to_string();
    let key = head.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.eq_ignore_ascii_case("sec-websocket-key")
            .then(|| v.trim().to_string())
    });
    let upgrade = head.lines().any(|l| {
        l.split_once(':').is_some_and(|(k, v)| {
            k.eq_ignore_ascii_case("upgrade") && v.trim().eq_ignore_ascii_case("websocket")
        })
    });
    let (Some(key), true) = (key, upgrade) else {
        let body = format!("bad websocket handshake\n{head}");
        let resp = format!(
            "HTTP/1.1 400 Bad Request\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        let _ = stream.write_all(resp.as_bytes());
        return;
    };
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {}\r\nx-request-line: {}\r\n\r\n",
        accept_key(&key),
        request_line
    );
    if stream.write_all(resp.as_bytes()).is_err() {
        return;
    }
    loop {
        let mut hdr = [0u8; 2];
        if stream.read_exact(&mut hdr).is_err() {
            return;
        }
        let opcode = hdr[0] & 0x0f;
        let masked = hdr[1] & 0x80 != 0;
        let mut len = (hdr[1] & 0x7f) as usize;
        if len == 126 {
            let mut b = [0u8; 2];
            if stream.read_exact(&mut b).is_err() {
                return;
            }
            len = u16::from_be_bytes(b) as usize;
        } else if len == 127 {
            let mut b = [0u8; 8];
            if stream.read_exact(&mut b).is_err() {
                return;
            }
            len = u64::from_be_bytes(b) as usize;
        }
        let mut mask = [0u8; 4];
        if masked && stream.read_exact(&mut mask).is_err() {
            return;
        }
        let mut payload = vec![0u8; len];
        if stream.read_exact(&mut payload).is_err() {
            return;
        }
        for i in 0..len {
            payload[i] ^= mask[i % 4];
        }
        if opcode == 8 {
            let _ = stream.write_all(&[0x88, 0]);
            return;
        }
        let mut out = vec![0x80 | opcode];
        if len < 126 {
            out.push(len as u8);
        } else if len < 65536 {
            out.push(126);
            out.extend((len as u16).to_be_bytes());
        } else {
            out.push(127);
            out.extend((len as u64).to_be_bytes());
        }
        out.extend(&payload);
        if stream.write_all(&out).is_err() {
            return;
        }
    }
}

pub struct RoundTrip {
    pub status: String,
    pub accept: String,
    pub request_line: String,
    pub echo: Vec<u8>,
    pub head: String,
}

/// Perform a client handshake, send one masked text frame and read the echo.
pub fn roundtrip(port: u16, path: &str, payload: &[u8]) -> std::io::Result<RoundTrip> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(5)))?;
    let key = CLIENT_KEY;
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    stream.write_all(req.as_bytes())?;
    let head = read_head(&mut stream).unwrap_or_default();
    let status = head.lines().next().unwrap_or("").to_string();
    let header = |name: &str| {
        head.lines()
            .find_map(|l| {
                l.split_once(':').and_then(|(k, v)| {
                    k.eq_ignore_ascii_case(name)
                        .then(|| v.trim().to_string())
                })
            })
            .unwrap_or_default()
    };
    let accept = header("sec-websocket-accept");
    let request_line = header("x-request-line");
    if !status.contains("101") {
        return Ok(RoundTrip {
            status,
            accept,
            request_line,
            echo: Vec::new(),
            head,
        });
    }
    let mask = [0x12u8, 0x34, 0x56, 0x78];
    let mut frame = vec![0x81, 0x80 | payload.len() as u8];
    frame.extend(mask);
    frame.extend(payload.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
    stream.write_all(&frame)?;
    let mut hdr = [0u8; 2];
    stream.read_exact(&mut hdr)?;
    let len = (hdr[1] & 0x7f) as usize;
    let mut echo = vec![0u8; len];
    stream.read_exact(&mut echo)?;
    Ok(RoundTrip {
        status,
        accept,
        request_line,
        echo,
        head,
    })
}
