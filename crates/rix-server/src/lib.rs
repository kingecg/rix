//! RIX runtime library: HTTP/1.1, HTTP/2, HTTP/3, reverse proxy, load
//! balancing, security filters and layer-4 proxying.

#![deny(unsafe_op_in_unsafe_fn)]

pub mod acme;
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
    pub extra: Vec<String>,
    pub error_log: Arc<ErrorLog>,
}

/// Load a configuration, letting plugin-provided directives survive parsing.
///
/// A first pass discovers `load_module`, the modules report their directive
/// names, and the configuration is parsed again with those names known.
pub fn load_config_for_run(path: &Path, prefix: &Path, extra: &[String]) -> anyhow::Result<Config> {
    let first = rix_core::load_config_with(path, prefix, extra)?;
    let names = plugin::probe_directives(&first.main.load_modules)?;
    if names.is_empty() {
        return Ok(first);
    }
    Ok(rix_core::load_config_with_plugins(
        path, prefix, extra, &names,
    )?)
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
    runtime::build_http_runtime(
        Arc::new(http.clone()),
        plugins,
        Arc::clone(error_log),
        &config.prefix,
    )
}

/// Run the server until a termination signal arrives.
pub async fn run(config: Config, extra: Vec<String>) -> anyhow::Result<()> {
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
        for srv in &initial.servers {
            if let Some(acme) = &srv.acme {
                acme::spawn_once(Arc::clone(acme));
            }
        }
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
            extra,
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
    let config = load_config_for_run(&ctx.source, &ctx.prefix, &ctx.extra)?;
    for w in &config.warnings {
        ctx.error_log.warn(&format!("{w}"));
    }
    let rt = build_http_from_config(&config, &ctx.error_log)?;
    for srv in &rt.servers {
        if let Some(acme) = &srv.acme {
            acme::spawn_once(Arc::clone(acme));
        }
    }
    Ok(rt)
}

/// Parse and validate a configuration without binding sockets.
pub fn check(config: &Config) -> Vec<String> {
    let mut errors = Vec::new();
    let registry = match load_plugins_for_check(config) {
        Ok(r) => r,
        Err(e) => {
            errors.push(format!("plugin: {e}"));
            None
        }
    };
    if let Some(http) = &config.http {
        errors.extend(runtime::validate(http));
        for srv in &http.servers {
            let has_tls = srv.listens.iter().any(|l| l.ssl || l.quic);
            let outcome = registry.as_ref().map(|r| r.on_config(srv));
            let mut plugin_failed = false;
            if let Some(outcome) = &outcome {
                plugin_failed = !outcome.errors.is_empty();
                errors.extend(outcome.errors.iter().cloned());
            }
            let acme_days = outcome.and_then(|o| o.acme_days);
            if has_tls && srv.ssl.is_none() && !plugin_failed {
                match acme_days {
                    Some(_) => {
                        let has_exact = srv.names.iter().any(|n| {
                            matches!(n, rix_core::config::ServerName::Exact(s) if !s.is_empty())
                        });
                        if !has_exact {
                            errors.push(format!(
                                "server `{}`: automatic certificate requires an exact server_name",
                                srv.display_name
                            ));
                        }
                    }
                    None => errors.push(format!(
                        "server `{}`: ssl listener requires ssl_certificate and ssl_certificate_key",
                        srv.display_name
                    )),
                }
            }
        }
    }
    errors
}

fn load_plugins_for_check(config: &Config) -> anyhow::Result<Option<Arc<PluginRegistry>>> {
    if config.main.load_modules.is_empty() {
        return Ok(None);
    }
    let empty: Vec<rix_core::config::ModuleParams> = Vec::new();
    let params = config
        .http
        .as_ref()
        .map(|h| h.plugins.as_slice())
        .unwrap_or(&empty);
    let log = ErrorLog::stderr(rix_core::config::LogLevel::Error);
    Ok(Some(PluginRegistry::load(
        &config.main.load_modules,
        params,
        &log,
    )?))
}

/// Helper used by the CLI to resolve a relative path against the prefix.
pub fn resolve_path(prefix: &Path, p: &Path) -> PathBuf {
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        prefix.join(p)
    }
}
