//! RIX core: nginx-compatible configuration parsing, typed model, variables and
//! HTTP utilities shared by the runtime.

#![forbid(unsafe_code)]

pub mod config;
pub mod cookie;
pub mod datetime;
pub mod http_util;
pub mod logfmt;
pub mod path;
pub mod rewrite;
pub mod units;
pub mod vars;

pub use config::model::*;
pub use config::{
    load_config, load_config_with, load_config_with_plugins, Config, ConfigError, ConfigWarning,
};
pub use logfmt::{LogFormat, Segment};
pub use vars::{expand, VarSource};
