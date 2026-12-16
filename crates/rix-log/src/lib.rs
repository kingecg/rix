//! Non-blocking access logs and leveled error logs.
//!
//! Request handlers only format a log line and push it into a bounded queue;
//! a dedicated thread performs batched writes and handles rotation, so slow
//! disks never stall request processing.

#![forbid(unsafe_code)]

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use rix_core::config::{AccessLogConf, ErrorLogConf, LogLevel};
use rix_core::datetime::format_error_time;
use rix_core::logfmt::LogFormat;
use rix_core::vars::VarSource;

const DEFAULT_QUEUE: usize = 8192;
const BATCH_LIMIT: usize = 256 * 1024;

enum Msg {
    Line(Bytes),
    Flush(Option<SyncSender<()>>),
    Reopen,
}

/// One `access_log` target.
pub struct AccessSink {
    pub path: PathBuf,
    pub format: Arc<LogFormat>,
    tx: SyncSender<Msg>,
    discarded: AtomicU64,
}

impl AccessSink {
    pub fn open(conf: &AccessLogConf, format: Arc<LogFormat>) -> std::io::Result<Arc<Self>> {
        if let Some(parent) = conf.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&conf.path)?;
        let cap = conf.buffer.unwrap_or(DEFAULT_QUEUE).max(1024);
        let (tx, rx) = sync_channel::<Msg>(cap);
        let writer = Writer {
            path: conf.path.clone(),
            file,
            rotate: conf.rotate,
            rotate_keep: conf.rotate_keep.max(1),
            flush_interval: conf.flush,
            last_flush: Instant::now(),
        };
        thread::Builder::new()
            .name(format!("rix-log:{}", conf.path.display()))
            .spawn(move || writer.run(rx))?;
        Ok(Arc::new(AccessSink {
            path: conf.path.clone(),
            format,
            tx,
            discarded: AtomicU64::new(0),
        }))
    }

    pub fn write(&self, line: Bytes) {
        if self.tx.try_send(Msg::Line(line)).is_err() {
            self.discarded.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Ask the writer thread to reopen the file (SIGUSR1 / logrotate).
    pub fn reopen(&self) {
        let _ = self.tx.try_send(Msg::Reopen);
    }

    pub fn flush(&self) {
        let (ack_tx, ack_rx) = sync_channel(1);
        if self.tx.send(Msg::Flush(Some(ack_tx))).is_ok() {
            let _ = ack_rx.recv_timeout(Duration::from_secs(2));
        }
    }

    pub fn discarded(&self) -> u64 {
        self.discarded.load(Ordering::Relaxed)
    }
}

struct Writer {
    path: PathBuf,
    file: File,
    rotate: Option<u64>,
    rotate_keep: usize,
    flush_interval: Option<Duration>,
    last_flush: Instant,
}

impl Writer {
    fn run(mut self, rx: Receiver<Msg>) {
        let mut buf: Vec<u8> = Vec::with_capacity(BATCH_LIMIT);
        loop {
            let first = match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            };
            let mut flush_ack: Option<SyncSender<()>> = None;
            Self::handle(&mut self, first, &mut buf, &mut flush_ack);
            // Drain whatever else is immediately available to batch syscalls.
            loop {
                match rx.try_recv() {
                    Ok(m) => {
                        Self::handle(&mut self, m, &mut buf, &mut flush_ack);
                    }
                    Err(_) => break,
                }
            }
            if !buf.is_empty() {
                if let Err(e) = self.file.write_all(&buf) {
                    eprintln!(
                        "rix: access log write failed for {}: {e}",
                        self.path.display()
                    );
                }
                buf.clear();
            }
            let flush_due = match self.flush_interval {
                Some(iv) => self.last_flush.elapsed() >= iv,
                None => true,
            };
            if flush_due || flush_ack.is_some() {
                let _ = self.file.flush();
                self.last_flush = Instant::now();
            }
            if let Some(limit) = self.rotate {
                if file_len(&self.file) >= limit {
                    self.rotate_files();
                }
            }
            if let Some(ack) = flush_ack.take() {
                let _ = ack.send(());
            }
        }
        let _ = self.file.flush();
    }

    fn handle(&mut self, msg: Msg, buf: &mut Vec<u8>, flush_ack: &mut Option<SyncSender<()>>) {
        match msg {
            Msg::Line(line) => {
                if buf.len() + line.len() > BATCH_LIMIT && !buf.is_empty() {
                    let _ = self.file.write_all(buf);
                    buf.clear();
                }
                buf.extend_from_slice(&line);
            }
            Msg::Reopen => {
                let _ = self.file.flush();
                if let Ok(f) = OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&self.path)
                {
                    self.file = f;
                }
            }
            Msg::Flush(ack) => {
                *flush_ack = ack;
            }
        }
    }

    fn rotate_files(&mut self) {
        let _ = self.file.flush();
        let path = &self.path;
        let keep = self.rotate_keep;
        // path.keep -> delete, path.n -> path.n+1, path -> path.1
        let oldest = numbered(path, keep);
        let _ = std::fs::remove_file(oldest);
        for i in (1..keep).rev() {
            let from = numbered(path, i);
            let to = numbered(path, i + 1);
            if from.exists() {
                let _ = std::fs::rename(&from, &to);
            }
        }
        let _ = std::fs::rename(path, numbered(path, 1));
        if let Ok(f) = OpenOptions::new().create(true).append(true).open(path) {
            self.file = f;
        }
        self.last_flush = Instant::now();
    }
}

