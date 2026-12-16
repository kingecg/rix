//! `autossl` module: enables automatic ACME certificate management for a
//! server block.
//!
//! ```nginx
//! load_module modules/librix_mod_autossl.so;
//!
//! server {
//!     listen 443 ssl http2;
//!     server_name example.com;
//!     autossl 30;            # renew every 30 days
//!     root html;
//! }
//! ```
//!
//! The directive has no effect when the server has no `ssl`/`quic` listener.
//! Certificate issuance and renewal are performed by the host; the module only
//! validates the directive and asks the host to manage the certificate.

use rix_plugin_api::{ConfigAction, ConfigCtx, RixModule, LOG_NOTICE, LOG_WARN};

struct AutoSsl;

impl RixModule for AutoSsl {
    fn directives(&self) -> &'static [&'static str] {
        &["autossl"]
    }

    fn on_config(&self, name: &str, args: &[String], cfg: &mut ConfigCtx<'_>) -> ConfigAction {
        if name != "autossl" {
            return ConfigAction::Continue;
        }
        if args.len() != 1 {
            return ConfigAction::Error(format!(
                "autossl expects exactly one argument (renewal period in days), got {}",
                args.len()
            ));
        }
        let days = match args[0].parse::<u32>() {
            Ok(d) if d > 0 => d,
            Ok(_) => {
                return ConfigAction::Error(
                    "autossl renewal period must be greater than zero days".into(),
                )
            }
            Err(_) => {
                return ConfigAction::Error(format!(
                    "autossl expects a number of days, got `{}`",
                    args[0]
                ))
            }
        };
        if days > 365 {
            cfg.log(
                LOG_WARN,
                &format!("autossl {days}: renewal period is longer than a certificate lifetime"),
            );
        }
        if !cfg.server_has_ssl() {
            cfg.log(
                LOG_NOTICE,
                &format!(
                    "autossl {days} ignored for server `{}`: no ssl/quic listener",
                    cfg.server_name()
                ),
            );
            return ConfigAction::Done;
        }
        if !cfg.acme_enable(days) {
            return ConfigAction::Error("host refused to manage an automatic certificate".into());
        }
        cfg.log(
            LOG_NOTICE,
            &format!(
                "autossl {days}: automatic certificate requested for `{}`",
                cfg.server_name()
            ),
        );
        ConfigAction::Done
    }
}

rix_plugin_api::rix_export_plugin! {
    name = "autossl",
    version = "0.1.0",
    module = AutoSsl,
}
