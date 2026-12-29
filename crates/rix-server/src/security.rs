//! Access control, rate limiting, basic auth and referer validation.

use std::collections::HashMap;
use std::io;
use std::net::IpAddr;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use base64::Engine;
use dashmap::DashMap;
use sha1::Digest;
use subtle::ConstantTimeEq;

use rix_core::config::{AccessRule, RefererConf, RefererPattern, ServerName};

// ---------------------------------------------------------------------------
// allow / deny
// ---------------------------------------------------------------------------

/// Evaluate rules in declaration order; the first matching rule wins.
/// Default is allow (nginx semantics).
pub fn access_allowed(rules: &[AccessRule], ip: IpAddr) -> bool {
    for rule in rules {
        match rule {
            AccessRule::Allow(net) if net.contains(&ip) => return true,
            AccessRule::Deny(net) if net.contains(&ip) => return false,
            _ => {}
        }
    }
    true
}

// ---------------------------------------------------------------------------
// limit_req (token bucket)
// ---------------------------------------------------------------------------

struct Bucket {
    tokens: f64,
    last: Instant,
    seen: Instant,
}

pub struct RateLimiter {
    rate: f64,
    buckets: DashMap<String, Bucket>,
    ops: AtomicU64,
}

impl RateLimiter {
    pub fn new(rate_per_sec: f64) -> Self {
        RateLimiter {
            rate: rate_per_sec,
            buckets: DashMap::new(),
            ops: AtomicU64::new(0),
        }
    }

    /// Returns `true` when the request is within the allowed rate.
    /// `burst` requests may exceed the sustained rate; excess is rejected
    /// (nginx `nodelay` behaviour).
    pub fn check(&self, key: &str, burst: u32) -> bool {
        let capacity = f64::from(burst) + 1.0;
        let now = Instant::now();
        let mut allowed = false;
        self.buckets
            .entry(key.to_string())
            .and_modify(|b| {
                let elapsed = now.duration_since(b.last).as_secs_f64();
                b.tokens = (b.tokens + elapsed * self.rate).min(capacity);
                b.last = now;
                b.seen = now;
                if b.tokens >= 1.0 {
                    b.tokens -= 1.0;
                    allowed = true;
                }
            })
            .or_insert_with(|| {
                allowed = true;
                Bucket {
                    tokens: capacity - 1.0,
                    last: now,
                    seen: now,
                }
            });
        if self
            .ops
            .fetch_add(1, Ordering::Relaxed)
            .is_multiple_of(8192)
        {
            self.cleanup(now);
        }
        allowed
    }

    fn cleanup(&self, now: Instant) {
        self.buckets
            .retain(|_, b| now.duration_since(b.seen).as_secs() < 600);
    }

    pub fn tracked_keys(&self) -> usize {
        self.buckets.len()
    }
}

// ---------------------------------------------------------------------------
// limit_conn
// ---------------------------------------------------------------------------

pub struct ConnLimiter {
    counts: DashMap<String, u32>,
}

impl ConnLimiter {
    pub fn new() -> Self {
        ConnLimiter {
            counts: DashMap::new(),
        }
    }

    pub fn acquire(self: &Arc<Self>, key: String, limit: u32) -> Option<ConnGuard> {
        let mut entry = self.counts.entry(key.clone()).or_insert(0);
        if *entry >= limit {
            return None;
        }
        *entry += 1;
        drop(entry);
        Some(ConnGuard {
            limiter: Arc::clone(self),
            key,
        })
    }
}

impl Default for ConnLimiter {
    fn default() -> Self {
        Self::new()
    }
}

pub struct ConnGuard {
    limiter: Arc<ConnLimiter>,
    key: String,
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        if let Some(mut e) = self.limiter.counts.get_mut(&self.key) {
            *e = e.saturating_sub(1);
        }
        let empty = self
            .limiter
            .counts
            .get(&self.key)
            .map(|v| *v == 0)
            .unwrap_or(false);
        if empty {
            self.limiter.counts.remove(&self.key);
        }
    }
}

// ---------------------------------------------------------------------------
// auth_basic
// ---------------------------------------------------------------------------

pub struct Htpasswd {
    users: HashMap<String, String>,
}

impl Htpasswd {
    pub fn load(path: &Path) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        let mut users = HashMap::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((user, hash)) = line.split_once(':') {
                users.insert(user.trim().to_string(), hash.trim().to_string());
            }
        }
        Ok(Htpasswd { users })
    }

    pub fn verify(&self, user: &str, password: &str) -> bool {
        let Some(hash) = self.users.get(user) else {
            return false;
        };
        verify_password(password, hash)
    }
}