fn numbered(path: &Path, n: usize) -> PathBuf {
    PathBuf::from(format!("{}.{n}", path.display()))
}

fn file_len(file: &File) -> u64 {
    file.metadata().map(|m| m.len()).unwrap_or(0)
}

/// Fan-out logger for all `access_log` targets of a scope.
#[derive(Default)]
pub struct AccessLogger {
    sinks: Vec<Arc<AccessSink>>,
}

impl AccessLogger {
    pub fn new(
        confs: &[AccessLogConf],
        formats: &HashMap<String, LogFormat>,
    ) -> std::io::Result<Self> {
        let mut sinks = Vec::new();
        for c in confs {
            let format = formats
                .get(&c.format)
                .ok_or_else(|| {
                    std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        format!("unknown log_format `{}`", c.format),
                    )
                })
                .map(|f| Arc::new(f.clone()))?;
            sinks.push(AccessSink::open(c, format)?);
        }
        Ok(AccessLogger { sinks })
    }

    pub fn is_empty(&self) -> bool {
        self.sinks.is_empty()
    }

    pub fn log(&self, src: &dyn VarSource) {
        if self.sinks.is_empty() {
            return;
        }
        let mut cache: Vec<(*const LogFormat, String)> = Vec::new();
        for sink in &self.sinks {
            let key = Arc::as_ptr(&sink.format);
            let line = match cache.iter().find(|(k, _)| *k == key) {
                Some((_, s)) => s.clone(),
                None => {
                    let mut s = sink.format.render(src);
                    s.push('\n');
                    cache.push((key, s.clone()));
                    s
                }
            };
            sink.write(Bytes::from(line));
        }
    }

    pub fn reopen_all(&self) {
        for s in &self.sinks {
            s.reopen();
        }
    }

    pub fn flush_all(&self) {
        for s in &self.sinks {
            s.flush();
        }
    }

    pub fn discarded(&self) -> u64 {
        self.sinks.iter().map(|s| s.discarded()).sum()
    }
}

/// Leveled error log.
pub struct ErrorLog {
    level: LogLevel,
    pid: u32,
    out: Mutex<ErrorSink>,
}

enum ErrorSink {
    Stderr,
    File(File),
}

impl ErrorLog {
    pub fn new(conf: &ErrorLogConf) -> std::io::Result<Arc<Self>> {
        let sink = if conf.is_stderr() {
            ErrorSink::Stderr
        } else {
            if let Some(parent) = conf.path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            ErrorSink::File(
                OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&conf.path)?,
            )
        };
        Ok(Arc::new(ErrorLog {
            level: conf.level,
            pid: std::process::id(),
            out: Mutex::new(sink),
        }))
    }

    /// Error log that writes to stderr (used before configuration is loaded).
    pub fn stderr(level: LogLevel) -> Arc<Self> {
        Arc::new(ErrorLog {
            level,
            pid: std::process::id(),
            out: Mutex::new(ErrorSink::Stderr),
        })
    }

    pub fn level(&self) -> LogLevel {
        self.level
    }

    pub fn enabled(&self, level: LogLevel) -> bool {
        level >= self.level
    }

    pub fn log(&self, level: LogLevel, msg: &str) {
        if !self.enabled(level) {
            return;
        }
        let line = format!(
            "{} [{}] {}#{}: {}\n",
            format_error_time(SystemTime::now()),
            level.as_str(),
            self.pid,
            thread::current().name().unwrap_or("main"),
            msg
        );
        let mut out = match self.out.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        match &mut *out {
            ErrorSink::Stderr => {
                let _ = std::io::stderr().write_all(line.as_bytes());
            }
            ErrorSink::File(f) => {
                let _ = f.write_all(line.as_bytes());
            }
        }
    }

    pub fn error(&self, msg: &str) {
        self.log(LogLevel::Error, msg);
    }

    pub fn warn(&self, msg: &str) {
        self.log(LogLevel::Warn, msg);
    }

    pub fn info(&self, msg: &str) {
        self.log(LogLevel::Info, msg);
    }

    pub fn debug(&self, msg: &str) {
        self.log(LogLevel::Debug, msg);
    }
}

