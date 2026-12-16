//! RIX runtime library: HTTP/1.1, HTTP/2, HTTP/3, reverse proxy, load
//! balancing, security filters and layer-4 proxying.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod http;
pub mod http3;
pub mod lb;
pub mod listen;
pub mod plugin;
pub mod router;
pub mod runtime;
pub mod security;
pub mod stream;
pub mod tls;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use arc_swap::ArcSwap;
use rix_core::config::Config;
use rix_log::ErrorLog;

use crate::plugin::PluginRegistry;
use crate::runtime::HttpRuntime;

pub struct ReloadCtx {
    pub source: PathBuf,
    pub prefix: PathBuf,
    pub error_log: Arc<ErrorLog>,
}

/// Build a full HTTP runtime snapshot from a configuration file.
pub fn build_http_from_config(
    config: &Config,
    error_log: &Arc<ErrorLog>,
) -> anyhow::Result<Arc<HttpRuntime>> {
    let http = config
        .http
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("configuration has no `http` block"))?;
    let plugins = PluginRegistry::load(&config.main.load_modules, &http.plugins, error_log)?;
    runtime::build_http_runtime(Arc::new(http.clone()), plugins, Arc::clone(error_log))
}

/// Run the server until a termination signal arrives.
pub async fn run(config: Config) -> anyhow::Result<()> {
    tls::init_crypto();
    let error_log = ErrorLog::new(&config.main.error_log)?;
    for w in &config.warnings {
        error_log.warn(&format!("{w}"));
    }
    let prefix = config.prefix.clone();
    let source = config.source.clone();
    if let Some(pid) = &config.main.pid {
        if let Some(parent) = pid.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        std::fs::write(pid, std::process::id().to_string())?;
    }

    let http_rt = match &config.http {
        Some(_) => Some(build_http_from_config(&config, &error_log)?),
        None => None,
    };
    let shared: Option<Arc<ArcSwap<HttpRuntime>>> = http_rt
        .as_ref()
        .map(|rt| Arc::new(ArcSwap::from(Arc::clone(rt))));

    if let (Some(shared), Some(initial)) = (&shared, &http_rt) {
        let handles = listen::start(Arc::clone(shared), Arc::clone(initial)).await?;
        error_log.info(&format!("rix started with {} listener(s)", handles.len()));
    }

    if let Some(sc) = &config.stream {
        let rt = stream::build(sc)?;
        let _ = stream::run(rt).await?;
        error_log.info("stream listeners started");
    }

    if shared.is_none() && config.stream.is_none() {
        anyhow::bail!("nothing to serve: no http or stream block");
    }

    wait_for_signals(
        &shared,
        &ReloadCtx {
            source,
            prefix,
            error_log: Arc::clone(&error_log),
        },
        config.main.worker_shutdown_timeout,
    )
    .await;

    if let Some(pid) = &config.main.pid {
        let _ = std::fs::remove_file(pid);
    }
    error_log.info("rix stopped");
    Ok(())
}

async fn wait_for_signals(
    shared: &Option<Arc<ArcSwap<HttpRuntime>>>,
    ctx: &ReloadCtx,
    shutdown_timeout: Duration,
) {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut hup = match signal(SignalKind::hangup()) {
            Ok(s) => s,
            Err(e) => {
                ctx.error_log
                    .error(&format!("cannot install SIGHUP handler: {e}"));
                return;
            }
        };
        let mut usr1 = signal(SignalKind::user_defined1()).ok();
        let mut quit = signal(SignalKind::quit()).ok();
        let mut term = signal(SignalKind::terminate()).ok();
        loop {
            tokio::select! {
                _ = hup.recv() => {
                    match reload(ctx) {
                        Ok(rt) => {
                            if let Some(shared) = shared {
                                shared.store(rt);
                                ctx.error_log.info("configuration reloaded");
                            } else {
                                ctx.error_log
                                    .warn("SIGHUP ignored: no http configuration loaded");
                            }
                        }
                        Err(e) => ctx
                            .error_log
                            .error(&format!("configuration reload failed, keeping old: {e}")),
                    }
                }
                _ = async {
                    match usr1.as_mut() {
                        Some(s) => { s.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    if let Some(shared) = shared {
                        let rt = shared.load_full();
                        for l in &rt.loggers {
                            l.reopen_all();
                        }
                        ctx.error_log.info("log files reopened");
                    }
                }
                _ = async {
                    match quit.as_mut() {
                        Some(s) => { s.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => { ctx.error_log.info("SIGQUIT received, shutting down"); break; }
                _ = async {
                    match term.as_mut() {
                        Some(s) => { s.recv().await; }
                        None => std::future::pending::<()>().await,
                    }
                } => { ctx.error_log.info("SIGTERM received, shutting down"); break; }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        let _ = shared;
        let _ = ctx;
    }
    tokio::time::sleep(shutdown_timeout.min(Duration::from_secs(30))).await;
}

fn reload(ctx: &ReloadCtx) -> anyhow::Result<Arc<HttpRuntime>> {
    let config = rix_core::load_config(&ctx.source, &ctx.prefix)?;
    for w in &config.warnings {
        ctx.error_log.warn(&format!("{w}"));
    }
    build_http_from_config(&config, &ctx.error_log)
}

/// Parse and validate a configuration without binding sockets.
pub fn check(config: &Config) -> Vec<String> {
    let mut errors = Vec::new();
    if let Some(http) = &config.http {
        errors.extend(runtime::validate(http));
        for srv in &http.servers {
            for l in &srv.listens {
                if l.quic && srv.ssl.is_none() {
                    errors.push(format!(
                        "server `{}`: quic listener requires TLS certificates",
                        srv.display_name
                    ));
                }
            }
        }
    }
    errors.extend(check_plugins(config));
    errors
}

/// Load `load_module` libraries so `rix -t` catches missing files, ABI
/// mismatches and failing `init` hooks before the server starts.
fn check_plugins(config: &Config) -> Vec<String> {
    if config.main.load_modules.is_empty() {
        return Vec::new();
    }
    let empty: Vec<rix_core::config::ModuleParams> = Vec::new();
    let params = config
        .http
        .as_ref()
        .map(|h| h.plugins.as_slice())
        .unwrap_or(&empty);
    let log = ErrorLog::stderr(rix_core::config::LogLevel::Error);
    match PluginRegistry::load(&config.main.load_modules, params, &log) {
        Ok(_) => Vec::new(),
        Err(e) => vec![format!("plugin: {e}")],
    }
}

/// Helper used by the CLI to resolve a relative path against the prefix.
pub fn resolve_path(prefix: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        prefix.join(p)
    }
}
