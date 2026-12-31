//! Virtual host selection and nginx-compatible location matching.

use std::collections::HashMap;
use std::sync::Arc;

use rix_core::config::{LocationConf, LocationMatcher, ScopeConf, ServerConf, ServerName};

pub struct LocationRt {
    pub conf: Arc<LocationConf>,
    pub access_log: Arc<rix_log::AccessLogger>,
    pub children: Vec<Arc<LocationRt>>,
    pub file_cache: Option<Arc<crate::http::file_cache::FileCache>>,
}

pub struct ServerRuntime {
    pub conf: Arc<ServerConf>,
    pub access_log: Arc<rix_log::AccessLogger>,
    pub locations: Vec<Arc<LocationRt>>,
    /// `open_file_cache` for this scope (inherited by locations unless overridden).
    pub file_cache: Option<Arc<crate::http::file_cache::FileCache>>,
    /// Set when a plugin requested automatic certificates (`autossl`).
    pub acme: Option<Arc<crate::acme::AcmeRuntime>>,
}

pub struct Router {
    by_port: HashMap<u16, Vec<Arc<ServerRuntime>>>,
}

/// Result of location matching.
pub struct Match<'a> {
    pub scope: &'a ScopeConf,
    pub prefix: String,
    pub matcher: LocationMatcher,
    pub location: Option<&'a Arc<LocationRt>>,
    pub internal: bool,
}

fn normalize_host(host: &str) -> String {
    let h = host.trim();
    // strip port from `Host: example.com:8080`
    let h = if h.starts_with('[') {
        h.split(']')
            .next()
            .map(|s| format!("{s}]"))
            .unwrap_or_default()
    } else {
        h.split(':').next().unwrap_or("").to_string()
    };
    h.trim_end_matches('.').to_ascii_lowercase()
}

impl Router {
    pub fn new(servers: &[Arc<ServerRuntime>]) -> Self {
        let mut by_port: HashMap<u16, Vec<Arc<ServerRuntime>>> = HashMap::new();
        for s in servers {
            let mut ports: Vec<u16> = s.conf.listens.iter().map(|l| l.port).collect();
            ports.sort_unstable();
            ports.dedup();
            for p in ports {
                by_port.entry(p).or_default().push(Arc::clone(s));
            }
        }
        Router { by_port }
    }

    pub fn servers_on(&self, port: u16) -> &[Arc<ServerRuntime>] {
        self.by_port.get(&port).map(|v| v.as_slice()).unwrap_or(&[])
    }

    /// nginx `server_name` precedence: exact → longest leading wildcard →
    /// longest trailing wildcard → first regex → `default_server` → first.
    pub fn select_server(&self, port: u16, host: &str) -> Option<Arc<ServerRuntime>> {
        let servers = self.servers_on(port);
        if servers.is_empty() {
            return None;
        }
        let host = normalize_host(host);
        if !host.is_empty() {
            for s in servers {
                if s.conf
                    .names
                    .iter()
                    .any(|n| matches!(n, ServerName::Exact(x) if *x == host))
                {
                    return Some(Arc::clone(s));
                }
            }
            let mut best: Option<(usize, &Arc<ServerRuntime>)> = None;
            for s in servers {
                for n in &s.conf.names {
                    if let ServerName::LeadingWildcard(suffix) = n {
                        if host.ends_with(suffix.as_str()) && host.len() > suffix.len() {
                            let len = suffix.len();
                            if best.as_ref().map(|(l, _)| len > *l).unwrap_or(true) {
                                best = Some((len, s));
                            }
                        }
                    }
                }
            }
            if let Some((_, s)) = best {
                return Some(Arc::clone(s));
            }
            let mut best: Option<(usize, &Arc<ServerRuntime>)> = None;
            for s in servers {
                for n in &s.conf.names {
                    if let ServerName::TrailingWildcard(prefix) = n {
                        if host.starts_with(prefix.as_str()) && host.len() > prefix.len() {
                            let len = prefix.len();
                            if best.as_ref().map(|(l, _)| len > *l).unwrap_or(true) {
                                best = Some((len, s));
                            }
                        }
                    }
                }
            }
            if let Some((_, s)) = best {
                return Some(Arc::clone(s));
            }
            for s in servers {
                for n in &s.conf.names {
                    if let ServerName::Regex(re) = n {
                        if re.is_match(&host) {
                            return Some(Arc::clone(s));
                        }
                    }
                }
            }
        }
        for s in servers {
            if s.conf
                .listens
                .iter()
                .any(|l| l.port == port && l.default_server)
            {
                return Some(Arc::clone(s));
            }
        }
        Some(Arc::clone(&servers[0]))
    }

    /// Match a location against `path` (already normalized, no query string).
    pub fn match_location<'a>(&self, server: &'a ServerRuntime, path: &str) -> Match<'a> {
        match find_location(&server.locations, path) {
            Some(loc) => Match {
                scope: &loc.conf.scope,
                prefix: loc.conf.pattern.clone(),
                matcher: loc.conf.matcher.clone(),
                location: Some(loc),
                internal: loc.conf.scope.internal,
            },
            None => Match {
                scope: &server.conf.scope,
                prefix: "/".to_string(),
                matcher: LocationMatcher::Prefix,
                location: None,
                internal: false,
            },
        }
    }
}