pub fn verify_password(password: &str, stored: &str) -> bool {
    if let Some(rest) = stored.strip_prefix("{PLAIN}") {
        return ct_eq(password.as_bytes(), rest.as_bytes());
    }
    if let Some(rest) = stored.strip_prefix("{SHA}") {
        let mut h = sha1::Sha1::new();
        h.update(password.as_bytes());
        let digest = h.finalize();
        let b64 = base64::engine::general_purpose::STANDARD.encode(digest);
        return ct_eq(b64.as_bytes(), rest.as_bytes());
    }
    if let Some(rest) = stored.strip_prefix("$apr1$") {
        let Some(salt) = rest.split('$').next() else {
            return false;
        };
        let computed = apr1_hash(password, salt);
        return ct_eq(computed.as_bytes(), stored.as_bytes());
    }
    if stored.starts_with("$2a$") || stored.starts_with("$2b$") || stored.starts_with("$2y$") {
        return bcrypt::verify(password, stored).unwrap_or(false);
    }
    // Bare values are treated as plain text (common in dev fixtures).
    ct_eq(password.as_bytes(), stored.as_bytes())
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.ct_eq(b).into()
}

const ITOA64: &[u8] = b"./0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

fn to64(mut v: u32, n: usize, out: &mut String) {
    for _ in 0..n {
        out.push(ITOA64[(v & 0x3f) as usize] as char);
        v >>= 6;
    }
}

/// Apache `$apr1$` (MD5-crypt) password hash.
pub fn apr1_hash(password: &str, salt: &str) -> String {
    use md5::{Digest as _, Md5};
    let pw = password.as_bytes();
    let salt = salt.trim_start_matches('$');
    let salt = salt.split('$').next().unwrap_or("");
    let magic = b"$apr1$";

    // alt = MD5(pw || salt || pw)
    let mut alt_ctx = Md5::new();
    alt_ctx.update(pw);
    alt_ctx.update(salt.as_bytes());
    alt_ctx.update(pw);
    let alt = alt_ctx.finalize();

    // ctx = MD5(pw || magic || salt || alt-chunks || length-bits)
    let mut ctx = Md5::new();
    ctx.update(pw);
    ctx.update(magic);
    ctx.update(salt.as_bytes());
    let mut pl = pw.len();
    while pl > 0 {
        let take = pl.min(16);
        ctx.update(&alt[..take]);
        pl -= take;
    }
    let mut i = pw.len();
    while i > 0 {
        if i & 1 != 0 {
            ctx.update([0u8]);
        } else if !pw.is_empty() {
            ctx.update(&pw[..1]);
        }
        i >>= 1;
    }
    let mut digest = ctx.finalize();

    for round in 0..1000 {
        let mut ctx = Md5::new();
        if round & 1 != 0 {
            ctx.update(pw);
        } else {
            ctx.update(digest);
        }
        if round % 3 != 0 {
            ctx.update(salt.as_bytes());
        }
        if round % 7 != 0 {
            ctx.update(pw);
        }
        if round & 1 != 0 {
            ctx.update(digest);
        } else {
            ctx.update(pw);
        }
        digest = ctx.finalize();
    }

    let d = digest;
    let mut out = String::with_capacity(64);
    out.push_str("$apr1$");
    out.push_str(salt);
    out.push('$');
    to64(
        u32::from(d[0]) << 16 | u32::from(d[6]) << 8 | u32::from(d[12]),
        4,
        &mut out,
    );
    to64(
        u32::from(d[1]) << 16 | u32::from(d[7]) << 8 | u32::from(d[13]),
        4,
        &mut out,
    );
    to64(
        u32::from(d[2]) << 16 | u32::from(d[8]) << 8 | u32::from(d[14]),
        4,
        &mut out,
    );
    to64(
        u32::from(d[3]) << 16 | u32::from(d[9]) << 8 | u32::from(d[15]),
        4,
        &mut out,
    );
    to64(
        u32::from(d[4]) << 16 | u32::from(d[10]) << 8 | u32::from(d[5]),
        4,
        &mut out,
    );
    to64(u32::from(d[11]), 2, &mut out);
    out
}

// ---------------------------------------------------------------------------
// valid_referers
// ---------------------------------------------------------------------------

