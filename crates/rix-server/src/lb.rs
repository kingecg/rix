//! Upstream groups: load-balancing policies, passive health checks, sticky
//! sessions.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rix_core::config::{LbPolicy, UpstreamConf};

struct Node {
    addr: SocketAddr,
    weight: u32,
    max_fails: u32,
    fail_timeout: Duration,
    backup: bool,
    down: bool,
    active: AtomicU32,
    fails: AtomicU32,
    down_until: AtomicU64,
}

pub struct Upstream {
    pub conf: Arc<UpstreamConf>,
    nodes: Vec<Node>,
    /// Weighted round-robin expansion (weights capped to keep memory bounded).
    slots: Vec<usize>,
    /// Consistent-hash ring: (hash, node index), sorted by hash.
    ring: Vec<(u64, usize)>,
    counter: AtomicU64,
    rng: AtomicU64,
    tokens: HashMap<String, usize>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub fn hash64(data: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut h);
    h.finish()
}

impl Upstream {
    pub fn new(conf: Arc<UpstreamConf>) -> Self {
        let mut nodes = Vec::with_capacity(conf.nodes.len());
        let mut slots = Vec::new();
        let mut ring = Vec::new();
        let mut tokens = HashMap::new();
        for (i, n) in conf.nodes.iter().enumerate() {
            nodes.push(Node {
                addr: n.addr,
                weight: n.weight,
                max_fails: n.max_fails,
                fail_timeout: n.fail_timeout,
                backup: n.backup,
                down: n.down,
                active: AtomicU32::new(0),
                fails: AtomicU32::new(0),
                down_until: AtomicU64::new(0),
            });
            let w = n.weight.clamp(1, 100) as usize;
            for _ in 0..w {
                slots.push(i);
            }
            for v in 0..64u64 {
                ring.push((hash64(&format!("{}#{v}", n.addr)), i));
            }
            tokens.insert(format!("{:x}", hash64(&n.addr.to_string())), i);
        }
        ring.sort_by_key(|(h, _)| *h);
        Upstream {
            conf,
            nodes,
            slots,
            ring,
            counter: AtomicU64::new(0),
            rng: AtomicU64::new(0x9E37_79B9_7F4A_7C15),
            tokens,
        }
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn addr(&self, idx: usize) -> Option<SocketAddr> {
        self.nodes.get(idx).map(|n| n.addr)
    }

    pub fn token(&self, idx: usize) -> Option<String> {
        self.nodes
            .get(idx)
            .map(|n| format!("{:x}", hash64(&n.addr.to_string())))
    }

    pub fn find_by_token(&self, token: &str) -> Option<usize> {
        self.tokens.get(token).copied()
    }

    fn is_alive(&self, idx: usize) -> bool {
        let n = &self.nodes[idx];
        if n.down {
            return false;
        }
        let until = n.down_until.load(Ordering::Relaxed);
        until == 0 || now_ms() >= until
    }

    fn candidates(&self, exclude: &[usize]) -> Vec<usize> {
        let primary: Vec<usize> = (0..self.nodes.len())
            .filter(|i| !self.nodes[*i].backup && !exclude.contains(i) && self.is_alive(*i))
            .collect();
        if !primary.is_empty() {
            return primary;
        }
        (0..self.nodes.len())
            .filter(|i| self.nodes[*i].backup && !exclude.contains(i) && self.is_alive(*i))
            .collect()
    }

    /// Pick a node. `key` feeds `ip_hash` / `hash` policies, `exclude` lists
    /// nodes already tried for this request.
    pub fn select(&self, key: &str, exclude: &[usize]) -> Option<usize> {
        let cands = self.candidates(exclude);
        if cands.is_empty() {
            return None;
        }
        match &self.conf.policy {
            LbPolicy::RoundRobin => {
                let mut best = None;
                for _ in 0..self.slots.len() {
                    let n = self.counter.fetch_add(1, Ordering::Relaxed) as usize;
                    let idx = self.slots[n % self.slots.len()];
                    if cands.contains(&idx) {
                        best = Some(idx);
                        break;
                    }
                }
                best.or_else(|| Some(cands[0]))
            }
            LbPolicy::LeastConn => {
                let mut best = cands[0];
                let mut best_score = f64::MAX;
                for idx in &cands {
                    let n = &self.nodes[*idx];
                    let score = f64::from(n.active.load(Ordering::Relaxed) + 1)
                        / f64::from(n.weight.max(1));
                    if score < best_score {
                        best_score = score;
                        best = *idx;
                    }
                }
                Some(best)
            }
            LbPolicy::IpHash => {
                let h = hash64(key);
                Some(cands[(h % cands.len() as u64) as usize])
            }
            LbPolicy::Hash(_) => {
                let h = hash64(key);
                if self.conf.consistent {
                    if let Some(idx) = self.consistent_lookup(h, &cands) {
                        return Some(idx);
                    }
                }
                Some(cands[(h % cands.len() as u64) as usize])
            }
            LbPolicy::Random => {
                let mut x = self.rng.load(Ordering::Relaxed);
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                self.rng.store(x, Ordering::Relaxed);
                Some(cands[(x % cands.len() as u64) as usize])
            }
        }
    }

    fn consistent_lookup(&self, h: u64, cands: &[usize]) -> Option<usize> {
        if self.ring.is_empty() {
            return None;
        }
        let pos = self.ring.partition_point(|(rh, _)| *rh < h);
        for step in 0..self.ring.len() {
            let (_, idx) = self.ring[(pos + step) % self.ring.len()];
            if cands.contains(&idx) {
                return Some(idx);
            }
        }
        None
    }

    pub fn begin(&self, idx: usize) {
        if let Some(n) = self.nodes.get(idx) {
            n.active.fetch_add(1, Ordering::Relaxed);
        }
    }

    pub fn end(&self, idx: usize) {
        if let Some(n) = self.nodes.get(idx) {
            let _ = n
                .active
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                    Some(v.saturating_sub(1))
                });
        }
    }

    pub fn report_failure(&self, idx: usize) {
        if let Some(n) = self.nodes.get(idx) {
            let fails = n.fails.fetch_add(1, Ordering::Relaxed) + 1;
            if n.max_fails > 0 && fails >= n.max_fails {
                let until = now_ms() + n.fail_timeout.as_millis() as u64;
                n.down_until.store(until, Ordering::Relaxed);
                n.fails.store(0, Ordering::Relaxed);
            }
        }
    }

    pub fn report_success(&self, idx: usize) {
        if let Some(n) = self.nodes.get(idx) {
            n.fails.store(0, Ordering::Relaxed);
            n.down_until.store(0, Ordering::Relaxed);
        }
    }

    pub fn is_node_alive(&self, idx: usize) -> bool {
        self.is_alive(idx)
    }

    pub fn alive_count(&self) -> usize {
        (0..self.nodes.len()).filter(|i| self.is_alive(*i)).count()
    }
}

