//! Turn a directive tree into the typed configuration model.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use ipnet::IpNet;
use regex::Regex;

use super::model::*;
use super::parser::Directive;
use super::{Config, ConfigError, ConfigWarning};
use crate::logfmt::LogFormat;
use crate::units::{
    parse_bool, parse_duration, parse_rate, parse_size, parse_status, parse_u32, parse_u64,
    parse_usize,
};

/// Directives that are accepted for compatibility but have no effect in RIX.
const IGNORED: &[&str] = &[
    "sendfile",
    "tcp_nopush",
    "tcp_nodelay",
    "open_file_cache_min_uses",
    "open_file_cache_errors",
    "types_hash_max_size",
    "types_hash_bucket_size",
    "server_names_hash_bucket_size",
    "server_names_hash_max_size",
    "variables_hash_max_size",
    "variables_hash_bucket_size",
    "log_not_found",
    "log_subrequest",
    "recursive_error_pages",
    "underscores_in_headers",
    "ignore_invalid_headers",
    "merge_slashes",
    "charset",
    "source_charset",
    "msie_padding",
    "msie_refresh",
    "open_file_cache",
    "open_file_cache_valid",
    "open_file_cache_min_uses",
    "open_file_cache_errors",
    "client_body_timeout",
    "client_body_buffer_size",
    "client_header_buffer_size",
    "large_client_header_buffers",
    "reset_timedout_connection",
    "lingering_close",
    "lingering_time",
    "lingering_timeout",
    "proxy_buffers",
    "proxy_buffer_size",
    "proxy_busy_buffers_size",
    "proxy_temp_path",
    "proxy_max_temp_file_size",
    "proxy_headers_hash_max_size",
    "proxy_headers_hash_bucket_size",
    "proxy_request_buffering",
    "proxy_intercept_errors",
    "proxy_socket_keepalive",
    "proxy_ssl_session_reuse",
    "proxy_ssl_protocols",
    "proxy_ssl_ciphers",
    "proxy_ssl_verify_depth",
    "proxy_ssl_trusted_certificate",
    "proxy_ssl_crl",
    "ssl_session_cache",
    "ssl_session_timeout",
    "ssl_prefer_server_ciphers",
    "ssl_ciphers",
    "ssl_dhparam",
    "ssl_session_tickets",
    "ssl_stapling",
    "ssl_stapling_verify",
    "ssl_trusted_certificate",
    "resolver_timeout",
    "aio",
    "aio_threads",
    "directio",
    "output_buffers",
    "postpone_output",
    "read_ahead",
    "subrequest_output_buffer_size",
    "limit_rate",
    "limit_rate_after",
    "gzip_buffers",
    "gzip_disable",
    "gzip_http_version",
    "gzip_proxied",
    "gzip_static",
    "http2",
    "http2_body_preread_size",
    "http2_idle_timeout",
    "http2_recv_buffer_size",
    "http2_max_field_size",
    "http2_max_header_size",
    "http3",
    "http3_hq",
    "http3_max_concurrent_streams",
    "http3_stream_buffer_size",
    "quic_retry",
    "quic_gso",
    "quic_host_key",
    "ssl_early_data",
    "worker_aio_requests",
    "worker_cpu_affinity",
    "worker_priority",
    "worker_shutdown_timeout",
    "working_directory",
    "lock_file",
    "env",
    "timer_resolution",
    "pcre_jit",
    "thread_pool",
    "debug_points",
    "error_log",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ctx {
    Http,
    Server,
    Location,
}

pub fn build_config(
    directives: Vec<Directive>,
    prefix: &Path,
    source: &Path,
) -> Result<Config, ConfigError> {
    build_config_with_plugins(directives, prefix, source, &[])
}

/// Like [`build_config`], but directives listed in `plugin_directives` are
/// preserved on the server block instead of being reported as unknown.
pub fn build_config_with_plugins(
    directives: Vec<Directive>,
    prefix: &Path,
    source: &Path,
    plugin_directives: &[String],
) -> Result<Config, ConfigError> {
    let b = Builder {
        prefix,
        warnings: Vec::new(),
        upstreams: HashMap::new(),
        plugin_directives,
    };
    b.build(directives, source)
}

struct Builder<'a> {
    prefix: &'a Path,
    warnings: Vec<ConfigWarning>,
    upstreams: HashMap<String, Arc<UpstreamConf>>,
    plugin_directives: &'a [String],
}

impl<'a> Builder<'a> {
    fn warn(&mut self, d: &Directive, msg: impl Into<String>) {
        self.warnings.push(ConfigWarning {
            file: d.file.to_string(),
            line: d.line,
            message: msg.into(),
        });
    }

