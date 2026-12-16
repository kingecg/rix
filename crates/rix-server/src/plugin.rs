//! Dynamic module host: `dlopen` plugins, ABI validation, request/response hooks.
//!
//! This module contains the crate's only `unsafe` code, isolated to the C ABI
//! boundary between RIX and third-party dynamic libraries.

use std::ffi::CString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use http::header::{HeaderMap, HeaderName, HeaderValue};
use http::Response;

use rix_core::config::{LogLevel, ModuleParams, ServerConf};
use rix_core::vars::VarSource;
use rix_log::ErrorLog;
use rix_plugin_api::{
    ConfigFn, CtxPtr, DirectivesFn, PluginEntry, RixConfigHostApi, RixCtx, RixHostApi, RixPlugin,
    RixStr, RIX_PLUGIN_ABI_VERSION,
};

use crate::http::body::RixBody;
use crate::http::request::{ReqState, ShortResponse};

static ERROR_LOG: OnceLock<Arc<ErrorLog>> = OnceLock::new();

pub struct PluginInstance {
    pub name: String,
    pub version: String,
    /// Directives claimed by this module through `rix_plugin_directives`.
    pub directives: Vec<String>,
    desc: *const RixPlugin,
    config: Option<ConfigFn>,
    _lib: libloading::Library,
}

// Safety: the plugin contract requires hooks to be thread-safe (`Send + Sync`);
// the descriptor lives in the dynamic library's static memory for its lifetime.
unsafe impl Send for PluginInstance {}
unsafe impl Sync for PluginInstance {}

impl PluginInstance {
    fn desc(&self) -> &RixPlugin {
        unsafe { &*self.desc }
    }
}

pub struct PluginRegistry {
    instances: Vec<PluginInstance>,
}

impl PluginRegistry {
    pub fn empty() -> Arc<Self> {
        Arc::new(PluginRegistry {
            instances: Vec::new(),
        })
    }

    pub fn load(
        modules: &[PathBuf],
        params: &[ModuleParams],
        error_log: &Arc<ErrorLog>,
    ) -> anyhow::Result<Arc<Self>> {
        let _ = ERROR_LOG.set(Arc::clone(error_log));
        let mut instances = Vec::new();
        for path in modules {
            let inst = load_one(path, params, error_log)?;
            if inst.directives.is_empty() {
                error_log.info(&format!(
                    "loaded module `{}` {} from {}",
                    inst.name,
                    inst.version,
                    path.display()
                ));
            } else {
                error_log.info(&format!(
                    "loaded module `{}` {} from {} (directives: {})",
                    inst.name,
                    inst.version,
                    path.display(),
                    inst.directives.join(" ")
                ));
            }
            instances.push(inst);
        }
        for p in params {
            if !instances.iter().any(|i| i.name == p.name) {
                error_log.warn(&format!(
                    "rix_module `{}` has no matching load_module",
                    p.name
                ));
            }
        }
        Ok(Arc::new(PluginRegistry { instances }))
    }

    pub fn names(&self) -> Vec<String> {
        self.instances.iter().map(|i| i.name.clone()).collect()
    }

    /// All directives claimed by the loaded modules (deduplicated).
    pub fn directive_names(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for inst in &self.instances {
            for d in &inst.directives {
                if !out.contains(d) {
                    out.push(d.clone());
                }
            }
        }
        out
    }

    /// Dispatch plugin-owned directives of one server block.
    ///
    /// Returns the ACME renewal request (when a module enabled it) and any
    /// configuration errors, which the caller turns into a startup failure.
    pub fn on_config(&self, srv: &ServerConf) -> ConfigOutcome {
        let mut out = ConfigOutcome::default();
        for d in &srv.plugin_directives {
            let Some(inst) = self
                .instances
                .iter()
                .find(|i| i.directives.iter().any(|n| n == &d.name))
            else {
                out.errors.push(format!(
                    "{}:{}: no loaded module handles directive `{}`",
                    d.file, d.line, d.name
                ));
                continue;
            };
            let Some(hook) = inst.config else {
                out.errors.push(format!(
                    "{}:{}: module `{}` does not implement configuration callbacks",
                    d.file, d.line, inst.name
                ));
                continue;
            };
            let mut call = ConfigCall {
                server_name: CString::new(srv.display_name.clone()).unwrap_or_default(),
                has_ssl: srv.listens.iter().any(|l| l.ssl || l.quic),
                acme_days: None,
            };
            let (Ok(name), Ok(args)) =
                (CString::new(d.name.clone()), CString::new(d.args.join(" ")))
            else {
                out.errors.push(format!(
                    "{}:{}: directive `{}` contains a NUL byte",
                    d.file, d.line, d.name
                ));
                continue;
            };
            let rc = unsafe {
                hook(
                    &CONFIG_HOST_API as *const RixConfigHostApi,
                    &mut call as *mut ConfigCall as CtxPtr,
                    RixStr {
                        ptr: name.as_ptr() as *const u8,
                        len: name.as_bytes().len(),
                    },
                    RixStr {
                        ptr: args.as_ptr() as *const u8,
                        len: args.as_bytes().len(),
                    },
                )
            };
            match rc {
                1 => {}
                0 => out.errors.push(format!(
                    "{}:{}: module `{}` did not handle directive `{}`",
                    d.file, d.line, inst.name, d.name
                )),
                _ => out.errors.push(format!(
                    "{}:{}: module `{}` rejected directive `{}`: {}",
                    d.file,
                    d.line,
                    inst.name,
                    d.name,
                    d.args.join(" ")
                )),
            }
            if call.acme_days.is_some() {
                out.acme_days = call.acme_days;
            }
        }
        out
    }

