//! Runtime state construction: loggers, upstreams, limiters, plugins, auth files.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rix_core::config::{AccessLogConf, HttpConf, LocationConf, ServerConf, ServerName};
use rix_log::{AccessLogger, ErrorLog};

use crate::acme::AcmeRuntime;
use crate::http::file_cache::{CacheConfig, FileCache};
use crate::http::proxy::ProxyClient;
use crate::lb::Upstream;
use crate::plugin::PluginRegistry;
use crate::router::{LocationRt, Router, ServerRuntime};
use crate::security::{ConnLimiter, Htpasswd, RateLimiter};

/// One `open_file_cache` instance per distinct parameter set; scopes that
/// resolve to the same `max`/`inactive`/`valid` share it.
type FileCaches = HashMap<(usize, u64, u64), Arc<FileCache>>;

fn file_cache_for(
    conf: &rix_core::config::OpenFileCacheConf,
    caches: &mut FileCaches,
) -> Option<Arc<FileCache>> {
    let cfg = CacheConfig::from_conf(conf)?;
    let key = (
        cfg.max,
        cfg.inactive.as_millis() as u64,
        cfg.valid.as_millis() as u64,
    );
    Some(Arc::clone(
        caches.entry(key).or_insert_with(|| FileCache::new(cfg)),
    ))
}

pub struct RateLimiterInstance {
    pub limiter: Arc<RateLimiter>,
    pub key: String,
}

pub struct ConnLimiterInstance {
    pub limiter: Arc<ConnLimiter>,
    pub key: String,
}

pub struct HttpRuntime {
    pub http: Arc<HttpConf>,
    pub router: Router,
    pub upstreams: HashMap<String, Arc<Upstream>>,
    pub htpasswd: HashMap<PathBuf, Arc<Htpasswd>>,
    pub rate_limiters: HashMap<String, RateLimiterInstance>,
    pub conn_limiters: HashMap<String, ConnLimiterInstance>,
    pub plugins: Arc<PluginRegistry>,
    pub error_log: Arc<ErrorLog>,
    pub types: HashMap<String, String>,
    pub default_type: String,
    pub client: Arc<ProxyClient>,
    pub servers: Vec<Arc<ServerRuntime>>,
    pub loggers: Vec<Arc<AccessLogger>>,
    /// Context for requests whose local port has no matching server block
    /// (http-level scope, logger and no locations).
    pub fallback: Arc<ServerRuntime>,
}

struct LoggerCache<'a> {
    formats: &'a HashMap<String, rix_core::logfmt::LogFormat>,
    map: HashMap<String, Arc<AccessLogger>>,
}

impl<'a> LoggerCache<'a> {
    fn get(&mut self, confs: &Option<Vec<AccessLogConf>>) -> anyhow::Result<Arc<AccessLogger>> {
        let Some(confs) = confs else {
            return Ok(Arc::new(AccessLogger::default()));
        };
        if confs.is_empty() {
            return Ok(Arc::new(AccessLogger::default()));
        }
        let key = format!("{confs:?}");
        if let Some(l) = self.map.get(&key) {
            return Ok(Arc::clone(l));
        }
        let logger = Arc::new(AccessLogger::new(confs, self.formats)?);
        self.map.insert(key, Arc::clone(&logger));
        Ok(logger)
    }
}

pub fn build_http_runtime(
    http: Arc<HttpConf>,
    plugins: Arc<PluginRegistry>,
    error_log: Arc<ErrorLog>,
    prefix: &Path,
) -> anyhow::Result<Arc<HttpRuntime>> {
    let mut upstreams = HashMap::new();
    for (name, conf) in &http.upstreams {
        upstreams.insert(name.clone(), Arc::new(Upstream::new(Arc::clone(conf))));
    }

    let mut cache = LoggerCache {
        formats: &http.log_formats,
        map: HashMap::new(),
    };
    let mut file_caches = FileCaches::new();
    let mut auth_paths: Vec<PathBuf> = Vec::new();

    let mut servers = Vec::new();
    // http-01 validation always hits port 80, whatever port the ssl server
    // itself uses; without a plain listener there the challenge cannot be
    // answered.
    let plain_http_on_80 = http
        .servers
        .iter()
        .flat_map(|s| s.listens.iter())
        .any(|l| l.port == 80 && !l.quic);
    for srv in &http.servers {
        let access_log = cache.get(&srv.scope.access_log)?;
        let file_cache = file_cache_for(&srv.scope.open_file_cache, &mut file_caches);
        let locations = build_locations(
            srv,
            &srv.locations,
            &mut cache,
            &mut auth_paths,
            &mut file_caches,
        )?;
        collect_auth(&srv.scope, &mut auth_paths);
        let acme = build_acme(srv, &plugins, &error_log, prefix, plain_http_on_80)?;
        servers.push(Arc::new(ServerRuntime {
            conf: Arc::clone(srv),
            access_log,
            file_cache,
            locations,
            acme,
        }));
    }

    let router = Router::new(&servers);

    let mut htpasswd = HashMap::new();
    for path in auth_paths {
        let passwd = Htpasswd::load(&path)
            .map_err(|e| anyhow::anyhow!("cannot load {}: {e}", path.display()))?;
        htpasswd.insert(path, Arc::new(passwd));
    }

    let mut rate_limiters = HashMap::new();
    for (name, zone) in &http.limit_req_zones {
        rate_limiters.insert(
            name.clone(),
            RateLimiterInstance {
                limiter: Arc::new(RateLimiter::new(zone.rate)),
                key: zone.key.clone(),
            },
        );
    }
    let mut conn_limiters = HashMap::new();
    for (name, zone) in &http.limit_conn_zones {
        conn_limiters.insert(
            name.clone(),
            ConnLimiterInstance {
                limiter: Arc::new(ConnLimiter::new()),
                key: zone.key.clone(),
            },
        );
    }

    let fallback_logger = cache.get(&http.scope.access_log)?;
    let fallback_cache = file_cache_for(&http.scope.open_file_cache, &mut file_caches);
    let fallback = Arc::new(ServerRuntime {
        conf: Arc::new(ServerConf {
            id: usize::MAX,
            listens: Vec::new(),
            names: Vec::new(),
            ssl: None,
            ssl_protocols: Vec::new(),
            scope: http.scope.clone(),
            locations: Vec::new(),
            plugin_directives: Vec::new(),
            display_name: "http".into(),
        }),
        access_log: fallback_logger,
        locations: Vec::new(),
        file_cache: fallback_cache,
        acme: None,
    });

    let loggers: Vec<Arc<AccessLogger>> = cache.map.values().cloned().collect();
    Ok(Arc::new(HttpRuntime {
        types: http.types.clone(),
        default_type: http.default_type.clone(),
        http,
        router,
        upstreams,
        htpasswd,
        rate_limiters,
        conn_limiters,
        plugins,
        error_log,
        client: ProxyClient::new()?,
        servers,
        loggers,
        fallback,
    }))
}

