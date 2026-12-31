//! `open_file_cache` and the file-backed response body.
//!
//! Without a cache every static request costs a `stat`, an `open` and one or
//! more blocking-pool reads. With `open_file_cache` the descriptor and the
//! validated metadata are reused across requests, so a warm request only does
//! a hash lookup and one `pread` (small files are read inline, since a
//! page-cached read does not yield).

use std::fs::File;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime};

use bytes::{Bytes, BytesMut};
use dashmap::DashMap;
use http_body::Frame;

use rix_core::config::OpenFileCacheConf;
use rix_core::http_util;

use super::body::{BoxError, RixBody};

const DEFAULT_INACTIVE: Duration = Duration::from_secs(60);
const DEFAULT_VALID: Duration = Duration::from_secs(60);
/// Bodies up to this size are read with a single inline `pread`.
const INLINE_MAX: u64 = 64 * 1024;
/// Chunk size for larger files; each chunk is read on the blocking pool.
const CHUNK: u64 = 256 * 1024;

/// Resolved `open_file_cache*` parameters (defaults already applied).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct CacheConfig {
    pub max: usize,
    pub inactive: Duration,
    pub valid: Duration,
}

impl CacheConfig {
    /// Resolve a scope's directives; `None` when the cache is off.
    pub fn from_conf(conf: &OpenFileCacheConf) -> Option<CacheConfig> {
        let max = conf.max?;
        if max == 0 {
            return None;
        }
        Some(CacheConfig {
            max,
            inactive: conf.inactive.unwrap_or(DEFAULT_INACTIVE),
            valid: conf.valid.unwrap_or(DEFAULT_VALID),
        })
    }
}

/// One cached file version: an open descriptor plus the validators computed
/// from the metadata it was opened with.
struct Entry {
    file: Arc<File>,
    len: u64,
    modified: Option<SystemTime>,
    etag: String,
    checked_ms: AtomicU64,
    used_ms: AtomicU64,
}

impl Entry {
    fn new(
        file: Arc<File>,
        len: u64,
        modified: Option<SystemTime>,
        etag: String,
        now_ms: u64,
    ) -> Self {
        Entry {
            file,
            len,
            modified,
            etag,
            checked_ms: AtomicU64::new(now_ms),
            used_ms: AtomicU64::new(now_ms),
        }
    }

    fn is_fresh(&self, valid: Duration, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.checked_ms.load(Ordering::Relaxed)) < valid.as_millis() as u64
    }

    fn mark_checked(&self, now_ms: u64) {
        self.checked_ms.store(now_ms, Ordering::Relaxed);
    }

    fn open_file(&self) -> OpenFile {
        OpenFile {
            file: Arc::clone(&self.file),
            len: self.len,
            modified: self.modified,
            etag: self.etag.clone(),
        }
    }
}

/// A file ready to be served; `etag`/`len`/`modified` match `file`.
#[derive(Clone)]
pub struct OpenFile {
    pub file: Arc<File>,
    pub len: u64,
    pub modified: Option<SystemTime>,
    pub etag: String,
}

impl OpenFile {
    /// Body streaming `len` bytes starting at `start`.
    pub fn body(&self, start: u64, len: u64) -> RixBody {
        RixBody::from_file(FileBody::new(Arc::clone(&self.file), start, len))
    }
}

/// Result of resolving a filesystem path.
pub enum Lookup {
    File(OpenFile),
    Dir,
    Missing,
}

/// Cheap existence probe used by `try_files`/`index`: reuses the cache but
/// never opens a descriptor.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    File,
    Dir,
    Missing,
}

pub struct FileCache {
    cfg: CacheConfig,
    entries: DashMap<PathBuf, Arc<Entry>>,
    epoch: Instant,
}

impl FileCache {
    pub fn new(cfg: CacheConfig) -> Arc<Self> {
        Arc::new(FileCache {
            cfg,
            entries: DashMap::new(),
            epoch: Instant::now(),
        })
    }

    pub fn config(&self) -> CacheConfig {
        self.cfg
    }

    fn now_ms(&self) -> u64 {
        self.epoch.elapsed().as_millis() as u64
    }

    /// Resolve `path`, reusing a cached descriptor when the entry is fresh.
    pub async fn lookup(&self, path: &Path) -> Lookup {
        let entry = self.entries.get(path).map(|e| Arc::clone(&e));
        if let Some(entry) = entry {
            let now = self.now_ms();
            entry.used_ms.store(now, Ordering::Relaxed);
            if entry.is_fresh(self.cfg.valid, now) {
                return Lookup::File(entry.open_file());
            }
            let meta = match tokio::fs::metadata(path).await {
                Ok(m) => m,
                Err(_) => {
                    self.entries.remove(path);
                    return Lookup::Missing;
                }
            };
            if meta.is_dir() {
                self.entries.remove(path);
                return Lookup::Dir;
            }
            if meta.len() == entry.len && meta.modified().ok() == entry.modified {
                entry.mark_checked(now);
                return Lookup::File(entry.open_file());
            }
            drop(entry);
            return match self.open_entry(path, &meta).await {
                Some(fresh) => {
                    self.store(path, Arc::clone(&fresh));
                    Lookup::File(fresh.open_file())
                }
                None => {
                    self.entries.remove(path);
                    Lookup::Missing
                }
            };
        }
        self.load(path).await
    }