/// Keeps a node's active connection count raised for as long as the guard
/// lives, so `least_conn` sees the in-flight request.
pub struct ActiveGuard {
    upstream: Arc<Upstream>,
    idx: usize,
}

impl ActiveGuard {
    pub fn new(upstream: Arc<Upstream>, idx: usize) -> Self {
        upstream.begin(idx);
        ActiveGuard { upstream, idx }
    }
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.upstream.end(self.idx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rix_core::config::UpstreamNodeConf;

    fn node(port: u16, weight: u32, backup: bool) -> UpstreamNodeConf {
        UpstreamNodeConf {
            addr: SocketAddr::from(([127, 0, 0, 1], port)),
            host: "127.0.0.1".into(),
            weight,
            max_fails: 1,
            fail_timeout: Duration::from_secs(10),
            backup,
            down: false,
            ssl: false,
        }
    }

    fn upstream(policy: LbPolicy, nodes: Vec<UpstreamNodeConf>, consistent: bool) -> Upstream {
        Upstream::new(Arc::new(UpstreamConf {
            name: "test".into(),
            nodes,
            policy,
            consistent,
            keepalive: None,
            sticky: None,
        }))
    }

    #[test]
    fn weighted_round_robin() {
        let up = upstream(
            LbPolicy::RoundRobin,
            vec![node(1, 2, false), node(2, 1, false)],
            false,
        );
        let mut counts = [0usize; 2];
        for _ in 0..300 {
            let idx = up.select("", &[]).unwrap();
            counts[idx] += 1;
            up.begin(idx);
            up.end(idx);
        }
        assert_eq!(counts[0], 200);
        assert_eq!(counts[1], 100);
    }

    #[test]
    fn backup_only_when_primary_down() {
        let up = upstream(
            LbPolicy::RoundRobin,
            vec![node(1, 1, false), node(2, 1, true)],
            false,
        );
        assert_eq!(up.select("", &[]), Some(0));
        up.report_failure(0);
        assert_eq!(up.select("", &[]), Some(1));
    }

    #[test]
    fn ip_hash_stable() {
        let up = upstream(
            LbPolicy::IpHash,
            vec![node(1, 1, false), node(2, 1, false), node(3, 1, false)],
            false,
        );
        let a = up.select("10.0.0.1", &[]);
        let b = up.select("10.0.0.1", &[]);
        assert_eq!(a, b);
    }

    #[test]
    fn sticky_tokens() {
        let up = upstream(
            LbPolicy::RoundRobin,
            vec![node(1, 1, false), node(2, 1, false)],
            false,
        );
        let token = up.token(1).unwrap();
        assert_eq!(up.find_by_token(&token), Some(1));
    }

    #[test]
    fn least_conn_counts_in_flight_requests() {
        let up = Arc::new(upstream(
            LbPolicy::LeastConn,
            vec![node(1, 1, false), node(2, 1, false)],
            false,
        ));
        assert_eq!(up.select("", &[]), Some(0));
        {
            let _guard = ActiveGuard::new(Arc::clone(&up), 0);
            assert_eq!(up.select("", &[]), Some(1), "busy node must be avoided");
        }
        assert_eq!(
            up.select("", &[]),
            Some(0),
            "guard release restores balance"
        );
    }
}
