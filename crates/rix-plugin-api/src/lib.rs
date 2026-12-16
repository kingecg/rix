//! RIX third-party module ABI (versioned C ABI) and Rust SDK.
//!
//! A plugin is a `cdylib` exporting a single symbol:
//!
//! ```ignore
//! #[no_mangle]
//! pub unsafe extern "C" fn rix_plugin_entry() -> *const RixPlugin;
//! ```
//!
//! The host passes a `RixHostApi` table during `init`; all request/response
//! mutation goes through it, so no Rust type layouts cross the boundary.

#![deny(unsafe_op_in_unsafe_fn)]

use std::sync::OnceLock;

pub const RIX_PLUGIN_ABI_VERSION: u32 = 1;

pub const LOG_DEBUG: i32 = 0;
pub const LOG_INFO: i32 = 1;
pub const LOG_NOTICE: i32 = 2;
pub const LOG_WARN: i32 = 3;
pub const LOG_ERROR: i32 = 4;

/// `0` = continue processing, `1` = request handled (short-circuit).
pub const RIX_CONTINUE: i32 = 0;
pub const RIX_DONE: i32 = 1;

/// Borrowed string slice. The host owns the memory; it stays valid until the
/// current hook returns. Plugins must not retain the pointer.
///
/// # Safety
/// `RixStr` always points to immutable, host-owned memory for the duration of a
/// hook call, so sharing it across threads is sound (the pointer is never
/// written through by the plugin).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct RixStr {
    pub ptr: *const u8,
    pub len: usize,
}

unsafe impl Send for RixStr {}
unsafe impl Sync for RixStr {}

impl RixStr {
    pub const fn empty() -> Self {
        RixStr {
            ptr: std::ptr::null(),
            len: 0,
        }
    }

    pub const fn from_static(s: &'static str) -> Self {
        RixStr {
            ptr: s.as_ptr(),
            len: s.len(),
        }
    }

    /// # Safety
    /// `ptr`/`len` must describe initialized memory owned by the caller.
    pub unsafe fn as_str<'a>(&self) -> &'a str {
        if self.ptr.is_null() || self.len == 0 {
            return "";
        }
        let bytes = unsafe { std::slice::from_raw_parts(self.ptr, self.len) };
        std::str::from_utf8(bytes).unwrap_or("")
    }
}

/// Opaque per-call request context.
#[repr(C)]
pub struct RixCtx {
    _private: [u8; 0],
}

pub type CtxPtr = *mut RixCtx;

#[repr(C)]
pub struct RixHostApi {
    pub abi_version: u32,
    pub log: unsafe extern "C" fn(level: i32, msg: RixStr),
    pub req_method: unsafe extern "C" fn(ctx: CtxPtr, out: *mut RixStr) -> i32,
    pub req_uri: unsafe extern "C" fn(ctx: CtxPtr, out: *mut RixStr) -> i32,
    pub req_header: unsafe extern "C" fn(ctx: CtxPtr, name: RixStr, out: *mut RixStr) -> i32,
    pub req_set_header: unsafe extern "C" fn(ctx: CtxPtr, name: RixStr, value: RixStr),
    pub req_remove_header: unsafe extern "C" fn(ctx: CtxPtr, name: RixStr),
    pub var: unsafe extern "C" fn(ctx: CtxPtr, name: RixStr, out: *mut RixStr) -> i32,
    pub resp_status: unsafe extern "C" fn(ctx: CtxPtr) -> u16,
    pub resp_set_status: unsafe extern "C" fn(ctx: CtxPtr, status: u16),
    pub resp_header: unsafe extern "C" fn(ctx: CtxPtr, name: RixStr, out: *mut RixStr) -> i32,
    pub resp_set_header: unsafe extern "C" fn(ctx: CtxPtr, name: RixStr, value: RixStr),
    pub resp_remove_header: unsafe extern "C" fn(ctx: CtxPtr, name: RixStr),
    pub respond:
        unsafe extern "C" fn(ctx: CtxPtr, status: u16, content_type: RixStr, body: RixStr) -> i32,
}

#[repr(C)]
pub struct RixPlugin {
    pub abi_version: u32,
    pub name: RixStr,
    pub version: RixStr,
    pub init: Option<unsafe extern "C" fn(host: *const RixHostApi, params: RixStr) -> i32>,
    pub on_request: Option<unsafe extern "C" fn(ctx: CtxPtr) -> i32>,
    pub on_response: Option<unsafe extern "C" fn(ctx: CtxPtr) -> i32>,
    pub shutdown: Option<unsafe extern "C" fn()>,
}

pub type PluginEntry = unsafe extern "C" fn() -> *const RixPlugin;