    pub async fn probe(&self, path: &Path) -> Probe {
        if let Some(entry) = self.entries.get(path).map(|e| Arc::clone(&e)) {
            let now = self.now_ms();
            entry.used_ms.store(now, Ordering::Relaxed);
            if entry.is_fresh(self.cfg.valid, now) {
                return Probe::File;
            }
        }
        match tokio::fs::metadata(path).await {
            Ok(m) if m.is_dir() => Probe::Dir,
            Ok(_) => Probe::File,
            Err(_) => Probe::Missing,
        }
    }

    async fn load(&self, path: &Path) -> Lookup {
        let meta = match tokio::fs::metadata(path).await {
            Ok(m) => m,
            Err(_) => return Lookup::Missing,
        };
        if meta.is_dir() {
            return Lookup::Dir;
        }
        match self.open_entry(path, &meta).await {
            Some(entry) => {
                self.store(path, Arc::clone(&entry));
                Lookup::File(entry.open_file())
            }
            None => Lookup::Missing,
        }
    }

    async fn open_entry(&self, path: &Path, meta: &std::fs::Metadata) -> Option<Arc<Entry>> {
        let file = open_file(path).await?;
        Some(Arc::new(Entry::new(
            Arc::new(file),
            meta.len(),
            meta.modified().ok(),
            http_util::etag_for(meta),
            self.now_ms(),
        )))
    }

    fn store(&self, path: &Path, entry: Arc<Entry>) {
        if self.entries.len() >= self.cfg.max {
            self.evict();
        }
        self.entries.insert(path.to_path_buf(), entry);
    }

    /// Drop entries idle for `inactive`, then the least recently used one if
    /// the cache is still full.
    fn evict(&self) {
        let now = self.now_ms();
        let inactive = self.cfg.inactive.as_millis() as u64;
        let mut idle = Vec::new();
        let mut oldest: Option<(PathBuf, u64)> = None;
        for item in self.entries.iter() {
            let used = item.value().used_ms.load(Ordering::Relaxed);
            if now.saturating_sub(used) >= inactive {
                idle.push(item.key().clone());
            }
            if oldest.as_ref().map(|(_, t)| used < *t).unwrap_or(true) {
                oldest = Some((item.key().clone(), used));
            }
        }
        for key in idle {
            self.entries.remove(&key);
        }
        if self.entries.len() >= self.cfg.max {
            if let Some((key, _)) = oldest {
                self.entries.remove(&key);
            }
        }
    }
}

/// Resolve `path` with an optional cache (uncached when `cache` is `None`).
pub async fn lookup(cache: Option<&FileCache>, path: &Path) -> Lookup {
    match cache {
        Some(cache) => cache.lookup(path).await,
        None => lookup_uncached(path).await,
    }
}

pub async fn probe(cache: Option<&FileCache>, path: &Path) -> Probe {
    match cache {
        Some(cache) => cache.probe(path).await,
        None => probe_uncached(path).await,
    }
}

async fn lookup_uncached(path: &Path) -> Lookup {
    let meta = match tokio::fs::metadata(path).await {
        Ok(m) => m,
        Err(_) => return Lookup::Missing,
    };
    if meta.is_dir() {
        return Lookup::Dir;
    }
    match open_file(path).await {
        Some(file) => Lookup::File(OpenFile {
            file: Arc::new(file),
            len: meta.len(),
            modified: meta.modified().ok(),
            etag: http_util::etag_for(&meta),
        }),
        None => Lookup::Missing,
    }
}

async fn probe_uncached(path: &Path) -> Probe {
    match tokio::fs::metadata(path).await {
        Ok(m) if m.is_dir() => Probe::Dir,
        Ok(_) => Probe::File,
        Err(_) => Probe::Missing,
    }
}

async fn open_file(path: &Path) -> Option<File> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || std::fs::File::open(path))
        .await
        .ok()?
        .ok()
}

/// A file range streamed as response body.
pub struct FileBody {
    file: Arc<File>,
    pos: u64,
    remaining: u64,
    pending: Option<tokio::task::JoinHandle<io::Result<Bytes>>>,
}

impl FileBody {
    pub fn new(file: Arc<File>, start: u64, len: u64) -> Self {
        FileBody {
            file,
            pos: start,
            remaining: len,
            pending: None,
        }
    }

    /// Descriptor backing this body.
    pub fn file(&self) -> &Arc<File> {
        &self.file
    }

    /// `(offset, remaining)`: the range that has not been sent yet.
    pub fn range(&self) -> (u64, u64) {
        (self.pos, self.remaining)
    }
}