    fn resolve(&self, p: &str) -> PathBuf {
        let path = Path::new(p);
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.prefix.join(path)
        }
    }

    fn build(mut self, dirs: Vec<Directive>, source: &Path) -> Result<Config, ConfigError> {
        let mut main = MainConf {
            worker_processes: std::thread::available_parallelism()
                .map(|n| n.get())
                .unwrap_or(1),
            error_log: ErrorLogConf {
                path: self.prefix.join("logs/error.log"),
                level: LogLevel::Error,
            },
            pid: None,
            load_modules: Vec::new(),
            module_params: Vec::new(),
            worker_shutdown_timeout: Duration::from_secs(10),
            daemon: false,
            user: None,
            worker_connections: None,
        };
        let mut http_dirs: Option<Vec<Directive>> = None;
        let mut stream_dirs: Option<Vec<Directive>> = None;

        for d in &dirs {
            match d.name.as_str() {
                "worker_processes" => {
                    main.worker_processes = if d.arg(0) == Some("auto") {
                        std::thread::available_parallelism()
                            .map(|n| n.get())
                            .unwrap_or(1)
                    } else {
                        parse_usize(d.arg(0).unwrap_or("1")).map_err(|e| d.err(e))?
                    }
                    .max(1);
                }
                "error_log" => {
                    main.error_log = parse_error_log(d, self.prefix)?;
                }
                "pid" => {
                    main.pid = d.arg(0).map(|p| self.resolve(p));
                }
                "daemon" => {
                    main.daemon = parse_bool(d.arg(0).unwrap_or("off")).map_err(|e| d.err(e))?;
                }
                "user" => {
                    main.user = d.arg(0).map(str::to_string);
                }
                "worker_rlimit_nofile" => {}
                "events" => {
                    if let Some(block) = &d.block {
                        for e in block {
                            match e.name.as_str() {
                                "worker_connections" => {
                                    main.worker_connections = Some(
                                        parse_usize(e.arg(0).unwrap_or("512"))
                                            .map_err(|m| e.err(m))?,
                                    );
                                }
                                other => {
                                    if !IGNORED.contains(&other)
                                        && other != "use"
                                        && other != "multi_accept"
                                        && other != "accept_mutex"
                                    {
                                        self.warn(
                                            e,
                                            format!("unknown directive `{other}` in events block"),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                "load_module" => {
                    let Some(p) = d.arg(0) else {
                        return Err(d.err("load_module requires a path"));
                    };
                    main.load_modules.push(self.resolve(p));
                }
                "http" => {
                    if http_dirs.is_some() {
                        return Err(d.err("duplicate `http` block"));
                    }
                    http_dirs = Some(d.block.clone().unwrap_or_default());
                }
                "stream" => {
                    if stream_dirs.is_some() {
                        return Err(d.err("duplicate `stream` block"));
                    }
                    stream_dirs = Some(d.block.clone().unwrap_or_default());
                }
                other => {
                    if !IGNORED.contains(&other) {
                        self.warn(
                            d,
                            format!("unknown directive `{other}` in main context, ignored"),
                        );
                    }
                }
            }
        }

        let http = match http_dirs {
            Some(dirs) => Some(self.build_http(&dirs)?),
            None => None,
        };
        let stream = match stream_dirs {
            Some(dirs) => Some(self.build_stream(&dirs)?),
            None => None,
        };

        Ok(Config {
            main,
            http,
            stream,
            warnings: self.warnings,
            prefix: self.prefix.to_path_buf(),
            source: source.to_path_buf(),
        })
    }

    // ------------------------------------------------------------------ http

    fn build_http(&mut self, dirs: &[Directive]) -> Result<HttpConf, ConfigError> {
        let mut log_formats: HashMap<String, LogFormat> = HashMap::new();
        log_formats.insert("combined".to_string(), LogFormat::combined());
        let mut upstreams: HashMap<String, Arc<UpstreamConf>> = HashMap::new();
        let mut limit_req_zones: HashMap<String, Arc<LimitReqZone>> = HashMap::new();
        let mut limit_conn_zones: HashMap<String, Arc<LimitConnZone>> = HashMap::new();
        let mut maps: Vec<Arc<MapConf>> = Vec::new();
        let mut types: HashMap<String, String> = HashMap::new();
        let mut plugins: Vec<ModuleParams> = Vec::new();
        let mut http2_max_concurrent_streams: u32 = 128;
        let mut default_type = "text/plain".to_string();

        // Pass 1: declarations that other directives refer to.
        for d in dirs {
            match d.name.as_str() {
                "upstream" => {
                    let up = self.build_upstream(d)?;
                    if upstreams.insert(up.name.clone(), Arc::new(up)).is_some() {
                        return Err(d.err("duplicate upstream name"));
                    }
                }
                "log_format" => {
                    let f = parse_log_format(d)?;
                    log_formats.insert(f.name.clone(), f);
                }
                "map" => maps.push(Arc::new(parse_map(d)?)),
                "limit_req_zone" => {
                    let z = parse_limit_req_zone(d)?;
                    limit_req_zones.insert(z.name.clone(), Arc::new(z));
                }
                "limit_conn_zone" => {
                    let z = parse_limit_conn_zone(d)?;
                    limit_conn_zones.insert(z.name.clone(), Arc::new(z));
                }
                "types" => {
                    if let Some(block) = &d.block {
                        for t in block {
                            for ext in &t.args {
                                types.insert(ext.to_ascii_lowercase(), t.name.clone());
                            }
                        }
                    }
                }
                "rix_module" => {
                    let Some(name) = d.arg(0) else {
                        return Err(d.err("rix_module requires a module name"));
                    };
                    plugins.push(ModuleParams {
                        name: name.to_string(),
                        params: d.args[1..].to_vec(),
                    });
                }
                "http2_max_concurrent_streams" => {
                    http2_max_concurrent_streams =
                        parse_u32(d.arg(0).unwrap_or("128")).map_err(|e| d.err(e))?;
                }
                "default_type" => {
                    default_type = d.arg(0).unwrap_or("text/plain").to_string();
                }
                "http" | "stream" => {}
                _ => {}
            }
        }

        // Pass 2: http-level scope defaults.
        self.upstreams = upstreams.clone();
        let mut scope = ScopeConf::default();
        let mut http_ssl_protocols: Vec<String> = Vec::new();
        for d in dirs {
            if d.name == "ssl_protocols" {
                validate_ssl_protocols(d)?;
                http_ssl_protocols = d.args.clone();
                continue;
            }
            if matches!(
                d.name.as_str(),
                "upstream"
                    | "log_format"
                    | "map"
                    | "limit_req_zone"
                    | "limit_conn_zone"
                    | "types"
                    | "rix_module"
                    | "server"
                    | "http2_max_concurrent_streams"
            ) {
                continue;
            }
            let handled = self.parse_scope_directive(d, &mut scope, Ctx::Http)?;
            if !handled && !IGNORED.contains(&d.name.as_str()) {
                self.warn(
                    d,
                    format!("unknown directive `{}` in http context, ignored", d.name),
                );
            }
        }
        // nginx's default access log.
        if scope.access_log.is_none() {
            scope.access_log = Some(vec![AccessLogConf {
                path: self.prefix.join("logs/access.log"),
                format: "combined".into(),
                buffer: None,
                flush: None,
                rotate: None,
                rotate_keep: 7,
            }]);
        }
        scope
            .default_type
            .get_or_insert_with(|| default_type.clone());
        let gzip = scope.gzip.effective();

        let mut servers = Vec::new();
        for d in dirs {
            if d.name == "server" {
                if d.block.is_none() {
                    return Err(d.err("server requires a block"));
                }
                let srv = self.build_server(d, servers.len(), &scope, &http_ssl_protocols)?;
                servers.push(Arc::new(srv));
            }
        }
        if servers.is_empty() {
            self.warnings.push(ConfigWarning {
                file: dirs.first().map(|d| d.file.to_string()).unwrap_or_default(),
                line: 0,
                message: "http block contains no server".into(),
            });
        }

        // Validate zone references and auth files after inheritance.
        for srv in &servers {
            self.validate_scope(&srv.scope, &limit_req_zones, &limit_conn_zones);
            for loc in &srv.locations {
                self.validate_location(loc, &limit_req_zones, &limit_conn_zones);
            }
        }

        Ok(HttpConf {
            scope,
            servers,
            upstreams,
            log_formats,
            limit_req_zones,
            limit_conn_zones,
            maps,
            types,
            gzip,
            http2_max_concurrent_streams,
            default_type,
            plugins,
        })
    }

    fn validate_location(
        &mut self,
        loc: &LocationConf,
        req_zones: &HashMap<String, Arc<LimitReqZone>>,
        conn_zones: &HashMap<String, Arc<LimitConnZone>>,
    ) {
        self.validate_scope(&loc.scope, req_zones, conn_zones);
        for c in &loc.children {
            self.validate_location(c, req_zones, conn_zones);
        }
    }

    fn validate_scope(
        &mut self,
        scope: &ScopeConf,
        req_zones: &HashMap<String, Arc<LimitReqZone>>,
        conn_zones: &HashMap<String, Arc<LimitConnZone>>,
    ) {
        for r in &scope.limit_reqs {
            if !req_zones.contains_key(&r.zone) {
                self.warnings.push(ConfigWarning {
                    file: String::new(),
                    line: 0,
                    message: format!("limit_req references unknown zone `{}`", r.zone),
                });
            }
        }
        for c in &scope.limit_conns {
            if !conn_zones.contains_key(&c.zone) {
                self.warnings.push(ConfigWarning {
                    file: String::new(),
                    line: 0,
                    message: format!("limit_conn references unknown zone `{}`", c.zone),
                });
            }
        }
        if let Some(auth) = &scope.auth_basic {
            if auth.file.as_os_str().is_empty() {
                self.warnings.push(ConfigWarning {
                    file: String::new(),
                    line: 0,
                    message: "auth_basic is set without auth_basic_user_file, disabled".into(),
                });
            }
        }
    }

    fn build_server(
        &mut self,
        d: &Directive,
        id: usize,
        http_scope: &ScopeConf,
        http_protocols: &[String],
    ) -> Result<ServerConf, ConfigError> {
        let block = d.block.as_ref().unwrap();
        let mut listens = Vec::new();
        let mut names = Vec::new();
        let mut ssl: Option<SslConf> = None;
        let mut protocols: Vec<String> = Vec::new();
        let mut raw = ScopeConf::default();
        let mut raw_locations: Vec<&Directive> = Vec::new();
        let known: Vec<String> = self.plugin_directives.to_vec();
        let mut plugin_directives: Vec<PluginDirective> = Vec::new();
        let mut saw_unknown = false;

        for item in block {
            match item.name.as_str() {
                "listen" => listens.push(parse_listen(item)?),
                "server_name" => {
                    for n in &item.args {
                        names.push(parse_server_name(n).map_err(|e| item.err(e))?);
                    }
                }
                "location" => raw_locations.push(item),
                "ssl_certificate" => {
                    let conf = ssl.get_or_insert_with(SslConf::default);
                    conf.cert = self.resolve(item.arg(0).unwrap_or(""));
                }
                "ssl_certificate_key" => {
                    let conf = ssl.get_or_insert_with(SslConf::default);
                    conf.key = self.resolve(item.arg(0).unwrap_or(""));
                }
                "ssl_protocols" => {
                    validate_ssl_protocols(item)?;
                    protocols = item.args.clone();
                }
                _ => {
                    let handled = self.parse_scope_directive(item, &mut raw, Ctx::Server)?;
                    if !handled {
                        if known.iter().any(|n| n == &item.name) {
                            plugin_directives.push(PluginDirective {
                                name: item.name.clone(),
                                args: item.args.clone(),
                                file: item.file.to_string(),
                                line: item.line,
                            });
                        } else if !IGNORED.contains(&item.name.as_str()) {
                            saw_unknown = true;
                            self.warn(
                                item,
                                format!(
                                    "unknown directive `{}` in server context, ignored",
                                    item.name
                                ),
                            );
                        }
                    }
                }
            }
        }
        if listens.is_empty() {
            self.warn(d, "server has no `listen`, defaulting to *:80");
            listens.push(ListenConf {
                addr: IpAddr::from([0, 0, 0, 0]),
                port: 80,
                ssl: false,
                http2: false,
                quic: false,
                default_server: false,
                reuseport: false,
                udp: false,
                proxy_protocol: false,
            });
        }
        if names.is_empty() {
            names.push(ServerName::Exact(String::new()));
        }
        if ssl.is_some() && !listens.iter().any(|l| l.ssl || l.quic) {
            for l in listens.iter_mut() {
                l.ssl = true;
            }
        }
        if listens.iter().any(|l| l.ssl || l.quic) && ssl.is_none() {
            if plugin_directives.is_empty() && !saw_unknown {
                return Err(d.err("ssl listener requires ssl_certificate and ssl_certificate_key"));
            }
            // A plugin directive (e.g. `autossl`) may supply the certificate
            // at runtime; the host turns this into a hard error if it does not.
            self.warn(
                d,
                "ssl listener has no certificate; expecting a plugin to provide one",
            );
        }

        let effective = ScopeConf::merged(http_scope, &raw);
        let mut locations = Vec::new();
        for l in &raw_locations {
            locations.push(self.build_location(l, &effective)?);
        }

        let display_name = names
            .iter()
            .find_map(|n| match n {
                ServerName::Exact(s) if !s.is_empty() => Some(s.clone()),
                _ => None,
            })
            .unwrap_or_else(|| format!("server#{id}"));

        if protocols.is_empty() {
            protocols = if http_protocols.is_empty() {
                vec!["TLSv1.2".to_string(), "TLSv1.3".to_string()]
            } else {
                http_protocols.to_vec()
            };
        }

        Ok(ServerConf {
            id,
            listens,
            names,
            ssl,
            ssl_protocols: protocols,
            scope: effective,
            locations,
            plugin_directives,
            display_name,
        })
    }

    fn build_location(
        &mut self,
        d: &Directive,
        parent: &ScopeConf,
    ) -> Result<LocationConf, ConfigError> {
        let Some(block) = &d.block else {
            return Err(d.err("location requires a block"));
        };
        let (matcher, pattern, regex) = parse_location_args(d)?;
        let mut raw = ScopeConf::default();
        let mut child_dirs: Vec<&Directive> = Vec::new();
        for item in block {
            if item.name == "location" {
                child_dirs.push(item);
                continue;
            }
            let handled = self.parse_scope_directive(item, &mut raw, Ctx::Location)?;
            if !handled && !IGNORED.contains(&item.name.as_str()) {
                self.warn(
                    item,
                    format!(
                        "unknown directive `{}` in location context, ignored",
                        item.name
                    ),
                );
            }
        }
        let effective = ScopeConf::merged(parent, &raw);
        if effective.alias.is_some() && matcher == LocationMatcher::Regex {
            self.warn(
                d,
                "`alias` with a regex location is not supported; use root or rewrite",
            );
        }
        let mut children = Vec::new();
        for c in child_dirs {
            children.push(self.build_location(c, &effective)?);
        }
        Ok(LocationConf {
            matcher,
            pattern,
            regex,
            children,
            scope: effective,
        })
    }

    #[allow(clippy::too_many_lines)]
    fn parse_scope_directive(
        &mut self,
        d: &Directive,
        scope: &mut ScopeConf,
        ctx: Ctx,
    ) -> Result<bool, ConfigError> {
        let need = |idx: usize, what: &str| -> Result<&str, ConfigError> {
            d.arg(idx)
                .ok_or_else(|| d.err(format!("`{}` requires {what}", d.name)))
        };
        match d.name.as_str() {
            "root" => scope.root = Some(self.resolve(need(0, "a path")?)),
            "alias" => {
                if ctx != Ctx::Location {
                    return Err(d.err("`alias` is only allowed in location"));
                }
                scope.alias = Some(self.resolve(need(0, "a path")?));
            }
            "index" => scope.index = Some(d.args.clone()),
            "autoindex" => {
                scope.autoindex = Some(parse_bool(need(0, "on/off")?).map_err(|e| d.err(e))?)
            }
            "access_log" => {
                if d.arg(0) == Some("off") {
                    scope.access_log = Some(Vec::new());
                } else {
                    let conf = parse_access_log(d, self.prefix)?;
                    scope.access_log.get_or_insert_with(Vec::new).push(conf);
                }
            }
            "error_page" => scope.error_pages.push(parse_error_page(d)?),
            "client_max_body_size" => {
                scope.client_max_body_size =
                    Some(parse_size(need(0, "a size")?).map_err(|e| d.err(e))?);
            }
            "open_file_cache" => {
                if d.arg(0) == Some("off") {
                    scope.open_file_cache.max = Some(0);
                } else {
                    if d.args.is_empty() {
                        return Err(d.err("`open_file_cache` requires `max=` or `off`"));
                    }
                    for a in &d.args {
                        if let Some(v) = a.strip_prefix("max=") {
                            scope.open_file_cache.max =
                                Some(parse_usize(v).map_err(|e| d.err(e))?);
                        } else if let Some(v) = a.strip_prefix("inactive=") {
                            scope.open_file_cache.inactive =
                                Some(parse_duration(v).map_err(|e| d.err(e))?);
                        } else {
                            return Err(d.err(format!(
                                "unknown `open_file_cache` parameter `{a}`"
                            )));
                        }
                    }
                    if scope.open_file_cache.max.is_none() {
                        return Err(d.err("`open_file_cache` requires `max=`"));
                    }
                }
            }
            "open_file_cache_valid" => {
                scope.open_file_cache.valid =
                    Some(parse_duration(need(0, "a duration")?).map_err(|e| d.err(e))?);
            }
            "gzip" => scope.gzip.on = Some(parse_bool(need(0, "on/off")?).map_err(|e| d.err(e))?),
            "gzip_types" => {
                let mut types: Vec<String> = vec!["text/html".into()];
                for t in &d.args {
                    if t != "text/html" {
                        types.push(t.clone());
                    }
                }
                scope.gzip.types = Some(types);
            }
            "gzip_min_length" => {
                scope.gzip.min_length =
                    Some(parse_size(need(0, "a size")?).map_err(|e| d.err(e))? as usize);
            }
            "gzip_comp_level" => {
                scope.gzip.comp_level = Some(
                    parse_u32(need(0, "a level")?)
                        .map_err(|e| d.err(e))?
                        .clamp(1, 9),
                );
            }
            "gzip_vary" => {
                scope.gzip.vary = Some(parse_bool(need(0, "on/off")?).map_err(|e| d.err(e))?)
            }
            "add_header" => {
                let name = need(0, "a header name")?.to_string();
                let value = d.arg(1).unwrap_or("").to_string();
                let always = d.args.iter().any(|a| a == "always");
                scope.add_headers.push(HeaderOp {
                    name,
                    value,
                    always,
                });
            }
            "expires" => {
                scope.expires = Some(parse_expires(need(0, "a value")?).map_err(|e| d.err(e))?)
            }
            "return" => scope.returns = Some(parse_return(d)?),
            "rewrite" => scope.rewrites.push(parse_rewrite(d)?),
            "try_files" => {
                if d.args.is_empty() {
                    return Err(d.err("try_files requires at least one value"));
                }
                scope.try_files = Some(TryFilesConf {
                    items: d.args.clone(),
                });
            }
            "allow" | "deny" => {
                let allow = d.name == "allow";
                for a in &d.args {
                    for net in parse_access_net(a).map_err(|e| d.err(e))? {
                        scope.access.push(if allow {
                            AccessRule::Allow(net)
                        } else {
                            AccessRule::Deny(net)
                        });
                    }
                }
            }
            "auth_basic" => {
                if d.arg(0) == Some("off") {
                    scope.auth_basic = None;
                } else {
                    let realm = d.args.join(" ");
                    let file = scope
                        .auth_basic
                        .as_ref()
                        .map(|a| a.file.clone())
                        .unwrap_or_default();
                    scope.auth_basic = Some(AuthBasicConf { realm, file });
                }
            }
            "auth_basic_user_file" => {
                let file = self.resolve(need(0, "a path")?);
                let realm = scope
                    .auth_basic
                    .as_ref()
                    .map(|a| a.realm.clone())
                    .unwrap_or_default();
                scope.auth_basic = Some(AuthBasicConf { realm, file });
            }
            "valid_referers" => {
                scope.valid_referers = Some(parse_referers(d)?);
            }
            "limit_req" => scope.limit_reqs.push(parse_limit_req(d)?),
            "limit_conn" => scope.limit_conns.push(parse_limit_conn(d)?),
            "proxy_pass" => {
                let pass = self.parse_proxy_pass(d, true)?;
                scope.proxy.pass = Some(Arc::new(pass));
            }
            "proxy_set_header" => {
                scope.proxy.set_headers.push((
                    need(0, "a header name")?.to_string(),
                    d.arg(1).unwrap_or("").to_string(),
                ));
            }
            "proxy_hide_header" => scope
                .proxy
                .hide_headers
                .push(need(0, "a header name")?.to_string()),
            "proxy_pass_request_headers" => {
                scope.proxy.pass_request_headers =
                    Some(parse_bool(need(0, "on/off")?).map_err(|e| d.err(e))?)
            }
            "proxy_http_version" => {
                scope.proxy.http_version = Some(need(0, "a version")?.to_string())
            }
            "proxy_connect_timeout" => {
                scope.proxy.connect_timeout =
                    Some(parse_duration(need(0, "a duration")?).map_err(|e| d.err(e))?)
            }
            "proxy_read_timeout" => {
                scope.proxy.read_timeout =
                    Some(parse_duration(need(0, "a duration")?).map_err(|e| d.err(e))?)
            }
            "proxy_send_timeout" => {
                scope.proxy.send_timeout =
                    Some(parse_duration(need(0, "a duration")?).map_err(|e| d.err(e))?)
            }
            "proxy_next_upstream" => {
                scope.proxy.next_upstream = Some(parse_next_upstream(d)?);
            }
            "proxy_next_upstream_tries" => {
                scope.proxy.next_upstream_tries =
                    Some(parse_u32(need(0, "a number")?).map_err(|e| d.err(e))?)
            }
            "proxy_cookie_domain" => {
                scope.proxy.cookie_domain.push((
                    need(0, "a domain")?.to_string(),
                    d.arg(1).unwrap_or("").to_string(),
                ));
            }
            "proxy_cookie_path" => {
                scope.proxy.cookie_path.push((
                    need(0, "a path")?.to_string(),
                    d.arg(1).unwrap_or("").to_string(),
                ));
            }
            "proxy_cookie_flags" => {
                let name = d.arg(0).unwrap_or("off");
                if name != "off" {
                    scope
                        .proxy
                        .cookie_flags
                        .push((Some(name.to_string()), d.args[1..].to_vec()));
                }
            }
            "proxy_ssl_verify" => {
                scope.proxy.ssl_verify = Some(parse_bool(need(0, "on/off")?).map_err(|e| d.err(e))?)
            }
            "proxy_ssl_server_name" => {
                scope.proxy.ssl_server_name =
                    Some(parse_bool(need(0, "on/off")?).map_err(|e| d.err(e))?)
            }
            "proxy_buffering" => {
                scope.proxy.buffering = Some(parse_bool(need(0, "on/off")?).map_err(|e| d.err(e))?)
            }
            "default_type" => scope.default_type = Some(need(0, "a mime type")?.to_string()),
            "send_timeout" => {
                scope.send_timeout =
                    Some(parse_duration(need(0, "a duration")?).map_err(|e| d.err(e))?)
            }
            "keepalive_timeout" => {
                scope.keepalive_timeout =
                    Some(parse_duration(need(0, "a duration")?).map_err(|e| d.err(e))?)
            }
            "keepalive_requests" => {
                scope.keepalive_requests =
                    Some(parse_u64(need(0, "a number")?).map_err(|e| d.err(e))?)
            }
            "client_header_timeout" => {
                scope.client_header_timeout =
                    Some(parse_duration(need(0, "a duration")?).map_err(|e| d.err(e))?)
            }
            "server_tokens" => {
                scope.server_tokens = Some(parse_bool(need(0, "on/off")?).map_err(|e| d.err(e))?)
            }
            "internal" => {
                if ctx != Ctx::Location {
                    return Err(d.err("`internal` is only allowed in location"));
                }
                scope.internal = true;
            }
            "set" => {
                if ctx == Ctx::Http {
                    return Err(d.err("`set` is only allowed in server/location/if"));
                }
                // A scope-level `set` becomes an always-true entry in the same
                // list as `if`, so assignments and conditionals keep their
                // declaration order (set a default, override it inside `if`).
                scope.ifs.push(IfConf {
                    cond: IfCond {
                        left: "1".to_string(),
                        op: IfOp::Truthy,
                        right: None,
                    },
                    actions: vec![parse_set_action(d)?],
                });
            }
            "if" => {
                if ctx == Ctx::Http {
                    return Err(d.err("`if` is only allowed in server/location"));
                }
                scope.ifs.push(parse_if(self, d, ctx == Ctx::Location)?);
            }
            other => {
                if IGNORED.contains(&other) {
                    return Ok(true);
                }
                if matches!(
                    other,
                    "location" | "server" | "upstream" | "stream" | "map" | "log_format"
                ) {
                    return Ok(false);
                }
                return Ok(false);
            }
        }
        Ok(true)
    }

    // -------------------------------------------------------------- upstream

    /// Parse and resolve a `proxy_pass` target, linking upstream groups by name.
    /// Values containing variables are kept as a template and expanded per
    /// request; stream proxying has no request variables, so it rejects them.
    fn parse_proxy_pass(&self, d: &Directive, allow_variables: bool) -> Result<ProxyPass, ConfigError> {
        let raw = d.arg(0).ok_or_else(|| d.err("proxy_pass requires a URL"))?;
        if raw.starts_with("unix:") {
            return Err(d.err("unix domain upstreams are not supported"));
        }
        if raw.contains('$') {
            if !allow_variables {
                return Err(d.err("variables in proxy_pass are not supported here"));
            }
            // Only the URI part is detected statically (needed for the
            // if-in-location check); everything else is resolved at runtime.
            let rest = raw.split_once("://").map(|(_, r)| r).unwrap_or(raw);
            let uri = rest.find('/').map(|i| rest[i..].to_string());
            return Ok(ProxyPass {
                scheme: String::new(),
                host: String::new(),
                port: 0,
                uri,
                upstream: None,
                addrs: Vec::new(),
                dynamic: Some(raw.to_string()),
            });
        }
        let has_scheme = raw.contains("://");
        let (scheme, rest) = if has_scheme {
            raw.split_once("://").unwrap()
        } else {
            ("http", raw)
        };
        if scheme != "http" && scheme != "https" {
            return Err(d.err(format!("unsupported proxy_pass scheme `{scheme}`")));
        }
        let (authority, uri) = match rest.find('/') {
            Some(idx) => (&rest[..idx], Some(rest[idx..].to_string())),
            None => (rest, None),
        };
        let default_port = if scheme == "https" { 443 } else { 80 };
        let (host, port) = split_host_port(authority, default_port)
            .ok_or_else(|| d.err(format!("invalid proxy_pass authority `{authority}`")))?;
        let mut pass = ProxyPass {
            scheme: scheme.to_string(),
            host: host.clone(),
            port,
            uri,
            upstream: None,
            addrs: Vec::new(),
            dynamic: None,
        };
        if let Some(up) = self.upstreams.get(&host) {
            pass.upstream = Some(host);
            pass.addrs = up.nodes.iter().map(|n| n.addr).collect();
        } else {
            pass.addrs = resolve_addr(&host, port);
        }
        Ok(pass)
    }

    fn build_upstream(&mut self, d: &Directive) -> Result<UpstreamConf, ConfigError> {
        let name = d
            .arg(0)
            .ok_or_else(|| d.err("upstream requires a name"))?
            .to_string();
        let block = d
            .block
            .as_ref()
            .ok_or_else(|| d.err("upstream requires a block"))?;
        let mut nodes = Vec::new();
        let mut policy = LbPolicy::RoundRobin;
        let mut consistent = false;
        let mut keepalive = None;
        let mut sticky = None;
        let mut policy_seen = false;

        for item in block {
            match item.name.as_str() {
                "server" => nodes.push(self.parse_upstream_node(item)?),
                "least_conn" => {
                    policy = LbPolicy::LeastConn;
                    policy_seen = true;
                }
                "ip_hash" => {
                    policy = LbPolicy::IpHash;
                    policy_seen = true;
                }
                "hash" => {
                    policy = LbPolicy::Hash(item.arg(0).unwrap_or("$request_uri").to_string());
                    consistent = item.args.iter().any(|a| a == "consistent");
                    policy_seen = true;
                }
                "random" => {
                    policy = LbPolicy::Random;
                    policy_seen = true;
                }
                "keepalive" => {
                    keepalive =
                        Some(parse_usize(item.arg(0).unwrap_or("16")).map_err(|e| item.err(e))?);
                }
                "sticky" => sticky = Some(parse_sticky(item)?),
                "zone" | "resolver" => {}
                other => {
                    if !IGNORED.contains(&other) {
                        self.warn(
                            item,
                            format!("unknown directive `{other}` in upstream, ignored"),
                        );
                    }
                }
            }
        }
        if policy_seen {
            let count = block
                .iter()
                .filter(|b| {
                    matches!(
                        b.name.as_str(),
                        "least_conn" | "ip_hash" | "hash" | "random"
                    )
                })
                .count();
            if count > 1 {
                self.warn(
                    d,
                    "multiple load-balancing directives in upstream; last one wins",
                );
            }
        }
        if nodes.is_empty() {
            return Err(d.err("upstream has no servers"));
        }
        Ok(UpstreamConf {
            name,
            nodes,
            policy,
            consistent,
            keepalive,
            sticky,
        })
    }

    fn parse_upstream_node(&mut self, d: &Directive) -> Result<UpstreamNodeConf, ConfigError> {
        let target = d
            .arg(0)
            .ok_or_else(|| d.err("upstream server requires an address"))?;
        if target.starts_with("unix:") {
            return Err(d.err("unix domain upstreams are not supported"));
        }
        let (host, port) = split_host_port(target, 80)
            .ok_or_else(|| d.err(format!("invalid upstream address `{target}`")))?;
        let addrs = resolve_addr(&host, port);
        if addrs.is_empty() {
            self.warn(
                d,
                format!("upstream host `{host}` could not be resolved at startup"),
            );
        }
        let mut weight = 1u32;
        let mut max_fails = 1u32;
        let mut fail_timeout = Duration::from_secs(10);
        let mut backup = false;
        let mut down = false;
        let ssl = false;
        for p in &d.args[1..] {
            if p == "backup" {
                backup = true;
            } else if p == "down" {
                down = true;
            } else if let Some(v) = p.strip_prefix("weight=") {
                weight = parse_u32(v).map_err(|e| d.err(e))?;
            } else if let Some(v) = p.strip_prefix("max_fails=") {
                max_fails = parse_u32(v).map_err(|e| d.err(e))?;
            } else if let Some(v) = p.strip_prefix("fail_timeout=") {
                fail_timeout = parse_duration(v).map_err(|e| d.err(e))?;
            } else if p.starts_with("max_conns=") || p.starts_with("slow_start=") {
                // accepted, not enforced
            } else {
                self.warn(
                    d,
                    format!("unknown upstream server parameter `{p}`, ignored"),
                );
            }
        }
        let addr = addrs
            .first()
            .copied()
            .unwrap_or_else(|| SocketAddr::new(IpAddr::from([127, 0, 0, 1]), port));
        Ok(UpstreamNodeConf {
            addr,
            host,
            weight: weight.max(1),
            max_fails,
            fail_timeout,
            backup,
            down,
            ssl,
        })
    }

    // ---------------------------------------------------------------- stream

    fn build_stream(&mut self, dirs: &[Directive]) -> Result<StreamConf, ConfigError> {
        let mut upstreams: HashMap<String, Arc<UpstreamConf>> = HashMap::new();
        let mut log_formats = HashMap::new();
        log_formats.insert("combined".to_string(), LogFormat::combined());
        for d in dirs {
            match d.name.as_str() {
                "upstream" => {
                    let up = self.build_upstream(d)?;
                    upstreams.insert(up.name.clone(), Arc::new(up));
                }
                "log_format" => {
                    let f = parse_log_format(d)?;
                    log_formats.insert(f.name.clone(), f);
                }
                _ => {}
            }
        }
        let mut servers = Vec::new();
        let mut access_log = Vec::new();
        let mut proxy_timeout = Duration::from_secs(600);
        self.upstreams = upstreams.clone();
        for d in dirs {
            match d.name.as_str() {
                "server" => {
                    let block = d
                        .block
                        .as_ref()
                        .ok_or_else(|| d.err("stream server requires a block"))?;
                    let mut listen = None;
                    let mut proxy_pass = None;
                    let mut timeout = proxy_timeout;
                    let mut connect_timeout = Duration::from_secs(60);
                    for item in block {
                        match item.name.as_str() {
                            "listen" => listen = Some(parse_listen(item)?),
                            "proxy_pass" => proxy_pass = Some(self.parse_proxy_pass(item, false)?),
                            "proxy_timeout" => {
                                timeout = parse_duration(item.arg(0).unwrap_or("10m"))
                                    .map_err(|e| item.err(e))?
                            }
                            "proxy_connect_timeout" => {
                                connect_timeout = parse_duration(item.arg(0).unwrap_or("60s"))
                                    .map_err(|e| item.err(e))?
                            }
                            other => {
                                if !IGNORED.contains(&other) {
                                    self.warn(
                                        item,
                                        format!(
                                            "unknown directive `{other}` in stream server, ignored"
                                        ),
                                    );
                                }
                            }
                        }
                    }
                    let listen = listen.ok_or_else(|| d.err("stream server requires `listen`"))?;
                    let proxy_pass =
                        proxy_pass.ok_or_else(|| d.err("stream server requires `proxy_pass`"))?;
                    servers.push(StreamServerConf {
                        listen,
                        proxy_pass,
                        proxy_timeout: timeout,
                        connect_timeout,
                    });
                }
                "access_log" => {
                    if d.arg(0) != Some("off") {
                        access_log.push(parse_access_log(d, self.prefix)?);
                    }
                }
                "proxy_timeout" => {
                    proxy_timeout =
                        parse_duration(d.arg(0).unwrap_or("10m")).map_err(|e| d.err(e))?;
                }
                "upstream" | "log_format" => {}
                other => {
                    if !IGNORED.contains(&other) {
                        self.warn(
                            d,
                            format!("unknown directive `{other}` in stream context, ignored"),
                        );
                    }
                }
            }
        }
        Ok(StreamConf {
            servers,
            upstreams,
            log_formats,
            access_log,
            proxy_timeout,
        })
    }
}

// -------------------------------------------------------------------- helpers

fn parse_error_log(d: &Directive, prefix: &Path) -> Result<ErrorLogConf, ConfigError> {
    let path = d.arg(0).unwrap_or("logs/error.log");
    let path = if path == "stderr" || path == "-" {
        PathBuf::from("stderr")
    } else if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        prefix.join(path)
    };
    let level = match d.arg(1) {
        Some(l) => LogLevel::parse(l).ok_or_else(|| d.err(format!("invalid log level `{l}`")))?,
        None => LogLevel::Error,
    };
    Ok(ErrorLogConf { path, level })
}

fn parse_access_log(d: &Directive, prefix: &Path) -> Result<AccessLogConf, ConfigError> {
    let path = d.arg(0).unwrap_or("logs/access.log");
    let path = if Path::new(path).is_absolute() {
        PathBuf::from(path)
    } else {
        prefix.join(path)
    };
    let mut format = "combined".to_string();
    let mut buffer = None;
    let mut flush = None;
    let mut rotate = None;
    let mut rotate_keep = 7usize;
    if let Some(f) = d.arg(1) {
        if !f.contains('=') {
            format = f.to_string();
        }
    }
    for a in &d.args {
        if let Some(v) = a.strip_prefix("buffer=") {
            buffer = Some(parse_size(v).map_err(|e| d.err(e))? as usize);
        } else if let Some(v) = a.strip_prefix("flush=") {
            flush = Some(parse_duration(v).map_err(|e| d.err(e))?);
        } else if let Some(v) = a.strip_prefix("rotate=") {
            rotate = Some(parse_size(v).map_err(|e| d.err(e))?);
        } else if let Some(v) = a.strip_prefix("rotate_keep=") {
            rotate_keep = parse_usize(v).map_err(|e| d.err(e))?;
        }
    }
    Ok(AccessLogConf {
        path,
        format,
        buffer,
        flush,
        rotate,
        rotate_keep,
    })
}

fn parse_log_format(d: &Directive) -> Result<LogFormat, ConfigError> {
    let name = d
        .arg(0)
        .ok_or_else(|| d.err("log_format requires a name"))?;
    let mut json = false;
    let mut fmt = "";
    for a in &d.args[1..] {
        if a.starts_with("escape=") {
            json = a.trim_start_matches("escape=") == "json";
        } else if fmt.is_empty() {
            fmt = a;
        }
    }
    if fmt.is_empty() {
        return Err(d.err("log_format requires a format string"));
    }
    Ok(LogFormat::compile(name, fmt, json))
}

fn parse_listen(d: &Directive) -> Result<ListenConf, ConfigError> {
    let first = d
        .arg(0)
        .ok_or_else(|| d.err("listen requires an address"))?;
    let (host, port) = if first.contains(':') && !first.starts_with('[') {
        split_host_port(first, 80)
            .ok_or_else(|| d.err(format!("invalid listen address `{first}`")))?
    } else if first.starts_with('[') {
        split_host_port(first, 80)
            .ok_or_else(|| d.err(format!("invalid listen address `{first}`")))?
    } else if first.chars().all(|c| c.is_ascii_digit()) {
        (
            "0.0.0.0".to_string(),
            first.parse::<u16>().map_err(|_| d.err("invalid port"))?,
        )
    } else {
        (first.to_string(), 80)
    };
    let addr: IpAddr = if host == "*" {
        IpAddr::from([0, 0, 0, 0])
    } else if let Ok(ip) = host.parse() {
        ip
    } else {
        // hostname: resolve synchronously
        let addrs = resolve_addr(&host, port);
        addrs
            .first()
            .map(|a| a.ip())
            .ok_or_else(|| d.err(format!("cannot resolve listen address `{host}`")))?
    };
    let mut conf = ListenConf {
        addr,
        port,
        ssl: false,
        http2: false,
        quic: false,
        default_server: false,
        reuseport: false,
        udp: false,
        proxy_protocol: false,
    };
    for p in &d.args[1..] {
        match p.as_str() {
            "ssl" => conf.ssl = true,
            "http2" => conf.http2 = true,
            "quic" => {
                conf.quic = true;
                conf.ssl = true;
            }
            "default_server" | "default" => conf.default_server = true,
            "reuseport" => conf.reuseport = true,
            "udp" => conf.udp = true,
            "proxy_protocol" => conf.proxy_protocol = true,
            "spdy" => conf.http2 = true,
            other => {
                if !(other.starts_with("backlog=")
                    || other.starts_with("so_keepalive=")
                    || other.starts_with("ipv6only=")
                    || other.starts_with("fastopen=")
                    || other.starts_with("rcvbuf=")
                    || other.starts_with("sndbuf=")
                    || other.starts_with("accept_filter=")
                    || other.starts_with("deferred"))
                {
                    return Err(d.err(format!("unknown listen parameter `{other}`")));
                }
            }
        }
    }
    Ok(conf)
}

fn parse_server_name(n: &str) -> Result<ServerName, String> {
    if let Some(re) = n.strip_prefix('~') {
        let re = Regex::new(re).map_err(|e| format!("invalid server_name regex `{n}`: {e}"))?;
        return Ok(ServerName::Regex(re));
    }
    if let Some(rest) = n.strip_prefix("*.") {
        return Ok(ServerName::LeadingWildcard(
            format!(".{rest}").to_ascii_lowercase(),
        ));
    }
    if let Some(rest) = n.strip_suffix(".*") {
        return Ok(ServerName::TrailingWildcard(
            format!("{rest}.").to_ascii_lowercase(),
        ));
    }
    if n.contains('*') {
        return Err(format!("invalid wildcard in server_name `{n}`"));
    }
    Ok(ServerName::Exact(n.to_ascii_lowercase()))
}

fn parse_location_args(
    d: &Directive,
) -> Result<(LocationMatcher, String, Option<Regex>), ConfigError> {
    let mut args = d.args.clone();
    if args.is_empty() {
        return Err(d.err("location requires a pattern"));
    }
    let modifier = args[0].as_str();
    let (matcher, start) = match modifier {
        "=" => (LocationMatcher::Exact, 1),
        "^~" => (LocationMatcher::PrefixNoRegex, 1),
        "~" => (LocationMatcher::Regex, 1),
        "~*" => (LocationMatcher::RegexCi, 1),
        _ => (LocationMatcher::Prefix, 0),
    };
    let pattern = args.drain(start..).collect::<Vec<_>>().join(" ");
    if pattern.is_empty() {
        return Err(d.err("location requires a pattern"));
    }
    let regex = match matcher {
        LocationMatcher::Regex => {
            Some(Regex::new(&pattern).map_err(|e| d.err(format!("invalid location regex: {e}")))?)
        }
        LocationMatcher::RegexCi => Some(
            Regex::new(&format!("(?i){pattern}"))
                .map_err(|e| d.err(format!("invalid location regex: {e}")))?,
        ),
        _ => None,
    };
    Ok((matcher, pattern, regex))
}

fn parse_error_page(d: &Directive) -> Result<ErrorPageConf, ConfigError> {
    let mut codes = Vec::new();
    let mut i = 0;
    while i < d.args.len() {
        if let Ok(c) = parse_status(&d.args[i]) {
            codes.push(c);
            i += 1;
        } else {
            break;
        }
    }
    if codes.is_empty() {
        return Err(d.err("error_page requires at least one status code"));
    }
    if i >= d.args.len() {
        return Err(d.err("error_page requires a target"));
    }
    let mut override_status = None;
    if d.args[i] == "=" {
        i += 1;
    } else if let Some(v) = d.args[i].strip_prefix('=') {
        override_status = Some(parse_status(v).map_err(|e| d.err(e))?);
        i += 1;
    }
    let target = d.args[i..].join(" ");
    if target.is_empty() {
        return Err(d.err("error_page requires a target"));
    }
    Ok(ErrorPageConf {
        codes,
        target,
        override_status,
    })
}

fn parse_return(d: &Directive) -> Result<ReturnConf, ConfigError> {
    let status = parse_status(d.arg(0).unwrap_or("")).map_err(|e| d.err(e))?;
    let body = if d.args.len() > 1 {
        Some(d.args[1..].join(" "))
    } else {
        None
    };
    if (300..400).contains(&status) && body.is_none() {
        return Err(d.err("redirect status requires a target"));
    }
    Ok(ReturnConf { status, body })
}

fn parse_rewrite(d: &Directive) -> Result<RewriteConf, ConfigError> {
    let pattern = d.arg(0).ok_or_else(|| d.err("rewrite requires a regex"))?;
    let replacement = d
        .arg(1)
        .ok_or_else(|| d.err("rewrite requires a replacement"))?;
    let regex = Regex::new(pattern)
        .map_err(|e| d.err(format!("invalid rewrite regex `{pattern}`: {e}")))?;
    let flag = match d.arg(2) {
        None => RewriteFlag::None,
        Some("last") => RewriteFlag::Last,
        Some("break") => RewriteFlag::Break,
        Some("redirect") => RewriteFlag::Redirect,
        Some("permanent") => RewriteFlag::Permanent,
        Some(other) => return Err(d.err(format!("invalid rewrite flag `{other}`"))),
    };
    Ok(RewriteConf {
        pattern: pattern.to_string(),
        regex,
        replacement: replacement.to_string(),
        flag,
    })
}

fn parse_expires(s: &str) -> Result<ExpiresConf, String> {
    match s {
        "off" => Ok(ExpiresConf::Off),
        "max" => Ok(ExpiresConf::Max),
        "epoch" => Ok(ExpiresConf::Epoch),
        _ => {
            if s.starts_with('@') {
                return Err("`@` time-of-day expiry is not supported".into());
            }
            let (neg, rest) = match s.strip_prefix('-') {
                Some(r) => (true, r),
                None => (false, s),
            };
            let d: Duration = parse_duration(rest)?;
            let secs = d.as_secs() as i64;
            Ok(ExpiresConf::Duration(if neg { -secs } else { secs }))
        }
    }
}

fn parse_access_net(a: &str) -> Result<Vec<IpNet>, String> {
    if a == "all" {
        return Ok(vec![
            IpNet::from_str("0.0.0.0/0").unwrap(),
            IpNet::from_str("::/0").unwrap(),
        ]);
    }
    if let Ok(net) = IpNet::from_str(a) {
        return Ok(vec![net]);
    }
    if let Ok(ip) = IpAddr::from_str(a) {
        let net = match ip {
            IpAddr::V4(v4) => IpNet::from_str(&format!("{v4}/32")).unwrap(),
            IpAddr::V6(v6) => IpNet::from_str(&format!("{v6}/128")).unwrap(),
        };
        return Ok(vec![net]);
    }
    Err(format!("invalid address/CIDR `{a}`"))
}

fn parse_referers(d: &Directive) -> Result<RefererConf, ConfigError> {
    let mut conf = RefererConf {
        server_names: false,
        patterns: Vec::new(),
    };
    for a in &d.args {
        match a.as_str() {
            "none" => conf.patterns.push(RefererPattern::None),
            "blocked" => conf.patterns.push(RefererPattern::Blocked),
            "server_names" => conf.server_names = true,
            other => {
                if let Some(re) = other.strip_prefix('~') {
                    let re = Regex::new(re)
                        .map_err(|e| d.err(format!("invalid referer regex `{other}`: {e}")))?;
                    conf.patterns.push(RefererPattern::Regex(re));
                } else if other.contains('*') {
                    conf.patterns
                        .push(RefererPattern::Wildcard(other.to_string()));
                } else {
                    conf.patterns
                        .push(RefererPattern::Domain(other.to_string()));
                }
            }
        }
    }
    Ok(conf)
}

fn parse_limit_req_zone(d: &Directive) -> Result<LimitReqZone, ConfigError> {
    let key = d
        .arg(0)
        .ok_or_else(|| d.err("limit_req_zone requires a key"))?
        .to_string();
    let mut name = None;
    let mut rate = None;
    for a in &d.args[1..] {
        if let Some(v) = a.strip_prefix("zone=") {
            name = Some(v.split(':').next().unwrap_or(v).to_string());
        } else if let Some(v) = a.strip_prefix("rate=") {
            rate = Some(parse_rate(v).map_err(|e| d.err(e))?);
        }
    }
    Ok(LimitReqZone {
        name: name.ok_or_else(|| d.err("limit_req_zone requires zone=NAME:SIZE"))?,
        key,
        rate: rate.ok_or_else(|| d.err("limit_req_zone requires rate="))?,
    })
}

fn parse_limit_conn_zone(d: &Directive) -> Result<LimitConnZone, ConfigError> {
    let key = d
        .arg(0)
        .ok_or_else(|| d.err("limit_conn_zone requires a key"))?
        .to_string();
    let mut name = None;
    for a in &d.args[1..] {
        if let Some(v) = a.strip_prefix("zone=") {
            name = Some(v.split(':').next().unwrap_or(v).to_string());
        }
    }
    Ok(LimitConnZone {
        name: name.ok_or_else(|| d.err("limit_conn_zone requires zone=NAME:SIZE"))?,
        key,
    })
}

fn parse_limit_req(d: &Directive) -> Result<LimitReqRef, ConfigError> {
    let mut zone = None;
    let mut burst = 0;
    let mut nodelay = false;
    for a in &d.args {
        if let Some(v) = a.strip_prefix("zone=") {
            zone = Some(v.to_string());
        } else if let Some(v) = a.strip_prefix("burst=") {
            burst = parse_u32(v).map_err(|e| d.err(e))?;
        } else if a == "nodelay" {
            nodelay = true;
        } else if a.starts_with("delay=") {
            // accepted, treated as nodelay
            nodelay = true;
        }
    }
    Ok(LimitReqRef {
        zone: zone.ok_or_else(|| d.err("limit_req requires zone="))?,
        burst,
        nodelay,
    })
}

fn parse_limit_conn(d: &Directive) -> Result<LimitConnRef, ConfigError> {
    let zone = d
        .arg(0)
        .ok_or_else(|| d.err("limit_conn requires a zone"))?
        .to_string();
    let limit = parse_u32(d.arg(1).unwrap_or("1")).map_err(|e| d.err(e))?;
    Ok(LimitConnRef { zone, limit })
}

fn parse_next_upstream(d: &Directive) -> Result<Vec<NextUpstream>, ConfigError> {
    let mut out = Vec::new();
    for a in &d.args {
        out.push(match a.as_str() {
            "error" => NextUpstream::Error,
            "timeout" => NextUpstream::Timeout,
            "invalid_header" => NextUpstream::InvalidHeader,
            "http_500" => NextUpstream::Http500,
            "http_502" => NextUpstream::Http502,
            "http_503" => NextUpstream::Http503,
            "http_504" => NextUpstream::Http504,
            "http_403" => NextUpstream::Http403,
            "http_404" => NextUpstream::Http404,
            "off" => NextUpstream::Off,
            other => return Err(d.err(format!("invalid proxy_next_upstream value `{other}`"))),
        });
    }
    Ok(out)
}

fn parse_sticky(d: &Directive) -> Result<StickyConf, ConfigError> {
    if d.arg(0) != Some("cookie") {
        return Err(d.err("only `sticky cookie` is supported"));
    }
    let name = d
        .arg(1)
        .ok_or_else(|| d.err("sticky cookie requires a name"))?;
    let mut conf = StickyConf {
        cookie: name.to_string(),
        path: None,
        httponly: true,
        secure: false,
        samesite: None,
    };
    for p in &d.args[2..] {
        if let Some(v) = p.strip_prefix("path=") {
            conf.path = Some(v.to_string());
        } else if p == "httponly" {
            conf.httponly = true;
        } else if p == "nohttponly" {
            conf.httponly = false;
        } else if p == "secure" {
            conf.secure = true;
        } else if let Some(v) = p.strip_prefix("samesite=") {
            conf.samesite = Some(v.to_string());
        } else if p.starts_with("expires=") || p.starts_with("domain=") {
            // accepted, not emitted
        } else {
            return Err(d.err(format!("unknown sticky parameter `{p}`")));
        }
    }
    Ok(conf)
}

/// `$name` / `${name}` → `name`, matching how `var_get` looks variables up.
fn normalize_var_name(s: &str) -> &str {
    let s = s.strip_prefix('$').unwrap_or(s);
    s.strip_prefix('{')
        .and_then(|r| r.strip_suffix('}'))
        .unwrap_or(s)
}

fn parse_map(d: &Directive) -> Result<MapConf, ConfigError> {
    let source = d
        .arg(0)
        .ok_or_else(|| d.err("map requires a source variable"))?
        .to_string();
    if d.arg(1).is_none() {
        return Err(d.err("map requires a destination variable"));
    }
    let dest = normalize_var_name(d.arg(1).unwrap_or("map_result")).to_string();
    let mut conf = MapConf {
        source,
        dest,
        default: None,
        entries: Vec::new(),
    };
    for item in d
        .block
        .as_ref()
        .ok_or_else(|| d.err("map requires a block"))?
    {
        if item.name == "default" {
            conf.default = item.arg(0).map(str::to_string);
        } else if item.name.starts_with('~') {
            return Err(item.err("regex map keys are not supported"));
        } else {
            conf.entries
                .push((item.name.clone(), item.arg(0).unwrap_or("").to_string()));
        }
    }
    Ok(conf)
}

/// Accept the protocol names nginx knows; TLSv1/TLSv1.1 are validated here but
/// dropped later because rustls does not implement them.
fn validate_ssl_protocols(d: &Directive) -> Result<(), ConfigError> {
    if d.args.is_empty() {
        return Err(d.err("ssl_protocols requires at least one protocol"));
    }
    for a in &d.args {
        if !matches!(a.as_str(), "TLSv1" | "TLSv1.1" | "TLSv1.2" | "TLSv1.3") {
            return Err(d.err(format!(
                "invalid ssl_protocols value `{a}` (expected TLSv1, TLSv1.1, TLSv1.2 or TLSv1.3)"
            )));
        }
    }
    Ok(())
}

/// `set $var value;` — the name is stored without `$`, like map destinations.
fn parse_set_action(d: &Directive) -> Result<IfAction, ConfigError> {
    if d.args.len() != 2 {
        return Err(d.err("set requires a variable name and a value"));
    }
    let name = &d.args[0];
    if !name.starts_with('$') {
        return Err(d.err("set variable name must start with `$`"));
    }
    Ok(IfAction::Set {
        name: normalize_var_name(name).to_string(),
        value: d.args[1].clone(),
    })
}

fn parse_if(builder: &Builder<'_>, d: &Directive, in_location: bool) -> Result<IfConf, ConfigError> {
    let joined = d.args.join(" ");
    let inner = joined
        .trim()
        .strip_prefix('(')
        .and_then(|s| s.strip_suffix(')'))
        .ok_or_else(|| d.err("`if` condition must be wrapped in parentheses"))?;
    let parts: Vec<&str> = inner.split_whitespace().collect();
    let cond = match parts.as_slice() {
        [left] => IfCond {
            left: (*left).to_string(),
            op: IfOp::Truthy,
            right: None,
        },
        [left, "=", right] => IfCond {
            left: (*left).to_string(),
            op: IfOp::Eq,
            right: Some((*right).to_string()),
        },
        [left, "!=", right] => IfCond {
            left: (*left).to_string(),
            op: IfOp::Ne,
            right: Some((*right).to_string()),
        },
        [left, op @ ("~" | "~*" | "!~" | "!~*"), right] => {
            let ci = op.ends_with('*');
            let neg = op.starts_with('!');
            let pattern = if ci {
                format!("(?i){right}")
            } else {
                (*right).to_string()
            };
            let re = Regex::new(&pattern)
                .map_err(|e| d.err(format!("invalid if regex `{right}`: {e}")))?;
            IfCond {
                left: (*left).to_string(),
                op: if neg {
                    IfOp::NotRegex(re)
                } else {
                    IfOp::Regex(re)
                },
                right: Some((*right).to_string()),
            }
        }
        _ => return Err(d.err("unsupported `if` condition")),
    };
    let mut actions = Vec::new();
    for item in d
        .block
        .as_ref()
        .ok_or_else(|| d.err("if requires a block"))?
    {
        match item.name.as_str() {
            "return" => actions.push(IfAction::Return(parse_return(item)?)),
            "rewrite" => actions.push(IfAction::Rewrite(parse_rewrite(item)?)),
            "add_header" => {
                let name = item
                    .arg(0)
                    .ok_or_else(|| item.err("add_header requires a name"))?
                    .to_string();
                let always = item.args.iter().any(|a| a == "always");
                actions.push(IfAction::AddHeader(HeaderOp {
                    name,
                    value: item.arg(1).unwrap_or("").to_string(),
                    always,
                }));
            }
            "proxy_pass" => {
                // nginx allows proxy_pass in `if in location`, but rejects a
                // URI part there because the replacement prefix is ambiguous.
                if !in_location {
                    return Err(item.err("`proxy_pass` is only allowed in `if` inside location"));
                }
                let pass = builder.parse_proxy_pass(item, true)?;
                if pass.uri.is_some() {
                    return Err(item.err("proxy_pass cannot have URI part inside `if`"));
                }
                actions.push(IfAction::ProxyPass(std::sync::Arc::new(pass)));
            }
            "set" => actions.push(parse_set_action(item)?),
            other => {
                return Err(item.err(format!(
                    "`{other}` inside `if` is not supported (only return/rewrite/add_header/proxy_pass/set)"
                )))
            }
        }
    }
    Ok(IfConf { cond, actions })
}

fn split_host_port(s: &str, default_port: u16) -> Option<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let (host, tail) = rest.split_once(']')?;
        let port = match tail.strip_prefix(':') {
            Some(p) => p.parse().ok()?,
            None => default_port,
        };
        return Some((host.to_string(), port));
    }
    match s.rsplit_once(':') {
        Some((host, port))
            if !port.is_empty()
                && port.chars().all(|c| c.is_ascii_digit())
                && !host.contains(':') =>
        {
            Some((host.to_string(), port.parse().ok()?))
        }
        _ => Some((s.to_string(), default_port)),
    }
}

fn resolve_addr(host: &str, port: u16) -> Vec<SocketAddr> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return vec![SocketAddr::new(ip, port)];
    }
    let target = format!("{host}:{port}");
    match target.to_socket_addrs() {
        Ok(iter) => iter.collect(),
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::parser;

    fn build(src: &str) -> Config {
        let dirs = parser::parse_source(src, "t.conf").unwrap();
        build_config(dirs, Path::new("/tmp/rix"), Path::new("t.conf")).unwrap()
    }

    fn try_build(src: &str) -> Result<Config, ConfigError> {
        let dirs = parser::parse_source(src, "t.conf").unwrap();
        build_config(dirs, Path::new("/tmp/rix"), Path::new("t.conf"))
    }

    #[test]
    fn listen_params() {
        let c = build(
            r#"http { server {
                listen 127.0.0.1:8443 ssl http2 default_server;
                listen [::]:8443;
                server_name a.example.com *.example.com;
                ssl_certificate /tmp/cert.pem;
                ssl_certificate_key /tmp/key.pem;
                location / { root /srv; }
            } }"#,
        );
        let srv = &c.http.unwrap().servers[0];
        assert_eq!(srv.listens.len(), 2);
        assert!(srv.listens[0].ssl);
        assert!(srv.listens[0].http2);
        assert!(srv.listens[0].default_server);
        assert_eq!(srv.names.len(), 2);
    }

    #[test]
    fn upstream_and_proxy() {
        let c = build(
            r#"http {
                upstream app {
                    server 127.0.0.1:9001 weight=2;
                    server 127.0.0.1:9002 backup;
                    least_conn;
                    keepalive 16;
                    sticky cookie sid path=/;
                }
                server {
                    listen 8080;
                    location /api/ {
                        proxy_pass http://app/v1/;
                        proxy_set_header X-Real-IP $remote_addr;
                        proxy_read_timeout 5s;
                    }
                }
            }"#,
        );
        let http = c.http.unwrap();
        let up = http.upstreams.get("app").unwrap();
        assert_eq!(up.nodes.len(), 2);
        assert_eq!(up.nodes[0].weight, 2);
        assert_eq!(up.keepalive, Some(16));
        assert!(up.sticky.is_some());
        let loc = &http.servers[0].locations[0];
        let pass = loc.scope.proxy.pass.as_ref().unwrap();
        assert_eq!(pass.uri.as_deref(), Some("/v1/"));
        assert_eq!(loc.scope.proxy.read_timeout, Some(Duration::from_secs(5)));
    }

    #[test]
    fn proxy_pass_inside_if_in_location() {
        let c = build(
            r#"http { server {
                listen 8080;
                location / {
                    if ($http_x_route = special) {
                        proxy_pass http://127.0.0.1:9001;
                    }
                    proxy_pass http://127.0.0.1:9002;
                }
            } }"#,
        );
        let http = c.http.unwrap();
        let loc = &http.servers[0].locations[0];
        match &loc.scope.ifs[0].actions[0] {
            IfAction::ProxyPass(p) => {
                assert_eq!(p.port, 9001);
                assert_eq!(p.uri, None, "if proxy_pass keeps the original URI");
            }
            other => panic!("unexpected if action {other:?}"),
        }
        assert_eq!(loc.scope.proxy.pass.as_ref().unwrap().port, 9002);
    }

    #[test]
    fn proxy_pass_inside_if_rejects_uri_part_and_server_scope() {
        let err = try_build(
            r#"http { server {
                listen 8080;
                location / {
                    if ($http_x_route = special) { proxy_pass http://127.0.0.1:9001/v1/; }
                }
            } }"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("URI part"), "unexpected: {err}");

        let err = try_build(
            r#"http { server {
                listen 8080;
                if ($http_x_route = special) { proxy_pass http://127.0.0.1:9001; }
                location / { proxy_pass http://127.0.0.1:9002; }
            } }"#,
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("only allowed in `if` inside location"),
            "unexpected: {err}"
        );
    }

    #[test]
    fn set_is_parsed_in_scope_and_if() {
        let c = build(
            r#"http { server {
                listen 8080;
                set $backend http://127.0.0.1:9001;
                location / {
                    if ($http_x = special) { set $backend http://127.0.0.1:9002; }
                    proxy_pass $backend;
                }
            } }"#,
        );
        let http = c.http.unwrap();
        let srv = &http.servers[0];
        assert_eq!(srv.scope.ifs.len(), 1, "scope-level set joins the if list");
        match &srv.scope.ifs[0].actions[0] {
            IfAction::Set { name, value } => {
                assert_eq!(name, "backend");
                assert_eq!(value, "http://127.0.0.1:9001");
            }
            other => panic!("unexpected action {other:?}"),
        }
        assert!(matches!(
            srv.locations[0].scope.ifs[0].actions[0],
            IfAction::Set { .. }
        ));
    }

    #[test]
    fn set_validates_arguments() {
        let err = try_build(
            r#"http { server {
                listen 8080;
                location / { set backend http://127.0.0.1:9001; }
            } }"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("must start with `$`"), "{err}");

        let err = try_build(
            r#"http { server {
                listen 8080;
                location / { set $backend; }
            } }"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("requires a variable name and a value"), "{err}");
    }

    #[test]
    fn map_destination_is_normalized() {
        let c = build(
            r#"http {
                map $http_x $backend { default a; }
                map $http_y $other { default b; }
                server { listen 8080; }
            }"#,
        );
        let http = c.http.unwrap();
        assert_eq!(http.maps[0].dest, "backend");
        assert_eq!(http.maps[1].dest, "other");
        assert_eq!(normalize_var_name("${braced}"), "braced");
    }

    #[test]
    fn proxy_pass_with_variables_is_kept_as_template() {
        let c = build(
            r#"http { server {
                listen 8080;
                location / { proxy_pass $backend; }
                location /full { proxy_pass http://$host$request_uri; }
            } }"#,
        );
        let http = c.http.unwrap();
        let locs = &http.servers[0].locations;
        assert_eq!(locs[0].scope.proxy.pass.as_ref().unwrap().dynamic.as_deref(), Some("$backend"));
        let full = locs[1].scope.proxy.pass.as_ref().unwrap();
        assert_eq!(full.dynamic.as_deref(), Some("http://$host$request_uri"));
        assert!(full.addrs.is_empty(), "nothing is resolved at config time");
    }

    #[test]
    fn stream_proxy_pass_still_rejects_variables() {
        let err = try_build(
            r#"stream { server {
                listen 3307;
                proxy_pass $backend;
            } }"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("not supported here"), "{err}");
    }

    #[test]
    fn ssl_protocols_http_inheritance_and_override() {
        let c = build(
            r#"http {
                ssl_protocols TLSv1.3;
                server {
                    listen 443 ssl;
                    ssl_certificate /tmp/c.pem;
                    ssl_certificate_key /tmp/k.pem;
                }
                server {
                    listen 8443 ssl;
                    ssl_certificate /tmp/c.pem;
                    ssl_certificate_key /tmp/k.pem;
                    ssl_protocols TLSv1.2 TLSv1.3;
                }
            }"#,
        );
        let http = c.http.unwrap();
        assert_eq!(http.servers[0].ssl_protocols, vec!["TLSv1.3"]);
        assert_eq!(http.servers[1].ssl_protocols, vec!["TLSv1.2", "TLSv1.3"]);
    }

    #[test]
    fn ssl_protocols_defaults_and_validation() {
        let c = build(
            r#"http { server {
                listen 443 ssl;
                ssl_certificate /tmp/c.pem;
                ssl_certificate_key /tmp/k.pem;
            } }"#,
        );
        let http = c.http.unwrap();
        assert_eq!(http.servers[0].ssl_protocols, vec!["TLSv1.2", "TLSv1.3"]);

        let err = try_build(
            r#"http {
                ssl_protocols TLSv1.4;
                server { listen 8080; }
            }"#,
        )
        .unwrap_err();
        assert!(err.to_string().contains("invalid ssl_protocols"), "{err}");
    }

    #[test]
    fn ssl_protocols_alone_does_not_enable_tls() {
        let c = build(
            r#"http { server {
                listen 8080;
                ssl_protocols TLSv1.3;
            } }"#,
        );
        let http = c.http.unwrap();
        assert!(!http.servers[0].listens[0].ssl);
        assert!(http.servers[0].ssl.is_none());
    }

    #[test]
    fn zones_and_limits() {
        let c = build(
            r#"http {
                limit_req_zone $binary_remote_addr zone=one:10m rate=10r/s;
                limit_conn_zone $binary_remote_addr zone=addr:10m;
                server {
                    listen 80;
                    location / { limit_req zone=one burst=5 nodelay; limit_conn addr 10; }
                }
            }"#,
        );
        let http = c.http.unwrap();
        assert!(http.limit_req_zones.contains_key("one"));
        assert_eq!(
            http.limit_conn_zones.get("addr").unwrap().key,
            "$binary_remote_addr"
        );
        let loc = &http.servers[0].locations[0];
        assert_eq!(loc.scope.limit_reqs[0].burst, 5);
        assert_eq!(loc.scope.limit_conns[0].limit, 10);
    }

    #[test]
    fn stream_tcp() {
        let c = build(
            r#"stream {
                upstream db { server 127.0.0.1:3306; }
                server { listen 3307; proxy_pass db; proxy_timeout 1m; }
            }"#,
        );
        let s = c.stream.unwrap();
        assert_eq!(s.servers.len(), 1);
        assert_eq!(s.servers[0].proxy_pass.host, "db");
    }

    #[test]
    fn gzip_partial_inheritance() {
        let c = build(
            r#"http {
                gzip on;
                gzip_types text/css application/json;
                server {
                    listen 80;
                    location /a { gzip off; }
                    location /b { root /srv; }
                }
            }"#,
        );
        let srv = &c.http.unwrap().servers[0];
        assert!(!srv.locations[0].scope.gzip.effective().on);
        assert!(srv.locations[0]
            .scope
            .gzip
            .effective()
            .allows_type("application/json"));
        assert!(srv.locations[1].scope.gzip.effective().on);
    }

    #[test]
    fn gzip_buffers_is_accepted_silently() {
        let c = build(
            r#"http {
                gzip_buffers 16 64k;
                server {
                    listen 80;
                    gzip_buffers 8 32k;
                    location /a { gzip_buffers 4 16k; }
                }
            }"#,
        );
        assert!(c.warnings.is_empty(), "warnings: {:?}", c.warnings);
    }
}