fn find_location<'a>(nodes: &'a [Arc<LocationRt>], path: &str) -> Option<&'a Arc<LocationRt>> {
    // 1. exact match
    for n in nodes {
        if n.conf.matcher == LocationMatcher::Exact && n.conf.pattern == path {
            return Some(descend(n, path));
        }
    }
    // 2. longest prefix
    let mut best: Option<&Arc<LocationRt>> = None;
    let mut best_len = 0usize;
    for n in nodes {
        if matches!(
            n.conf.matcher,
            LocationMatcher::Prefix | LocationMatcher::PrefixNoRegex
        ) && path.starts_with(&n.conf.pattern)
            && n.conf.pattern.len() >= best_len
        {
            best = Some(n);
            best_len = n.conf.pattern.len();
        }
    }
    if let Some(n) = best {
        if n.conf.matcher == LocationMatcher::PrefixNoRegex {
            return Some(descend(n, path));
        }
    }
    // 3. regex in declaration order
    for n in nodes {
        if matches!(
            n.conf.matcher,
            LocationMatcher::Regex | LocationMatcher::RegexCi
        ) {
            if let Some(re) = &n.conf.regex {
                if re.is_match(path) {
                    return Some(descend(n, path));
                }
            }
        }
    }
    best.map(|n| descend(n, path))
}

/// Deepest matching child for nested locations.
fn descend<'a>(node: &'a Arc<LocationRt>, path: &str) -> &'a Arc<LocationRt> {
    if node.children.is_empty() {
        return node;
    }
    find_location(&node.children, path).unwrap_or(node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rix_core::config::{LocationConf, ScopeConf, ServerConf, ServerName};
    use rix_log::AccessLogger;

    fn loc(matcher: LocationMatcher, pattern: &str, children: Vec<LocationConf>) -> LocationConf {
        LocationConf {
            matcher,
            pattern: pattern.into(),
            regex: None,
            children,
            scope: ScopeConf {
                root: Some(format!("/srv{pattern}").into()),
                ..Default::default()
            },
        }
    }

    fn server(locations: Vec<LocationConf>, names: Vec<ServerName>) -> Arc<ServerRuntime> {
        let conf = ServerConf {
            id: 0,
            listens: vec![rix_core::config::ListenConf {
                addr: "127.0.0.1".parse().unwrap(),
                port: 80,
                ssl: false,
                http2: false,
                quic: false,
                default_server: false,
                reuseport: false,
                udp: false,
                proxy_protocol: false,
            }],
            ssl_protocols: vec![],
            names,
            ssl: None,
            scope: ScopeConf::default(),
            locations,
            plugin_directives: Vec::new(),
            display_name: "test".into(),
        };
        Arc::new(ServerRuntime {
            conf: Arc::new(conf),
            access_log: Arc::new(AccessLogger::new(&[], &Default::default()).unwrap()),
            locations: Vec::new(),
            file_cache: None,
            acme: None,
        })
    }

    fn runtime_locations(locs: &[LocationConf]) -> Vec<Arc<LocationRt>> {
        locs.iter()
            .map(|l| {
                Arc::new(LocationRt {
                    conf: Arc::new(l.clone()),
                    access_log: Arc::new(AccessLogger::new(&[], &Default::default()).unwrap()),
                    children: runtime_locations(&l.children),
                    file_cache: None,
                })
            })
            .collect()
    }

    #[test]
    fn priority() {
        let mut regex = loc(LocationMatcher::Regex, r"\.php$", vec![]);
        regex.regex = Some(regex::Regex::new(r"\.php$").unwrap());
        let locs = vec![
            loc(LocationMatcher::Prefix, "/", vec![]),
            loc(LocationMatcher::Prefix, "/static/", vec![]),
            loc(LocationMatcher::PrefixNoRegex, "/assets/", vec![]),
            loc(LocationMatcher::Exact, "/exact", vec![]),
            regex,
        ];
        let srv = server(locs.clone(), vec![ServerName::Exact("a.com".into())]);
        let rt = ServerRuntime {
            conf: Arc::clone(&srv.conf),
            access_log: Arc::clone(&srv.access_log),
            locations: runtime_locations(&locs),
            file_cache: None,
            acme: None,
        };
        let router = Router::new(&[Arc::new(rt)]);
        let r = router.select_server(80, "a.com").unwrap();
        assert_eq!(router.match_location(&r, "/exact").prefix, "/exact");
        assert_eq!(router.match_location(&r, "/static/a.js").prefix, "/static/");
        // ^~ wins over regex
        assert_eq!(
            router.match_location(&r, "/assets/x.php").prefix,
            "/assets/"
        );
        assert_eq!(router.match_location(&r, "/x.php").prefix, r"\.php$");
        assert_eq!(router.match_location(&r, "/other").prefix, "/");
    }

    #[test]
    fn server_name_precedence() {
        let a = server(vec![], vec![ServerName::Exact("www.example.com".into())]);
        let b = server(
            vec![],
            vec![ServerName::LeadingWildcard(".example.com".into())],
        );
        let c = server(vec![], vec![ServerName::Exact(String::new())]);
        let router = Router::new(&[c, a, b]);
        let s = router.select_server(80, "www.example.com").unwrap();
        assert!(s
            .conf
            .names
            .iter()
            .any(|n| matches!(n, ServerName::Exact(x) if x == "www.example.com")));
        let s = router.select_server(80, "api.example.com").unwrap();
        assert!(s
            .conf
            .names
            .iter()
            .any(|n| matches!(n, ServerName::LeadingWildcard(_))));
    }

    #[test]
    fn wildcard_normalization() {
        assert_eq!(normalize_host("Example.COM:8080"), "example.com");
        assert_eq!(normalize_host("example.com."), "example.com");
    }
}
