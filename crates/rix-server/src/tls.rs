//! TLS: certificate loading, SNI resolution, ALPN selection, QUIC config.

use std::sync::Arc;

use arc_swap::ArcSwapOption;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::ServerConfig;
use tokio_rustls::TlsAcceptor;

use rix_core::config::ServerName;

use crate::router::ServerRuntime;

/// A live certificate. Modules may replace the contents at runtime (ACME
/// renewal) without rebuilding the listener.
pub type CertSlot = Arc<ArcSwapOption<CertifiedKey>>;

/// Install the process-wide crypto provider (idempotent).
#[allow(deprecated)]
pub fn init_crypto() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn load_certs(path: &std::path::Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let data = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("cannot read certificate {}: {e}", path.display()))?;
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(data));
    let certs: Vec<_> = rustls_pemfile::certs(&mut reader)
        .filter_map(|c| c.ok())
        .collect();
    if certs.is_empty() {
        anyhow::bail!("no certificates found in {}", path.display());
    }
    Ok(certs)
}

fn load_key(path: &std::path::Path) -> anyhow::Result<PrivateKeyDer<'static>> {
    let data = std::fs::read(path)
        .map_err(|e| anyhow::anyhow!("cannot read private key {}: {e}", path.display()))?;
    let mut reader = std::io::BufReader::new(std::io::Cursor::new(data));
    rustls_pemfile::private_key(&mut reader)
        .map_err(|e| anyhow::anyhow!("invalid private key {}: {e}", path.display()))?
        .ok_or_else(|| anyhow::anyhow!("no private key found in {}", path.display()))
}

enum Matcher {
    Exact(String),
    Wildcard(String),
    Regex(regex::Regex),
}

struct SniResolver {
    entries: Vec<(Matcher, CertSlot)>,
    default: Option<CertSlot>,
}

impl std::fmt::Debug for SniResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SniResolver")
            .field("entries", &self.entries.len())
            .finish()
    }
}

impl ResolvesServerCert for SniResolver {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if let Some(name) = hello.server_name() {
            let name = name.to_ascii_lowercase();
            for (m, slot) in &self.entries {
                let hit = match m {
                    Matcher::Exact(s) => *s == name,
                    Matcher::Wildcard(suffix) => {
                        name.ends_with(suffix.as_str()) && name.len() > suffix.len()
                    }
                    Matcher::Regex(re) => re.is_match(&name),
                };
                if hit {
                    if let Some(ck) = slot.load_full() {
                        return Some(ck);
                    }
                }
            }
        }
        self.default.as_ref().and_then(|s| s.load_full())
    }
}

pub fn static_slot(ck: CertifiedKey) -> CertSlot {
    Arc::new(ArcSwapOption::from(Some(Arc::new(ck))))
}

/// Protocol versions are negotiated per listener, before SNI-based certificate
/// selection, so a shared listener uses its default server's `ssl_protocols`.
fn select_protocols(candidates: &[Arc<ServerRuntime>]) -> Vec<String> {
    candidates
        .iter()
        .find(|s| s.conf.listens.iter().any(|l| l.default_server))
        .or_else(|| candidates.first())
        .map(|s| s.conf.ssl_protocols.clone())
        .filter(|p| !p.is_empty())
        .unwrap_or_else(|| vec!["TLSv1.2".to_string(), "TLSv1.3".to_string()])
}

fn to_versions(names: &[String]) -> anyhow::Result<Vec<&'static rustls::SupportedProtocolVersion>> {
    let mut out = Vec::new();
    for n in names {
        match n.as_str() {
            "TLSv1.2" => out.push(&rustls::version::TLS12),
            "TLSv1.3" => out.push(&rustls::version::TLS13),
            // Accepted for nginx compatibility; rustls has no legacy protocols.
            "TLSv1" | "TLSv1.1" => {}
            other => anyhow::bail!("unsupported ssl_protocols value `{other}`"),
        }
    }
    if out.is_empty() {
        anyhow::bail!(
            "ssl_protocols leaves no usable TLS version (rustls supports TLSv1.2 and TLSv1.3)"
        );
    }
    Ok(out)
}

/// Build a rustls `ServerConfig` for a listener, resolving certificates by SNI.
#[allow(deprecated)]
pub fn build_server_config(
    candidates: &[Arc<ServerRuntime>],
    alpn: &[&[u8]],
) -> anyhow::Result<Arc<ServerConfig>> {
    let protocols = select_protocols(candidates);
    if candidates
        .iter()
        .any(|s| s.conf.listens.iter().any(|l| l.quic))
        && !protocols.iter().any(|p| p == "TLSv1.3")
    {
        anyhow::bail!("quic listener requires TLSv1.3 in ssl_protocols");
    }
    let versions = to_versions(&protocols)?;
    let mut entries = Vec::new();
    let mut default: Option<CertSlot> = None;
    let mut default_is_explicit = false;
    for srv in candidates {
        let slot = if let Some(acme) = &srv.acme {
            Arc::clone(&acme.slot)
        } else if let Some(ssl) = &srv.conf.ssl {
            let certs = load_certs(&ssl.cert)?;
            let key = load_key(&ssl.key)?;
            let signing = rustls::crypto::ring::sign::any_supported_type(&key)
                .map_err(|e| anyhow::anyhow!("unsupported private key: {e}"))?;
            static_slot(CertifiedKey::new(certs, signing))
        } else {
            anyhow::bail!(
                "server `{}`: ssl listener requires a certificate",
                srv.conf.display_name
            );
        };
        if default.is_none() {
            default = Some(Arc::clone(&slot));
        }
        let is_default_listener = srv.conf.listens.iter().any(|l| l.default_server);
        if is_default_listener && !default_is_explicit {
            default = Some(Arc::clone(&slot));
            default_is_explicit = true;
        }
        for name in &srv.conf.names {
            let m = match name {
                ServerName::Exact(n) if !n.is_empty() => Matcher::Exact(n.clone()),
                ServerName::LeadingWildcard(suffix) => Matcher::Wildcard(suffix.clone()),
                ServerName::TrailingWildcard(prefix) => Matcher::Regex(regex::Regex::new(
                    &format!("^{}.*$", regex::escape(prefix)),
                )?),
                ServerName::Regex(re) => Matcher::Regex(re.clone()),
                _ => continue,
            };
            entries.push((m, Arc::clone(&slot)));
        }
    }
    if default.is_none() {
        anyhow::bail!("no TLS certificate configured for listener");
    }
    let resolver = Arc::new(SniResolver { entries, default });
    let mut cfg =
        ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(&versions)?
            .with_no_client_auth()
            .with_cert_resolver(resolver);
    cfg.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    Ok(Arc::new(cfg))
}

pub fn acceptor(config: Arc<ServerConfig>) -> TlsAcceptor {
    TlsAcceptor::from(config)
}

/// QUIC server config wrapping the same rustls SNI resolver.
pub fn build_quic_config(config: Arc<ServerConfig>) -> anyhow::Result<quinn::ServerConfig> {
    let quic = quinn::crypto::rustls::QuicServerConfig::try_from(config)
        .map_err(|e| anyhow::anyhow!("QUIC TLS config: {e}"))?;
    let mut server = quinn::ServerConfig::with_crypto(Arc::new(quic));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(
        std::time::Duration::from_secs(30)
            .try_into()
            .unwrap_or_default(),
    ));
    server.transport_config(Arc::new(transport));
    Ok(server)
}