fn build_locations(
    srv: &Arc<ServerConf>,
    locs: &[LocationConf],
    cache: &mut LoggerCache,
    auth_paths: &mut Vec<PathBuf>,
    file_caches: &mut FileCaches,
) -> anyhow::Result<Vec<Arc<LocationRt>>> {
    let mut out = Vec::new();
    for loc in locs {
        let access_log = cache.get(&loc.scope.access_log)?;
        let file_cache = file_cache_for(&loc.scope.open_file_cache, file_caches);
        collect_auth(&loc.scope, auth_paths);
        let children = build_locations(
            srv,
            &loc.children,
            cache,
            auth_paths,
            file_caches,
        )?;
        out.push(Arc::new(LocationRt {
            conf: Arc::new(loc.clone()),
            access_log,
            children,
            file_cache,
        }));
    }
    let _ = srv;
    Ok(out)
}

/// Dispatch plugin directives for one server and set up ACME when requested.
fn build_acme(
    srv: &Arc<ServerConf>,
    plugins: &Arc<PluginRegistry>,
    error_log: &Arc<ErrorLog>,
    prefix: &Path,
    plain_http_on_80: bool,
) -> anyhow::Result<Option<Arc<AcmeRuntime>>> {
    let outcome = plugins.on_config(srv);
    if !outcome.errors.is_empty() {
        anyhow::bail!("{}", outcome.errors.join("; "));
    }
    let has_tls = srv.listens.iter().any(|l| l.ssl || l.quic);
    let Some(days) = outcome.acme_days else {
        if has_tls && srv.ssl.is_none() {
            anyhow::bail!(
                "server `{}`: ssl listener requires a certificate (no plugin supplied one)",
                srv.display_name
            );
        }
        return Ok(None);
    };
    if !has_tls {
        error_log.warn(&format!(
            "server `{}`: automatic certificate ignored: no ssl/quic listener",
            srv.display_name
        ));
        return Ok(None);
    }
    let domains: Vec<String> = srv
        .names
        .iter()
        .filter_map(|n| match n {
            ServerName::Exact(s) if !s.is_empty() => Some(s.clone()),
            _ => None,
        })
        .collect();
    if domains.is_empty() {
        anyhow::bail!(
            "server `{}`: automatic certificate requires an exact server_name",
            srv.display_name
        );
    }
    error_log.info(&format!(
        "server `{}`: automatic certificate enabled for `{}` (renew every {} day(s))",
        srv.display_name,
        domains.join(","),
        days
    ));
    if !plain_http_on_80 {
        error_log.warn(&format!(
            "server `{}`: no plain HTTP server listens on port 80; http-01 validation will fail \
             (add `listen 80`, or forward port 80 to a plain HTTP listener)",
            srv.display_name
        ));
    }
    Ok(Some(crate::acme::runtime_for(
        srv.id, domains, days, prefix, error_log,
    )))
}

fn collect_auth(scope: &rix_core::config::ScopeConf, out: &mut Vec<PathBuf>) {
    if let Some(auth) = &scope.auth_basic {
        if !auth.file.as_os_str().is_empty() {
            out.push(auth.file.clone());
        }
    }
}

/// Static validation performed by `rix -t`: certificates, keys and password files.
pub fn validate(http: &HttpConf) -> Vec<String> {
    let mut errors = Vec::new();
    for srv in &http.servers {
        if let Some(ssl) = &srv.ssl {
            if !Path::new(&ssl.cert).is_file() {
                errors.push(format!(
                    "server `{}`: certificate {} is not readable",
                    srv.display_name,
                    ssl.cert.display()
                ));
            }
            if !Path::new(&ssl.key).is_file() {
                errors.push(format!(
                    "server `{}`: private key {} is not readable",
                    srv.display_name,
                    ssl.key.display()
                ));
            }
        }
        validate_scope(&srv.scope, &mut errors);
        for l in &srv.locations {
            validate_location(l, &mut errors);
        }
    }
    errors
}

fn validate_location(loc: &LocationConf, errors: &mut Vec<String>) {
    validate_scope(&loc.scope, errors);
    for c in &loc.children {
        validate_location(c, errors);
    }
}

fn validate_scope(scope: &rix_core::config::ScopeConf, errors: &mut Vec<String>) {
    if let Some(auth) = &scope.auth_basic {
        if !auth.file.as_os_str().is_empty() && !auth.file.is_file() {
            errors.push(format!(
                "auth_basic_user_file {} is not readable",
                auth.file.display()
            ));
        }
    }
}