/// `true` when the request referer passes the configured check.
pub fn referer_allowed(
    conf: &RefererConf,
    referer: Option<&str>,
    host: &str,
    names: &[ServerName],
) -> bool {
    let Some(referer) = referer.filter(|r| !r.is_empty()) else {
        return conf
            .patterns
            .iter()
            .any(|p| matches!(p, RefererPattern::None));
    };
    let lower = referer.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return conf
            .patterns
            .iter()
            .any(|p| matches!(p, RefererPattern::Blocked));
    }
    let ref_host = referer
        .split_once("://")
        .map(|(_, rest)| rest.split('/').next().unwrap_or(""))
        .unwrap_or("")
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    for p in &conf.patterns {
        match p {
            RefererPattern::None | RefererPattern::Blocked => {}
            RefererPattern::Domain(d) => {
                let d = d.to_ascii_lowercase();
                let d = d.trim_start_matches('.');
                if ref_host == d || ref_host.ends_with(&format!(".{d}")) {
                    return true;
                }
            }
            RefererPattern::Wildcard(w) => {
                let w = w.to_ascii_lowercase();
                if let Some(suffix) = w.strip_prefix("*.") {
                    if ref_host == suffix || ref_host.ends_with(&format!(".{suffix}")) {
                        return true;
                    }
                } else if let Some(prefix) = w.strip_suffix(".*") {
                    if ref_host.starts_with(&format!("{prefix}.")) {
                        return true;
                    }
                } else if w == ref_host {
                    return true;
                }
            }
            RefererPattern::Regex(re) => {
                if re.is_match(referer) {
                    return true;
                }
            }
        }
    }
    if conf.server_names {
        for n in names {
            match n {
                ServerName::Exact(name) if *name == ref_host => return true,
                ServerName::Exact(name) if *name == host => {
                    if ref_host == host {
                        return true;
                    }
                }
                ServerName::LeadingWildcard(suffix) => {
                    if ref_host.ends_with(suffix) {
                        return true;
                    }
                }
                ServerName::TrailingWildcard(prefix) => {
                    if ref_host.starts_with(prefix) {
                        return true;
                    }
                }
                ServerName::Regex(re) if re.is_match(&ref_host) => {
                    return true;
                }
                _ => {}
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::str::FromStr;

    #[test]
    fn access_rules() {
        let rules = vec![
            AccessRule::Deny(ipnet::IpNet::from_str("10.0.0.0/8").unwrap()),
            AccessRule::Allow(ipnet::IpNet::from_str("0.0.0.0/0").unwrap()),
        ];
        assert!(!access_allowed(&rules, "10.1.2.3".parse().unwrap()));
        assert!(access_allowed(&rules, "192.168.1.1".parse().unwrap()));
        assert!(access_allowed(&[], "1.1.1.1".parse().unwrap()));
    }

    #[test]
    fn rate_limit_burst() {
        let limiter = RateLimiter::new(1.0);
        assert!(limiter.check("k", 0));
        assert!(!limiter.check("k", 0));
        let limiter = RateLimiter::new(1.0);
        assert!(limiter.check("k", 2));
        assert!(limiter.check("k", 2));
        assert!(limiter.check("k", 2));
        assert!(!limiter.check("k", 2));
    }

    #[test]
    fn conn_limit() {
        let limiter = Arc::new(ConnLimiter::new());
        let g1 = limiter.acquire("a".into(), 2).unwrap();
        let _g2 = limiter.acquire("a".into(), 2).unwrap();
        assert!(limiter.acquire("a".into(), 2).is_none());
        drop(g1);
        assert!(limiter.acquire("a".into(), 2).is_some());
    }

    #[test]
    fn apr1_roundtrip() {
        let hash = apr1_hash("s3cret", "XyZ123ab");
        assert!(hash.starts_with("$apr1$XyZ123ab$"));
        assert!(verify_password("s3cret", &hash));
        assert!(!verify_password("wrong", &hash));
        assert_eq!(hash.len(), "$apr1$".len() + 8 + 1 + 22);
    }

    #[test]
    fn sha_and_plain() {
        assert!(verify_password("pass", "{PLAIN}pass"));
        assert!(!verify_password("pass", "{PLAIN}other"));
        let mut h = sha1::Sha1::new();
        h.update(b"pass");
        let b64 = base64::engine::general_purpose::STANDARD.encode(h.finalize());
        assert!(verify_password("pass", &format!("{{SHA}}{b64}")));
    }

    #[test]
    fn referers() {
        let conf = RefererConf {
            server_names: true,
            patterns: vec![
                RefererPattern::None,
                RefererPattern::Domain("good.com".into()),
            ],
        };
        let names = vec![ServerName::Exact("site.com".into())];
        assert!(referer_allowed(&conf, None, "site.com", &names));
        assert!(referer_allowed(
            &conf,
            Some("https://good.com/x"),
            "site.com",
            &names
        ));
        assert!(referer_allowed(
            &conf,
            Some("https://site.com/x"),
            "site.com",
            &names
        ));
        assert!(!referer_allowed(
            &conf,
            Some("https://evil.com/x"),
            "site.com",
            &names
        ));
    }
}