// ---------------------------------------------------------------------------
// Configuration-time extension point
//
// Kept in a separate host table (and separate optional exports) so the
// request-time ABI above stays source/binary compatible with existing modules.
// ---------------------------------------------------------------------------

/// Host services available while the configuration is being built.
#[repr(C)]
pub struct RixConfigHostApi {
    pub abi_version: u32,
    pub log: unsafe extern "C" fn(level: i32, msg: RixStr),
    /// Primary `server_name` of the server block being configured.
    pub server_name: unsafe extern "C" fn(ctx: CtxPtr, out: *mut RixStr) -> i32,
    /// `1` when the server block has an `ssl`/`quic` listener.
    pub server_has_ssl: unsafe extern "C" fn(ctx: CtxPtr) -> i32,
    /// Ask the host to obtain and keep a certificate for this server.
    /// `days` is the renewal period; returns `0` on success.
    pub acme_enable: unsafe extern "C" fn(ctx: CtxPtr, days: u32) -> i32,
}

/// Optional export: space separated list of directives handled by the module.
pub type DirectivesFn = unsafe extern "C" fn() -> RixStr;

/// Optional export: handle one configuration directive.
///
/// Returns `0` when the directive is not handled, `1` when it was consumed and
/// a negative value on error.
pub type ConfigFn = unsafe extern "C" fn(
    host: *const RixConfigHostApi,
    ctx: CtxPtr,
    name: RixStr,
    args: RixStr,
) -> i32;

// ---------------------------------------------------------------------------
// Rust SDK
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Continue,
    Done,
}

/// Result of handling a configuration directive.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigAction {
    Continue,
    Done,
    Error(String),
}

/// A third-party module. Hooks run on worker threads and must be cheap and
/// non-blocking; use interior mutability for state (e.g. `AtomicU64`).
pub trait RixModule: Send + Sync {
    fn init(&mut self, _params: &[String]) -> Result<(), String> {
        Ok(())
    }
    /// Directives this module handles in `server` context, e.g. `&["autossl"]`.
    fn directives(&self) -> &'static [&'static str] {
        &[]
    }
    /// Handle one of the directives returned by [`RixModule::directives`].
    fn on_config(&self, _name: &str, _args: &[String], _cfg: &mut ConfigCtx<'_>) -> ConfigAction {
        ConfigAction::Continue
    }
    fn on_request(&self, _ctx: &mut PluginCtx<'_>) -> Action {
        Action::Continue
    }
    fn on_response(&self, _ctx: &mut PluginCtx<'_>) -> Action {
        Action::Continue
    }
}

/// Configuration-time context handed to [`RixModule::on_config`].
pub struct ConfigCtx<'a> {
    host: &'a RixConfigHostApi,
    ctx: CtxPtr,
}

impl<'a> ConfigCtx<'a> {
    /// # Safety
    /// `host` must be a valid configuration host table and `ctx` the matching
    /// configuration context for this call.
    pub unsafe fn new(host: &'a RixConfigHostApi, ctx: CtxPtr) -> Self {
        ConfigCtx { host, ctx }
    }

    pub fn server_name(&self) -> &'a str {
        let mut out = RixStr::empty();
        let rc = unsafe { (self.host.server_name)(self.ctx, &mut out) };
        if rc == 1 {
            unsafe { out.as_str() }
        } else {
            ""
        }
    }

    pub fn server_has_ssl(&self) -> bool {
        unsafe { (self.host.server_has_ssl)(self.ctx) == 1 }
    }

    /// Request automatic certificate management for this server.
    pub fn acme_enable(&mut self, days: u32) -> bool {
        unsafe { (self.host.acme_enable)(self.ctx, days) == 0 }
    }

    pub fn log(&self, level: i32, msg: &str) {
        unsafe { (self.host.log)(level, RixStr::from_static_str(msg)) }
    }
}

pub struct PluginCtx<'a> {
    host: &'a RixHostApi,
    ctx: CtxPtr,
}

impl<'a> PluginCtx<'a> {
    /// # Safety
    /// `host` must be a valid host table and `ctx` a live context for this hook.
    pub unsafe fn new(host: &'a RixHostApi, ctx: CtxPtr) -> Self {
        PluginCtx { host, ctx }
    }