    /// Run request hooks. Returns a short-circuit response when a module
    /// produced one.
    pub fn on_request(&self, req: &mut ReqState) -> Option<ShortResponse> {
        if self.instances.is_empty() {
            return None;
        }
        let mut headers = HeaderMap::new();
        let mut status = 0u16;
        let mut short: Option<ShortResponse> = None;
        for inst in &self.instances {
            let Some(hook) = inst.desc().on_request else {
                continue;
            };
            let mut call = CallCtx {
                req,
                resp_headers: &mut headers,
                resp_status: &mut status,
                short: &mut short,
                strings: Vec::new(),
            };
            let rc = unsafe { hook(&mut call as *mut CallCtx as CtxPtr) };
            if rc == 1 || short.is_some() {
                break;
            }
        }
        short
    }

    /// Run response hooks, allowing modules to change status and headers.
    pub fn on_response(&self, req: &mut ReqState, resp: &mut Response<RixBody>) {
        if self.instances.is_empty() {
            return;
        }
        let mut headers = resp.headers().clone();
        let mut status = resp.status().as_u16();
        for inst in &self.instances {
            let Some(hook) = inst.desc().on_response else {
                continue;
            };
            let mut short = None;
            let mut call = CallCtx {
                req,
                resp_headers: &mut headers,
                resp_status: &mut status,
                short: &mut short,
                strings: Vec::new(),
            };
            unsafe { hook(&mut call as *mut CallCtx as CtxPtr) };
        }
        if let Ok(s) = http::StatusCode::from_u16(status) {
            *resp.status_mut() = s;
        }
        *resp.headers_mut() = headers;
    }
}

/// `libloading` only prints "dlopen failed"; append the OS error behind it.
fn error_detail(e: &dyn std::error::Error) -> String {
    match e.source() {
        Some(src) => format!("{e}: {src}"),
        None => e.to_string(),
    }
}

