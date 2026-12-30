//! Typed configuration model produced from the directive tree.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ipnet::IpNet;
use regex::Regex;

use crate::logfmt::LogFormat;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Debug,
    Info,
    Notice,
    Warn,
    Error,
    Crit,
    Alert,
    Emerg,
}

impl LogLevel {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s.to_ascii_lowercase().as_str() {
            "debug" => LogLevel::Debug,
            "info" => LogLevel::Info,
            "notice" => LogLevel::Notice,
            "warn" => LogLevel::Warn,
            "error" => LogLevel::Error,
            "crit" => LogLevel::Crit,
            "alert" => LogLevel::Alert,
            "emerg" => LogLevel::Emerg,
            _ => return None,
        })
    }

    pub fn as_str(self) -> &'static str {
        match self {
            LogLevel::Debug => "debug",
            LogLevel::Info => "info",
            LogLevel::Notice => "notice",
            LogLevel::Warn => "warn",
            LogLevel::Error => "error",
            LogLevel::Crit => "crit",
            LogLevel::Alert => "alert",
            LogLevel::Emerg => "emerg",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ErrorLogConf {
    pub path: PathBuf,
    pub level: LogLevel,
}

impl ErrorLogConf {
    pub fn is_stderr(&self) -> bool {
        self.path.as_os_str() == "stderr" || self.path.as_os_str() == "-"
    }
}

#[derive(Debug, Clone)]
pub struct ModuleParams {
    pub name: String,
    pub params: Vec<String>,
}

/// A directive claimed by a plugin with `rix_plugin_directives`, kept verbatim
/// so the host can dispatch it after the module is loaded.
#[derive(Debug, Clone)]
pub struct PluginDirective {
    pub name: String,
    pub args: Vec<String>,
    pub file: String,
    pub line: u32,
}

#[derive(Debug, Clone)]
pub struct MainConf {
    pub worker_processes: usize,
    pub error_log: ErrorLogConf,
    pub pid: Option<PathBuf>,
    pub load_modules: Vec<PathBuf>,
    pub module_params: Vec<ModuleParams>,
    pub worker_shutdown_timeout: Duration,
    pub daemon: bool,
    pub user: Option<String>,
    pub worker_connections: Option<usize>,
}

#[derive(Debug, Clone)]
pub struct AccessLogConf {
    pub path: PathBuf,
    pub format: String,
    pub buffer: Option<usize>,
    pub flush: Option<Duration>,
    pub rotate: Option<u64>,
    pub rotate_keep: usize,
}

/// Partial gzip directives as written at one configuration level.
#[derive(Debug, Clone, Default)]
pub struct GzipConf {
    pub on: Option<bool>,
    pub types: Option<Vec<String>>,
    pub min_length: Option<usize>,
    pub comp_level: Option<u32>,
    pub vary: Option<bool>,
}

impl GzipConf {
    /// Fill unset fields from the parent level (nginx inheritance).
    pub fn inherit(&mut self, parent: &GzipConf) {
        if self.on.is_none() {
            self.on = parent.on;
        }
        if self.types.is_none() {
            self.types = parent.types.clone();
        }
        if self.min_length.is_none() {
            self.min_length = parent.min_length;
        }
        if self.comp_level.is_none() {
            self.comp_level = parent.comp_level;
        }
        if self.vary.is_none() {
            self.vary = parent.vary;
        }
    }

    pub fn effective(&self) -> GzipConfig {
        let d = GzipConfig::default();
        GzipConfig {
            on: self.on.unwrap_or(d.on),
            types: self.types.clone().unwrap_or(d.types),
            min_length: self.min_length.unwrap_or(d.min_length),
            comp_level: self.comp_level.unwrap_or(d.comp_level),
            vary: self.vary.unwrap_or(d.vary),
        }
    }
}

/// `open_file_cache` settings. `None` on [`ScopeConf`] means the cache is off,
/// matching nginx's default.
#[derive(Debug, Clone, Copy)]
pub struct OpenFileCacheConf {
    /// Upper bound on cached entries (`max=`).
    pub max_entries: usize,
    /// Entries unused for this long are dropped when the cache is full
    /// (`inactive=`).
    pub inactive: Duration,
    /// Metadata older than this is refreshed on the next request
    /// (`open_file_cache_valid`).
    pub valid: Duration,
}

/// Resolved gzip settings used by the runtime.
#[derive(Debug, Clone)]
pub struct GzipConfig {
    pub on: bool,
    pub types: Vec<String>,
    pub min_length: usize,
    pub comp_level: u32,
    pub vary: bool,
}

impl Default for GzipConfig {
    fn default() -> Self {
        GzipConfig {
            on: false,
            types: vec!["text/html".into()],
            min_length: 20,
            comp_level: 1,
            vary: false,
        }
    }
}

impl GzipConfig {
    /// Whether the given content type is compressible under this config.
    pub fn allows_type(&self, content_type: &str) -> bool {
        let ct = content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        self.types.iter().any(|t| {
            let t = t.to_ascii_lowercase();
            if t.ends_with("/*") {
                ct.starts_with(&t[..t.len() - 1])
            } else {
                ct == t
            }
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpiresConf {
    Off,
    Epoch,
    Max,
    Duration(i64),
}

#[derive(Debug, Clone)]
pub struct HeaderOp {
    pub name: String,
    pub value: String,
    pub always: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RewriteFlag {
    None,
    Last,
    Break,
    Redirect,
    Permanent,
}

#[derive(Debug, Clone)]
pub struct RewriteConf {
    pub pattern: String,
    pub regex: Regex,
    pub replacement: String,
    pub flag: RewriteFlag,
}

#[derive(Debug, Clone)]
pub struct ReturnConf {
    pub status: u16,
    /// Body text, or redirect target for 3xx.
    pub body: Option<String>,
}

#[derive(Debug, Clone)]
pub struct TryFilesConf {
    pub items: Vec<String>,
}

#[derive(Debug, Clone)]
pub enum AccessRule {
    Allow(IpNet),
    Deny(IpNet),
}

#[derive(Debug, Clone)]
pub struct AuthBasicConf {
    pub realm: String,
    pub file: PathBuf,
}

#[derive(Debug, Clone)]
pub enum RefererPattern {
    None,
    Blocked,
    Domain(String),
    Wildcard(String),
    Regex(Regex),
}

#[derive(Debug, Clone)]
pub struct RefererConf {
    pub server_names: bool,
    pub patterns: Vec<RefererPattern>,
}

#[derive(Debug, Clone)]
pub struct LimitReqZone {
    pub name: String,
    pub key: String,
    pub rate: f64,
}

#[derive(Debug, Clone)]
pub struct LimitReqRef {
    pub zone: String,
    pub burst: u32,
    pub nodelay: bool,
}

#[derive(Debug, Clone)]
pub struct LimitConnZone {
    pub name: String,
    pub key: String,
}

#[derive(Debug, Clone)]
pub struct LimitConnRef {
    pub zone: String,
    pub limit: u32,
}

#[derive(Debug, Clone)]
pub struct ErrorPageConf {
    pub codes: Vec<u16>,
    pub target: String,
    pub override_status: Option<u16>,
}

#[derive(Debug, Clone)]
pub enum NextUpstream {
    Error,
    Timeout,
    InvalidHeader,
    Http500,
    Http502,
    Http503,
    Http504,
    Http403,
    Http404,
    Off,
}

#[derive(Debug, Clone)]
pub struct ProxyPass {
    pub scheme: String,
    pub host: String,
    pub port: u16,
    /// `None` = no URI part (pass the original request URI untouched),
    /// `Some("/")` = replace the matched prefix with `/`.
    pub uri: Option<String>,
    pub upstream: Option<String>,
    pub addrs: Vec<SocketAddr>,
    /// Original `proxy_pass` value when it contains variables. The other
    /// fields are then only partially filled; the target is expanded and
    /// resolved per request.
    pub dynamic: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct ProxyConf {
    pub pass: Option<Arc<ProxyPass>>,
    pub set_headers: Vec<(String, String)>,
    pub hide_headers: Vec<String>,
    pub pass_request_headers: Option<bool>,
    pub http_version: Option<String>,
    pub connect_timeout: Option<Duration>,
    pub read_timeout: Option<Duration>,
    pub send_timeout: Option<Duration>,
    pub next_upstream: Option<Vec<NextUpstream>>,
    pub next_upstream_tries: Option<u32>,
    pub cookie_domain: Vec<(String, String)>,
    pub cookie_path: Vec<(String, String)>,
    pub cookie_flags: Vec<(Option<String>, Vec<String>)>,
    pub ssl_verify: Option<bool>,
    pub ssl_server_name: Option<bool>,
    pub buffering: Option<bool>,
}

impl ProxyConf {
    pub fn merge_from(&mut self, parent: &ProxyConf) {
        macro_rules! inherit {
            ($($f:ident),*) => { $( if self.$f.is_none() { self.$f = parent.$f.clone(); } )* };
        }
        inherit!(
            pass,
            pass_request_headers,
            http_version,
            connect_timeout,
            read_timeout,
            send_timeout,
            next_upstream,
            next_upstream_tries,
            ssl_verify,
            ssl_server_name,
            buffering
        );
        if self.set_headers.is_empty() {
            self.set_headers = parent.set_headers.clone();
        }
        if self.hide_headers.is_empty() {
            self.hide_headers = parent.hide_headers.clone();
        }
        if self.cookie_domain.is_empty() {
            self.cookie_domain = parent.cookie_domain.clone();
        }
        if self.cookie_path.is_empty() {
            self.cookie_path = parent.cookie_path.clone();
        }
        if self.cookie_flags.is_empty() {
            self.cookie_flags = parent.cookie_flags.clone();
        }
    }
}

#[derive(Debug, Clone)]
pub struct IfCond {
    pub left: String,
    pub op: IfOp,
    pub right: Option<String>,
}

#[derive(Debug, Clone)]
pub enum IfOp {
    Truthy,
    Eq,
    Ne,
    Regex(Regex),
    NotRegex(Regex),
}

#[derive(Debug, Clone)]
pub enum IfAction {
    Return(ReturnConf),
    Rewrite(RewriteConf),
    AddHeader(HeaderOp),
    /// `proxy_pass` inside `if in location`; overrides the location's target
    /// when the condition holds.
    ProxyPass(Arc<ProxyPass>),
    /// `set $var value;` — also how a scope-level `set` is represented, so
    /// assignments and `if` blocks run in declaration order.
    Set { name: String, value: String },
}

#[derive(Debug, Clone)]
pub struct IfConf {
    pub cond: IfCond,
    pub actions: Vec<IfAction>,
}

#[derive(Debug, Clone, Default)]
pub struct ScopeConf {
    pub root: Option<PathBuf>,
    pub alias: Option<PathBuf>,
    pub index: Option<Vec<String>>,
    pub autoindex: Option<bool>,
    pub access_log: Option<Vec<AccessLogConf>>,
    pub error_pages: Vec<ErrorPageConf>,
    pub client_max_body_size: Option<u64>,
    pub gzip: GzipConf,
    pub add_headers: Vec<HeaderOp>,
    pub expires: Option<ExpiresConf>,
    pub proxy: ProxyConf,
    pub returns: Option<ReturnConf>,
    pub rewrites: Vec<RewriteConf>,
    pub try_files: Option<TryFilesConf>,
    pub access: Vec<AccessRule>,
    pub auth_basic: Option<AuthBasicConf>,
    pub valid_referers: Option<RefererConf>,
    pub limit_reqs: Vec<LimitReqRef>,
    pub limit_conns: Vec<LimitConnRef>,
    pub internal: bool,
    pub ifs: Vec<IfConf>,
    pub default_type: Option<String>,
    pub send_timeout: Option<Duration>,
    pub keepalive_timeout: Option<Duration>,
    pub keepalive_requests: Option<u64>,
    pub client_header_timeout: Option<Duration>,
    pub server_tokens: Option<bool>,
    pub open_file_cache: Option<OpenFileCacheConf>,
    pub open_file_cache_valid: Option<Duration>,
}

impl ScopeConf {
    /// Effective file cache settings; `open_file_cache_valid` only matters when
    /// `open_file_cache` is enabled, like nginx.
    pub fn file_cache(&self) -> Option<OpenFileCacheConf> {
        self.open_file_cache.map(|mut c| {
            if let Some(valid) = self.open_file_cache_valid {
                c.valid = valid;
            }
            c
        })
    }
}

impl ScopeConf {
    /// Merge `child` over `parent` following nginx inheritance rules:
    /// scalar/optional directives are inherited unless overridden, array-like
    /// directives replace the parent's value entirely when specified.
    pub fn merged(parent: &ScopeConf, child: &ScopeConf) -> ScopeConf {
        let mut out = parent.clone();
        macro_rules! inherit {
            ($($f:ident),*) => { $( if child.$f.is_some() { out.$f = child.$f.clone(); } )* };
        }
        inherit!(
            root,
            index,
            autoindex,
            access_log,
            client_max_body_size,
            expires,
            default_type,
            send_timeout,
            keepalive_timeout,
            keepalive_requests,
            client_header_timeout,
            server_tokens,
            open_file_cache,
            open_file_cache_valid
        );
        if child.alias.is_some() {
            out.alias = child.alias.clone();
        }
        if child.returns.is_some() {
            out.returns = child.returns.clone();
        }
        if child.try_files.is_some() {
            out.try_files = child.try_files.clone();
        }
        if child.auth_basic.is_some() {
            out.auth_basic = child.auth_basic.clone();
        }
        if child.valid_referers.is_some() {
            out.valid_referers = child.valid_referers.clone();
        }
        if !child.error_pages.is_empty() {
            out.error_pages = child.error_pages.clone();
        }
        if !child.add_headers.is_empty() {
            out.add_headers = child.add_headers.clone();
        }
        if !child.rewrites.is_empty() {
            out.rewrites = child.rewrites.clone();
        }
        if !child.access.is_empty() {
            out.access = child.access.clone();
        }
        if !child.ifs.is_empty() {
            out.ifs = child.ifs.clone();
        }
        if !child.limit_reqs.is_empty() {
            out.limit_reqs = child.limit_reqs.clone();
        }
        if !child.limit_conns.is_empty() {
            out.limit_conns = child.limit_conns.clone();
        }
        out.internal = parent.internal || child.internal;
        out.gzip = child.gzip.clone();
        out.gzip.inherit(&parent.gzip);
        out.proxy = {
            let mut p = child.proxy.clone();
            p.merge_from(&parent.proxy);
            p
        };
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ListenConf {
    pub addr: IpAddr,
    pub port: u16,
    pub ssl: bool,
    pub http2: bool,
    pub quic: bool,
    pub default_server: bool,
    pub reuseport: bool,
    pub udp: bool,
    pub proxy_protocol: bool,
}

impl ListenConf {
    pub fn socket_addr(&self) -> SocketAddr {
        SocketAddr::new(self.addr, self.port)
    }
}

#[derive(Debug, Clone)]
pub enum ServerName {
    Exact(String),
    /// `*.example.com` — stored as `.example.com`.
    LeadingWildcard(String),
    /// `www.*` — stored as `www.`.
    TrailingWildcard(String),
    Regex(Regex),
}

#[derive(Debug, Clone, Default)]
pub struct SslConf {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocationMatcher {
    Exact,
    Prefix,
    PrefixNoRegex,
    Regex,
    RegexCi,
}

#[derive(Debug, Clone)]
pub struct LocationConf {
    pub matcher: LocationMatcher,
    pub pattern: String,
    pub regex: Option<Regex>,
    pub children: Vec<LocationConf>,
    /// Effective (already merged with parent) scope.
    pub scope: ScopeConf,
}

#[derive(Debug, Clone)]
pub struct ServerConf {
    pub id: usize,
    pub listens: Vec<ListenConf>,
    pub names: Vec<ServerName>,
    pub ssl: Option<SslConf>,
    /// Effective `ssl_protocols` (server value, else http value, else
    /// TLSv1.2 + TLSv1.3). Kept outside `SslConf` so it also applies to
    /// servers whose certificate comes from a plugin.
    pub ssl_protocols: Vec<String>,
    pub scope: ScopeConf,
    pub locations: Vec<LocationConf>,
    /// Directives handled by plugins (`autossl`, ...), dispatched at runtime.
    pub plugin_directives: Vec<PluginDirective>,
    pub display_name: String,
}

#[derive(Debug, Clone)]
pub enum LbPolicy {
    RoundRobin,
    LeastConn,
    IpHash,
    Hash(String),
    Random,
}

#[derive(Debug, Clone)]
pub struct UpstreamNodeConf {
    pub addr: SocketAddr,
    pub host: String,
    pub weight: u32,
    pub max_fails: u32,
    pub fail_timeout: Duration,
    pub backup: bool,
    pub down: bool,
    pub ssl: bool,
}

#[derive(Debug, Clone)]
pub struct StickyConf {
    pub cookie: String,
    pub path: Option<String>,
    pub httponly: bool,
    pub secure: bool,
    pub samesite: Option<String>,
}

#[derive(Debug, Clone)]
pub struct UpstreamConf {
    pub name: String,
    pub nodes: Vec<UpstreamNodeConf>,
    pub policy: LbPolicy,
    pub consistent: bool,
    pub keepalive: Option<usize>,
    pub sticky: Option<StickyConf>,
}

#[derive(Debug, Clone)]
pub struct MapConf {
    pub source: String,
    pub dest: String,
    pub default: Option<String>,
    pub entries: Vec<(String, String)>,
}

#[derive(Debug, Clone)]
pub struct HttpConf {
    pub scope: ScopeConf,
    pub servers: Vec<Arc<ServerConf>>,
    pub upstreams: HashMap<String, Arc<UpstreamConf>>,
    pub log_formats: HashMap<String, LogFormat>,
    pub limit_req_zones: HashMap<String, Arc<LimitReqZone>>,
    pub limit_conn_zones: HashMap<String, Arc<LimitConnZone>>,
    pub maps: Vec<Arc<MapConf>>,
    pub types: HashMap<String, String>,
    pub gzip: GzipConfig,
    pub http2_max_concurrent_streams: u32,
    pub default_type: String,
    pub plugins: Vec<ModuleParams>,
}

#[derive(Debug, Clone)]
pub struct StreamServerConf {
    pub listen: ListenConf,
    pub proxy_pass: ProxyPass,
    pub proxy_timeout: Duration,
    pub connect_timeout: Duration,
}

#[derive(Debug, Clone)]
pub struct StreamConf {
    pub servers: Vec<StreamServerConf>,
    pub upstreams: HashMap<String, Arc<UpstreamConf>>,
    pub log_formats: HashMap<String, LogFormat>,
    pub access_log: Vec<AccessLogConf>,
    pub proxy_timeout: Duration,
}

impl GzipConf {
    /// Whether the given content type is compressible under these directives.
    pub fn allows_type(&self, content_type: &str) -> bool {
        self.effective().allows_type(content_type)
    }
}