    fn read(&self, f: unsafe extern "C" fn(CtxPtr, *mut RixStr) -> i32) -> Option<&'a str> {
        let mut out = RixStr::empty();
        let rc = unsafe { f(self.ctx, &mut out) };
        if rc == 1 {
            Some(unsafe { out.as_str() })
        } else {
            None
        }
    }

    fn read_named(
        &self,
        f: unsafe extern "C" fn(CtxPtr, RixStr, *mut RixStr) -> i32,
        name: &str,
    ) -> Option<&'a str> {
        let mut out = RixStr::empty();
        let rc = unsafe { f(self.ctx, RixStr::from_static_str(name), &mut out) };
        if rc == 1 {
            Some(unsafe { out.as_str() })
        } else {
            None
        }
    }

    pub fn method(&self) -> &'a str {
        self.read(self.host.req_method).unwrap_or("")
    }

    pub fn uri(&self) -> &'a str {
        self.read(self.host.req_uri).unwrap_or("")
    }

    pub fn header(&self, name: &str) -> Option<&'a str> {
        self.read_named(self.host.req_header, name)
    }

    pub fn set_header(&mut self, name: &str, value: &str) {
        unsafe {
            (self.host.req_set_header)(
                self.ctx,
                RixStr::from_static_str(name),
                RixStr::from_static_str(value),
            )
        }
    }

    pub fn remove_header(&mut self, name: &str) {
        unsafe { (self.host.req_remove_header)(self.ctx, RixStr::from_static_str(name)) }
    }

    pub fn var(&self, name: &str) -> Option<&'a str> {
        self.read_named(self.host.var, name)
    }

    pub fn status(&self) -> u16 {
        unsafe { (self.host.resp_status)(self.ctx) }
    }

    pub fn set_status(&mut self, status: u16) {
        unsafe { (self.host.resp_set_status)(self.ctx, status) }
    }

    pub fn response_header(&self, name: &str) -> Option<&'a str> {
        self.read_named(self.host.resp_header, name)
    }

    pub fn set_response_header(&mut self, name: &str, value: &str) {
        unsafe {
            (self.host.resp_set_header)(
                self.ctx,
                RixStr::from_static_str(name),
                RixStr::from_static_str(value),
            )
        }
    }

    pub fn remove_response_header(&mut self, name: &str) {
        unsafe { (self.host.resp_remove_header)(self.ctx, RixStr::from_static_str(name)) }
    }

    /// Short-circuit the request with a complete response.
    pub fn respond(&mut self, status: u16, content_type: &str, body: &str) {
        unsafe {
            (self.host.respond)(
                self.ctx,
                status,
                RixStr::from_static_str(content_type),
                RixStr::from_static_str(body),
            );
        }
    }

    pub fn log(&self, level: i32, msg: &str) {
        unsafe { (self.host.log)(level, RixStr::from_static_str(msg)) }
    }

    /// Raw host table for advanced use.
    pub fn host(&self) -> &'a RixHostApi {
        self.host
    }

    pub fn raw_ctx(&self) -> CtxPtr {
        self.ctx
    }
}

impl RixStr {
    /// Borrow an `&str` for the duration of a host call.
    pub fn from_static_str(s: &str) -> Self {
        RixStr {
            ptr: s.as_ptr(),
            len: s.len(),
        }
    }
}

pub struct SharedPlugin {
    host: OnceLock<&'static RixHostApi>,
    module: OnceLock<Box<dyn RixModule>>,
}

impl SharedPlugin {
    pub const fn new() -> Self {
        SharedPlugin {
            host: OnceLock::new(),
            module: OnceLock::new(),
        }
    }

    pub fn set_host(&self, host: &'static RixHostApi) {
        let _ = self.host.set(host);
    }

    pub fn set_module(&self, module: Box<dyn RixModule>) {
        let _ = self.module.set(module);
    }

    pub fn module(&self) -> Option<&dyn RixModule> {
        self.module.get().map(|b| b.as_ref())
    }

    pub fn host(&self) -> Option<&'static RixHostApi> {
        self.host.get().copied()
    }
}

impl Default for SharedPlugin {
    fn default() -> Self {
        Self::new()
    }
}