/// Discover plugin-owned directive names without running `init`.
///
/// Configuration is parsed before the modules are fully loaded, so this cheap
/// probe lets `rix-core` keep those directives instead of dropping them as
/// unknown.
pub fn probe_directives(modules: &[PathBuf]) -> anyhow::Result<Vec<String>> {
    let mut out: Vec<String> = Vec::new();
    for path in modules {
        let lib = unsafe { libloading::Library::new(path) }.map_err(|e| {
            anyhow::anyhow!(
                "cannot load module {}: {}",
                path.display(),
                error_detail(&e)
            )
        })?;
        let names: Vec<String> = unsafe {
            lib.get::<DirectivesFn>(b"rix_plugin_directives\0")
                .ok()
                .map(|f| {
                    f().as_str()
                        .split_whitespace()
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default()
        };
        for name in names {
            if !out.contains(&name) {
                out.push(name);
            }
        }
    }
    Ok(out)
}

fn load_one(
    path: &Path,
    params: &[ModuleParams],
    error_log: &Arc<ErrorLog>,
) -> anyhow::Result<PluginInstance> {
    // libloading's Display drops the platform error detail, so unwrap the
    // source chain to report "No such file or directory" and friends.
    let lib = unsafe { libloading::Library::new(path) }.map_err(|e| {
        anyhow::anyhow!(
            "cannot load module {}: {}",
            path.display(),
            error_detail(&e)
        )
    })?;
    let desc = unsafe {
        let entry: libloading::Symbol<PluginEntry> =
            lib.get(b"rix_plugin_entry\0").map_err(|e| {
                anyhow::anyhow!(
                    "{}: missing rix_plugin_entry: {}",
                    path.display(),
                    error_detail(&e)
                )
            })?;
        entry()
    };
    if desc.is_null() {
        anyhow::bail!("{}: rix_plugin_entry returned null", path.display());
    }
    let plugin = unsafe { &*desc };
    if plugin.abi_version != RIX_PLUGIN_ABI_VERSION {
        anyhow::bail!(
            "{}: unsupported plugin ABI version {} (expected {})",
            path.display(),
            plugin.abi_version,
            RIX_PLUGIN_ABI_VERSION
        );
    }
    let name = unsafe { plugin.name.as_str() }.to_string();
    let version = unsafe { plugin.version.as_str() }.to_string();
    if name.is_empty() {
        anyhow::bail!("{}: plugin name is empty", path.display());
    }
    // Optional configuration extension exports; absent in ABI v1-only modules.
    let directives: Vec<String> = unsafe {
        lib.get::<DirectivesFn>(b"rix_plugin_directives\0")
            .ok()
            .map(|f| {
                f().as_str()
                    .split_whitespace()
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let config: Option<ConfigFn> =
        unsafe { lib.get::<ConfigFn>(b"rix_plugin_config\0").ok().map(|f| *f) };
    let init_params = params
        .iter()
        .find(|p| p.name == name)
        .map(|p| p.params.join(" "))
        .unwrap_or_default();
    match plugin.init {
        Some(init) => {
            let c = CString::new(init_params).unwrap_or_default();
            let rix_str = RixStr {
                ptr: c.as_ptr() as *const u8,
                len: c.as_bytes().len(),
            };
            let rc = unsafe { init(&HOST_API as *const RixHostApi, rix_str) };
            if rc != 0 {
                anyhow::bail!("{}: init failed with code {rc}", path.display());
            }
        }
        None => error_log.warn(&format!("{}: plugin has no init hook", path.display())),
    }
    Ok(PluginInstance {
        name,
        version,
        directives,
        desc,
        config,
        _lib: lib,
    })
}

struct CallCtx<'a> {
    req: &'a mut ReqState,
    resp_headers: &'a mut HeaderMap,
    resp_status: &'a mut u16,
    short: &'a mut Option<ShortResponse>,
    strings: Vec<CString>,
}

/// Result of dispatching plugin directives for one server block.
#[derive(Default)]
pub struct ConfigOutcome {
    /// Renewal period (days) requested by an `autossl`-style directive.
    pub acme_days: Option<u32>,
    /// Configuration errors; any entry aborts startup/reload.
    pub errors: Vec<String>,
}

struct ConfigCall {
    server_name: CString,
    has_ssl: bool,
    acme_days: Option<u32>,
}

unsafe fn config_ref<'a>(ctx: CtxPtr) -> Option<&'a mut ConfigCall> {
    unsafe { (ctx as *mut ConfigCall).as_mut() }
}

unsafe extern "C" fn c_server_name(ctx: CtxPtr, out: *mut RixStr) -> i32 {
    let Some(c) = (unsafe { config_ref(ctx) }) else {
        return 0;
    };
    if out.is_null() {
        return 0;
    }
    unsafe {
        *out = RixStr {
            ptr: c.server_name.as_ptr() as *const u8,
            len: c.server_name.as_bytes().len(),
        };
    }
    1
}

unsafe extern "C" fn c_has_ssl(ctx: CtxPtr) -> i32 {
    match unsafe { config_ref(ctx) } {
        Some(c) if c.has_ssl => 1,
        _ => 0,
    }
}

unsafe extern "C" fn c_acme_enable(ctx: CtxPtr, days: u32) -> i32 {
    let Some(c) = (unsafe { config_ref(ctx) }) else {
        return -1;
    };
    c.acme_days = Some(days.max(1));
    0
}

static CONFIG_HOST_API: RixConfigHostApi = RixConfigHostApi {
    abi_version: RIX_PLUGIN_ABI_VERSION,
    log: h_log,
    server_name: c_server_name,
    server_has_ssl: c_has_ssl,
    acme_enable: c_acme_enable,
};

fn ret_str(ctx: &mut CallCtx, value: String, out: *mut RixStr) -> i32 {
    if out.is_null() {
        return 0;
    }
    let sanitized = value.replace('\0', "");
    let Ok(c) = CString::new(sanitized) else {
        return 0;
    };
    let ptr = c.as_ptr() as *const u8;
    let len = c.as_bytes().len();
    ctx.strings.push(c);
    unsafe {
        *out = RixStr { ptr, len };
    }
    1
}

unsafe fn ctx_ref<'a>(ctx: CtxPtr) -> Option<&'a mut CallCtx<'a>> {
    unsafe { (ctx as *mut CallCtx).as_mut() }
}

unsafe extern "C" fn h_log(level: i32, msg: RixStr) {
    let text = unsafe { msg.as_str() };
    if let Some(log) = ERROR_LOG.get() {
        let lvl = match level {
            0 => LogLevel::Debug,
            1 => LogLevel::Info,
            2 => LogLevel::Notice,
            3 => LogLevel::Warn,
            _ => LogLevel::Error,
        };
        log.log(lvl, text);
    }
}

unsafe extern "C" fn h_req_method(ctx: CtxPtr, out: *mut RixStr) -> i32 {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return 0;
    };
    let v = c.req.method.as_str().to_string();
    ret_str(c, v, out)
}

unsafe extern "C" fn h_req_uri(ctx: CtxPtr, out: *mut RixStr) -> i32 {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return 0;
    };
    let v = c.req.original_uri.clone();
    ret_str(c, v, out)
}

unsafe extern "C" fn h_req_header(ctx: CtxPtr, name: RixStr, out: *mut RixStr) -> i32 {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return 0;
    };
    let n = unsafe { name.as_str() };
    let value = c.req.header_str(n).map(str::to_string);
    match value {
        Some(v) => ret_str(c, v, out),
        None => 0,
    }
}

