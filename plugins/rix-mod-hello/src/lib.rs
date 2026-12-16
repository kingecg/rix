//! Example third-party RIX module, built as a dynamic library.
//!
//! Configuration:
//! ```nginx
//! load_module /path/to/librix_mod_hello.so;
//! http {
//!     rix_module hello greeting=hi;
//! }
//! ```
//!
//! Behaviour:
//! * injects `X-Rix-Module: hello` into the upstream request;
//! * answers `/hello` directly with a greeting;
//! * adds `X-Rix-Hello: 1` to every response.

use rix_plugin_api::{Action, PluginCtx, RixModule};

pub struct HelloModule {
    greeting: String,
    enabled: bool,
}

impl HelloModule {
    pub fn new() -> Self {
        HelloModule {
            greeting: "hello".to_string(),
            enabled: true,
        }
    }
}

impl Default for HelloModule {
    fn default() -> Self {
        Self::new()
    }
}

impl RixModule for HelloModule {
    fn init(&mut self, params: &[String]) -> Result<(), String> {
        for p in params {
            if let Some(g) = p.strip_prefix("greeting=") {
                self.greeting = g.to_string();
            } else if p == "off" {
                self.enabled = false;
            }
        }
        Ok(())
    }

    fn on_request(&self, ctx: &mut PluginCtx<'_>) -> Action {
        if !self.enabled {
            return Action::Continue;
        }
        ctx.set_header("x-rix-module", "hello");
        if ctx.uri().starts_with("/hello") {
            let name = ctx
                .var("arg_name")
                .filter(|v| !v.is_empty())
                .unwrap_or("world");
            let body = format!("{} {name}\n", self.greeting);
            ctx.respond(200, "text/plain; charset=utf-8", &body);
            return Action::Done;
        }
        Action::Continue
    }

    fn on_response(&self, ctx: &mut PluginCtx<'_>) -> Action {
        if self.enabled {
            ctx.set_response_header("X-Rix-Hello", "1");
        }
        Action::Continue
    }
}

rix_plugin_api::rix_export_plugin! {
    name = "hello",
    version = "0.1.0",
    module = HelloModule::new(),
}