/// Declare the plugin entry point.
///
/// ```ignore
/// rix_export_plugin! {
///     name = "hello",
///     version = "0.1.0",
///     module = HelloModule,
/// }
/// ```
#[macro_export]
macro_rules! rix_export_plugin {
    (name = $name:literal, version = $version:literal, module = $ctor:expr $(,)?) => {
        static RIX_PLUGIN_STATE: $crate::SharedPlugin = $crate::SharedPlugin::new();
        static RIX_PLUGIN_DESC: $crate::RixPlugin = $crate::RixPlugin {
            abi_version: $crate::RIX_PLUGIN_ABI_VERSION,
            name: $crate::RixStr::from_static($name),
            version: $crate::RixStr::from_static($version),
            init: Some(rix_plugin_init),
            on_request: Some(rix_plugin_on_request),
            on_response: Some(rix_plugin_on_response),
            shutdown: None,
        };

        unsafe extern "C" fn rix_plugin_init(
            host: *const $crate::RixHostApi,
            params: $crate::RixStr,
        ) -> i32 {
            let Some(host) = host.as_ref() else { return 1 };
            if host.abi_version != $crate::RIX_PLUGIN_ABI_VERSION {
                return 2;
            }
            let raw = params.as_str().to_string();
            let args: Vec<String> = raw.split_whitespace().map(|s| s.to_string()).collect();
            let mut module: Box<dyn $crate::RixModule> = Box::new($ctor);
            if module.init(&args).is_err() {
                return 3;
            }
            RIX_PLUGIN_STATE.set_host(host);
            RIX_PLUGIN_STATE.set_module(module);
            0
        }

        unsafe extern "C" fn rix_plugin_on_request(ctx: $crate::CtxPtr) -> i32 {
            let (Some(host), Some(module)) = (RIX_PLUGIN_STATE.host(), RIX_PLUGIN_STATE.module())
            else {
                return 0;
            };
            let result = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                let mut c = unsafe { $crate::PluginCtx::new(host, ctx) };
                match module.on_request(&mut c) {
                    $crate::Action::Done => 1,
                    $crate::Action::Continue => 0,
                }
            }));
            result.unwrap_or(0)
        }

        unsafe extern "C" fn rix_plugin_on_response(ctx: $crate::CtxPtr) -> i32 {
            let (Some(host), Some(module)) = (RIX_PLUGIN_STATE.host(), RIX_PLUGIN_STATE.module())
            else {
                return 0;
            };
            let result = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                let mut c = unsafe { $crate::PluginCtx::new(host, ctx) };
                match module.on_response(&mut c) {
                    $crate::Action::Done => 1,
                    $crate::Action::Continue => 0,
                }
            }));
            result.unwrap_or(0)
        }

        #[no_mangle]
        pub unsafe extern "C" fn rix_plugin_entry() -> *const $crate::RixPlugin {
            &RIX_PLUGIN_DESC
        }

        static RIX_PLUGIN_DIRECTIVE_LIST: ::std::sync::OnceLock<::std::ffi::CString> =
            ::std::sync::OnceLock::new();

        unsafe extern "C" fn rix_plugin_directives_impl() -> $crate::RixStr {
            let text = {
                let module: ::std::boxed::Box<dyn $crate::RixModule> =
                    ::std::boxed::Box::new($ctor);
                module.directives().join(" ")
            };
            let c = RIX_PLUGIN_DIRECTIVE_LIST
                .get_or_init(|| ::std::ffi::CString::new(text).unwrap_or_default());
            $crate::RixStr {
                ptr: c.as_ptr() as *const u8,
                len: c.as_bytes().len(),
            }
        }

        /// Optional ABI export: directives handled by this module.
        #[no_mangle]
        pub unsafe extern "C" fn rix_plugin_directives() -> $crate::RixStr {
            unsafe { rix_plugin_directives_impl() }
        }

        unsafe extern "C" fn rix_plugin_config_impl(
            host: *const $crate::RixConfigHostApi,
            ctx: $crate::CtxPtr,
            name: $crate::RixStr,
            args: $crate::RixStr,
        ) -> i32 {
            let (Some(host), Some(module)) = (host.as_ref(), RIX_PLUGIN_STATE.module()) else {
                return -1;
            };
            let name = name.as_str().to_string();
            let parsed: ::std::vec::Vec<::std::string::String> = args
                .as_str()
                .split_whitespace()
                .map(|s| s.to_string())
                .collect();
            let result = ::std::panic::catch_unwind(::std::panic::AssertUnwindSafe(|| {
                let mut cfg = unsafe { $crate::ConfigCtx::new(host, ctx) };
                match module.on_config(&name, &parsed, &mut cfg) {
                    $crate::ConfigAction::Continue => 0,
                    $crate::ConfigAction::Done => 1,
                    $crate::ConfigAction::Error(msg) => {
                        cfg.log($crate::LOG_ERROR, &msg);
                        -2
                    }
                }
            }));
            result.unwrap_or(-2)
        }

        /// Optional ABI export: handle one configuration directive.
        #[no_mangle]
        pub unsafe extern "C" fn rix_plugin_config(
            host: *const $crate::RixConfigHostApi,
            ctx: $crate::CtxPtr,
            name: $crate::RixStr,
            args: $crate::RixStr,
        ) -> i32 {
            unsafe { rix_plugin_config_impl(host, ctx, name, args) }
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_str_roundtrip() {
        let s = RixStr::from_static("hello");
        assert_eq!(unsafe { s.as_str() }, "hello");
        assert_eq!(unsafe { RixStr::empty().as_str() }, "");
    }
}