/// Send `SIGUSR1` to this process (for `rix -s reopen`).
pub fn reopen_signal(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // Avoid a libc dependency: use the `kill` syscall through std's Command.
        std::process::Command::new("kill")
            .arg("-USR1")
            .arg(pid.to_string())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Read a whole file (used by tests and `-t` diagnostics helpers).
pub fn read_to_string_lossy(path: &Path) -> String {
    let mut f = match File::open(path) {
        Ok(f) => f,
        Err(_) => return String::new(),
    };
    let mut s = String::new();
    let _ = f.read_to_string(&mut s);
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use rix_core::logfmt::Segment;
    use std::collections::HashMap as Map;

    struct Src(Map<&'static str, &'static str>);
    impl VarSource for Src {
        fn var_get(&self, name: &str) -> Option<String> {
            self.0.get(name).map(|v| v.to_string())
        }
    }

    fn tmpdir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("rix-log-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn conf(path: PathBuf, rotate: Option<u64>) -> AccessLogConf {
        AccessLogConf {
            path,
            format: "combined".into(),
            buffer: Some(4096),
            flush: None,
            rotate,
            rotate_keep: 3,
        }
    }

    #[test]
    fn writes_lines() {
        let dir = tmpdir("lines");
        let path = dir.join("access.log");
        let mut formats = HashMap::new();
        formats.insert("combined".to_string(), LogFormat::combined());
        let logger = AccessLogger::new(&[conf(path.clone(), None)], &formats).unwrap();
        let src = Src(Map::from([
            ("remote_addr", "1.2.3.4"),
            ("request", "GET /"),
            ("status", "200"),
            ("body_bytes_sent", "5"),
            ("http_referer", "-"),
            ("http_user_agent", "test"),
            ("remote_user", "-"),
            ("time_local", "now"),
        ]));
        for _ in 0..1000 {
            logger.log(&src);
        }
        logger.flush_all();
        let text = read_to_string_lossy(&path);
        assert_eq!(text.lines().count(), 1000);
        assert!(text.starts_with("1.2.3.4 - - [now] \"GET /\" 200 5"));
    }

    #[test]
    fn rotates_by_size() {
        let dir = tmpdir("rotate");
        let path = dir.join("access.log");
        let mut formats = HashMap::new();
        formats.insert("combined".to_string(), LogFormat::combined());
        let logger = AccessLogger::new(&[conf(path.clone(), Some(200))], &formats).unwrap();
        let src = Src(Map::from([("remote_addr", "1.2.3.4")]));
        for _ in 0..200 {
            logger.log(&src);
        }
        logger.flush_all();
        assert!(path.exists());
        assert!(numbered(&path, 1).exists(), "rotated file should exist");
    }

    #[test]
    fn reopen_after_external_rename() {
        let dir = tmpdir("reopen");
        let path = dir.join("access.log");
        let mut formats = HashMap::new();
        formats.insert("combined".to_string(), LogFormat::combined());
        let logger = AccessLogger::new(&[conf(path.clone(), None)], &formats).unwrap();
        let src = Src(Map::from([("remote_addr", "one")]));
        logger.log(&src);
        logger.flush_all();
        std::fs::rename(&path, dir.join("access.log.old")).unwrap();
        logger.reopen_all();
        logger.log(&Src(Map::from([("remote_addr", "two")])));
        logger.flush_all();
        assert!(read_to_string_lossy(&path).contains("two"));
        assert!(read_to_string_lossy(&dir.join("access.log.old")).contains("one"));
    }

    #[test]
    fn json_format_segments() {
        let f = LogFormat::compile("j", "$remote_addr", true);
        assert_eq!(f.segments, vec![Segment::Var("remote_addr".into())]);
    }
}