unsafe extern "C" fn h_req_set_header(ctx: CtxPtr, name: RixStr, value: RixStr) {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return;
    };
    let (Ok(n), Ok(v)) = (
        HeaderName::from_bytes(unsafe { name.as_str() }.as_bytes()),
        HeaderValue::from_str(unsafe { value.as_str() }),
    ) else {
        return;
    };
    c.req.headers.insert(n, v);
}

unsafe extern "C" fn h_req_remove_header(ctx: CtxPtr, name: RixStr) {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return;
    };
    if let Ok(n) = HeaderName::from_bytes(unsafe { name.as_str() }.as_bytes()) {
        c.req.headers.remove(n);
    }
}

unsafe extern "C" fn h_var(ctx: CtxPtr, name: RixStr, out: *mut RixStr) -> i32 {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return 0;
    };
    let n = unsafe { name.as_str() };
    match c.req.var_get(n) {
        Some(v) => ret_str(c, v, out),
        None => 0,
    }
}

unsafe extern "C" fn h_resp_status(ctx: CtxPtr) -> u16 {
    match unsafe { ctx_ref(ctx) } {
        Some(c) => *c.resp_status,
        None => 0,
    }
}

unsafe extern "C" fn h_resp_set_status(ctx: CtxPtr, status: u16) {
    if let Some(c) = unsafe { ctx_ref(ctx) } {
        *c.resp_status = status;
    }
}

unsafe extern "C" fn h_resp_header(ctx: CtxPtr, name: RixStr, out: *mut RixStr) -> i32 {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return 0;
    };
    let n = unsafe { name.as_str() };
    let value = c
        .resp_headers
        .get(n)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    match value {
        Some(v) => ret_str(c, v, out),
        None => 0,
    }
}

unsafe extern "C" fn h_resp_set_header(ctx: CtxPtr, name: RixStr, value: RixStr) {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return;
    };
    let (Ok(n), Ok(v)) = (
        HeaderName::from_bytes(unsafe { name.as_str() }.as_bytes()),
        HeaderValue::from_str(unsafe { value.as_str() }),
    ) else {
        return;
    };
    c.resp_headers.insert(n, v);
}

unsafe extern "C" fn h_resp_remove_header(ctx: CtxPtr, name: RixStr) {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return;
    };
    if let Ok(n) = HeaderName::from_bytes(unsafe { name.as_str() }.as_bytes()) {
        c.resp_headers.remove(n);
    }
}

unsafe extern "C" fn h_respond(
    ctx: CtxPtr,
    status: u16,
    content_type: RixStr,
    body: RixStr,
) -> i32 {
    let Some(c) = (unsafe { ctx_ref(ctx) }) else {
        return 0;
    };
    let ctype = unsafe { content_type.as_str() }.to_string();
    let body = unsafe { body.as_str() }.as_bytes().to_vec();
    *c.resp_status = status;
    *c.short = Some(ShortResponse {
        status,
        content_type: if ctype.is_empty() {
            "text/plain; charset=utf-8".to_string()
        } else {
            ctype
        },
        body,
    });
    1
}

static HOST_API: RixHostApi = RixHostApi {
    abi_version: RIX_PLUGIN_ABI_VERSION,
    log: h_log,
    req_method: h_req_method,
    req_uri: h_req_uri,
    req_header: h_req_header,
    req_set_header: h_req_set_header,
    req_remove_header: h_req_remove_header,
    var: h_var,
    resp_status: h_resp_status,
    resp_set_status: h_resp_set_status,
    resp_header: h_resp_header,
    resp_set_header: h_resp_set_header,
    resp_remove_header: h_resp_remove_header,
    respond: h_respond,
};

/// Silence unused-import warnings for ABI types referenced indirectly.
#[allow(dead_code)]
fn _abi_types(_: *const RixCtx) {}