impl http_body::Body for FileBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let this = self.get_mut();
        loop {
            if let Some(handle) = this.pending.as_mut() {
                match Pin::new(handle).poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(out) => {
                        this.pending = None;
                        match out {
                            Ok(Ok(bytes)) => {
                                this.pos += bytes.len() as u64;
                                this.remaining -= bytes.len() as u64;
                                return Poll::Ready(Some(Ok(Frame::data(bytes))));
                            }
                            Ok(Err(e)) => return Poll::Ready(Some(Err(Box::new(e)))),
                            Err(e) => return Poll::Ready(Some(Err(Box::new(e)))),
                        }
                    }
                }
            }
            if this.remaining == 0 {
                return Poll::Ready(None);
            }
            let len = this.remaining.min(CHUNK);
            if this.remaining <= INLINE_MAX {
                // Small bodies come straight from the page cache; doing this
                // inline avoids a blocking-pool round trip per request.
                return match read_at(&this.file, this.pos, len) {
                    Ok(bytes) => {
                        this.pos += len;
                        this.remaining -= len;
                        Poll::Ready(Some(Ok(Frame::data(bytes))))
                    }
                    Err(e) => Poll::Ready(Some(Err(Box::new(e)))),
                };
            }
            let file = Arc::clone(&this.file);
            let pos = this.pos;
            this.pending = Some(tokio::task::spawn_blocking(move || {
                read_at(&file, pos, len)
            }));
        }
    }

    fn size_hint(&self) -> http_body::SizeHint {
        http_body::SizeHint::with_exact(self.remaining)
    }

    fn is_end_stream(&self) -> bool {
        self.remaining == 0 && self.pending.is_none()
    }
}

fn read_at(file: &File, offset: u64, len: u64) -> io::Result<Bytes> {
    let mut buf = BytesMut::zeroed(len as usize);
    let mut filled = 0usize;
    while filled < buf.len() {
        let n = read_at_once(file, &mut buf[filled..], offset + filled as u64)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "file truncated while sending",
            ));
        }
        filled += n;
    }
    Ok(buf.freeze())
}

#[cfg(unix)]
fn read_at_once(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::unix::fs::FileExt;
    file.read_at(buf, offset)
}

#[cfg(not(unix))]
fn read_at_once(file: &File, buf: &mut [u8], offset: u64) -> io::Result<usize> {
    use std::os::windows::fs::FileExt;
    file.seek_read(buf, offset)
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    fn temp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rix-ofc-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        dir.join("file.txt")
    }

    #[tokio::test]
    async fn reuses_descriptors_and_revalidates() {
        let path = temp_path("revalidate");
        std::fs::write(&path, b"one").unwrap();
        let cache = FileCache::new(CacheConfig {
            max: 8,
            inactive: Duration::from_secs(60),
            valid: Duration::from_secs(60),
        });
        let first = match cache.lookup(&path).await {
            Lookup::File(f) => f,
            _ => panic!("expected file"),
        };
        assert_eq!(first.len, 3);
        let second = match cache.lookup(&path).await {
            Lookup::File(f) => f,
            _ => panic!("expected file"),
        };
        assert_eq!(
            Arc::as_ptr(&first.file),
            Arc::as_ptr(&second.file),
            "warm lookup must reuse the cached descriptor"
        );
        let body = second.body(0, 3);
        let bytes = body.collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"one");
    }

    #[tokio::test]
    async fn picks_up_changes_after_valid_window() {
        let path = temp_path("changed");
        std::fs::write(&path, b"one").unwrap();
        let cache = FileCache::new(CacheConfig {
            max: 8,
            inactive: Duration::from_secs(60),
            valid: Duration::ZERO,
        });
        match cache.lookup(&path).await {
            Lookup::File(f) => assert_eq!(f.len, 3),
            _ => panic!("expected file"),
        }
        std::fs::write(&path, b"three").unwrap();
        match cache.lookup(&path).await {
            Lookup::File(f) => assert_eq!(f.len, 5),
            _ => panic!("expected file"),
        }
    }

    #[tokio::test]
    async fn reports_dirs_and_missing_paths() {
        let dir = std::env::temp_dir().join(format!("rix-ofc-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cache = FileCache::new(CacheConfig {
            max: 4,
            inactive: Duration::from_secs(60),
            valid: Duration::from_secs(60),
        });
        assert!(matches!(cache.lookup(&dir).await, Lookup::Dir));
        assert!(matches!(
            cache.lookup(&dir.join("nope").to_path_buf()).await,
            Lookup::Missing
        ));
    }

    #[tokio::test]
    async fn body_streams_a_range() {
        let path = temp_path("range");
        std::fs::write(&path, b"0123456789").unwrap();
        let file = OpenFile {
            file: Arc::new(std::fs::File::open(&path).unwrap()),
            len: 10,
            modified: None,
            etag: "\"x\"".into(),
        };
        let body = file.body(2, 5);
        let bytes = body.collect().await.unwrap().to_bytes();
        assert_eq!(&bytes[..], b"23456");
    }
}
