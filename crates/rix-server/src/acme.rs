//! ACME (RFC 8555) certificate provisioning, renewal scheduling and HTTP-01
//! challenge responses.
//!
//! Certificates are stored under `<prefix>/acme/<server-id>/` as `cert.pem`
//! and `key.pem`; the ACME account credentials live in `account.json`.
//!
//! Until a real certificate is available a self-signed placeholder keeps the
//! TLS listener usable; the live [`CertifiedKey`] is swapped in later through
//! an `ArcSwapOption`, so no listener restart is required.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use arc_swap::ArcSwapOption;
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, ChallengeType, Identifier, NewAccount,
    NewOrder, OrderStatus, RetryPolicy,
};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::sign::CertifiedKey;

use rix_log::ErrorLog;

pub const DEFAULT_DIRECTORY: &str = "https://acme-v02.api.letsencrypt.org/directory";
pub const CHALLENGE_PREFIX: &str = "/.well-known/acme-challenge/";

const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(300);
const MIN_WAIT: Duration = Duration::from_secs(30);

/// Everything the background renewal task needs for one server block.
pub struct AcmeRuntime {
    pub server_id: usize,
    pub domains: Vec<String>,
    pub days: u32,
    pub directory: String,
    pub email: Option<String>,
    pub slot: Arc<ArcSwapOption<CertifiedKey>>,
    pub storage: PathBuf,
    pub log: Arc<ErrorLog>,
}

/// Process-wide challenge map shared by the ACME task and the HTTP handler.
pub struct AcmeState {
    challenges: Mutex<HashMap<String, String>>,
    slots: Mutex<HashMap<usize, Arc<ArcSwapOption<CertifiedKey>>>>,
    started: Mutex<HashMap<usize, (String, u32)>>,
}

static STATE: OnceLock<Arc<AcmeState>> = OnceLock::new();

pub fn state() -> &'static Arc<AcmeState> {
    STATE.get_or_init(|| {
        Arc::new(AcmeState {
            challenges: Mutex::new(HashMap::new()),
            slots: Mutex::new(HashMap::new()),
            started: Mutex::new(HashMap::new()),
        })
    })
}

impl AcmeState {
    /// Live certificate slot for a server, reused across reloads so an
    /// already-issued certificate survives a configuration reload.
    pub fn slot_for(&self, server_id: usize) -> Arc<ArcSwapOption<CertifiedKey>> {
        let mut slots = self
            .slots
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Arc::clone(
            slots
                .entry(server_id)
                .or_insert_with(|| Arc::new(ArcSwapOption::empty())),
        )
    }

    fn set_challenge(&self, token: &str, key_authorization: &str) {
        let mut map = self
            .challenges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.insert(token.to_string(), key_authorization.to_string());
    }

    fn clear_challenge(&self, token: &str) {
        let mut map = self
            .challenges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(token);
    }

    fn lookup(&self, token: &str) -> Option<String> {
        let map = self
            .challenges
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.get(token).cloned()
    }
}

/// Register a pending token for tests in other modules of this crate.
#[cfg(test)]
pub(crate) fn set_test_challenge(token: &str, key_authorization: &str) {
    state().set_challenge(token, key_authorization);
}

/// Remove a token registered by [`set_test_challenge`].
#[cfg(test)]
pub(crate) fn clear_test_challenge(token: &str) {
    state().clear_challenge(token);
}

/// Answer an HTTP-01 validation request, if the token is currently pending.
pub fn challenge_response(path: &str) -> Option<String> {
    let token = path.strip_prefix(CHALLENGE_PREFIX)?;
    if token.is_empty() || token.contains('/') {
        return None;
    }
    state().lookup(token)
}

/// Build the runtime handle for a server block and install a certificate:
/// the stored one when present, otherwise a self-signed placeholder.
pub fn runtime_for(
    server_id: usize,
    domains: Vec<String>,
    days: u32,
    prefix: &Path,
    log: &Arc<ErrorLog>,
) -> Arc<AcmeRuntime> {
    let directory = std::env::var("RIX_ACME_DIRECTORY")
        .ok()
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| DEFAULT_DIRECTORY.to_string());
    let email = std::env::var("RIX_ACME_EMAIL")
        .ok()
        .filter(|v| !v.is_empty());
    let rt = Arc::new(AcmeRuntime {
        server_id,
        domains,
        days: days.max(1),
        directory,
        email,
        slot: state().slot_for(server_id),
        storage: prefix.join("acme").join(server_id.to_string()),
        log: Arc::clone(log),
    });
    install_initial(&rt);
    rt
}

/// Make sure the slot holds something usable before the listener starts.
fn install_initial(rt: &AcmeRuntime) {
    if rt.slot.load().is_some() {
        return;
    }
    let loaded = load_stored(&rt.storage).and_then(|(cert, key)| {
        certified_from_pem(&cert, &key)
            .map_err(|e| anyhow::anyhow!("{}: {e}", rt.storage.display()))
    });
    let ck = match loaded {
        Ok(ck) => ck,
        Err(e) => {
            rt.log.warn(&format!(
                "no usable certificate for `{}` yet: {e}; using a self-signed placeholder",
                rt.domains.join(",")
            ));
            match self_signed(&rt.domains) {
                Ok(ck) => ck,
                Err(e) => {
                    rt.log.error(&format!(
                        "cannot generate a placeholder certificate for `{}`: {e}",
                        rt.domains.join(",")
                    ));
                    return;
                }
            }
        }
    };
    rt.slot.store(Some(Arc::new(ck)));
}

/// Start the renewal loop once per server; reloads only warn when the period
/// or domain set changed, because listeners (and their TLS slots) are built at
/// startup.
pub fn spawn_once(rt: Arc<AcmeRuntime>) {
    let key = (rt.domains.join(","), rt.days);
    {
        let mut started = state()
            .started
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match started.get(&rt.server_id) {
            Some(existing) if *existing == key => return,
            Some(_) => rt.log.warn(&format!(
                "server `{}`: automatic certificate settings changed; restart rix to apply",
                rt.domains.join(",")
            )),
            None => {}
        }
        started.insert(rt.server_id, key);
    }
    spawn(rt);
}

/// Start the renewal loop for one server. Does nothing at `rix -t` time.
pub fn spawn(rt: Arc<AcmeRuntime>) {
    tokio::spawn(async move {
        loop {
            if should_renew(&rt) {
                match issue(&rt).await {
                    Ok(()) => {
                        rt.log.info(&format!(
                            "certificate for `{}` issued, next renewal in {} day(s)",
                            rt.domains.join(","),
                            rt.days
                        ));
                        sleep_until_next(&rt).await;
                        continue;
                    }
                    Err(e) => {
                        rt.log.error(&format!(
                            "ACME issuance for `{}` failed: {e}; retrying in {}s",
                            rt.domains.join(","),
                            RETRY_AFTER_FAILURE.as_secs()
                        ));
                        tokio::time::sleep(RETRY_AFTER_FAILURE).await;
                        continue;
                    }
                }
            }
            sleep_until_next(&rt).await;
        }
    });
}

fn should_renew(rt: &AcmeRuntime) -> bool {
    let Ok(modified) = std::fs::metadata(rt.storage.join("cert.pem")).and_then(|m| m.modified())
    else {
        return true;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age >= Duration::from_secs(u64::from(rt.days) * 86_400),
        Err(_) => true,
    }
}

async fn sleep_until_next(rt: &AcmeRuntime) {
    let wait = std::fs::metadata(rt.storage.join("cert.pem"))
        .and_then(|m| m.modified())
        .ok()
        .map(|t| t + Duration::from_secs(u64::from(rt.days) * 86_400))
        .and_then(|due| due.duration_since(SystemTime::now()).ok())
        .unwrap_or(MIN_WAIT);
    tokio::time::sleep(wait.max(MIN_WAIT)).await;
}

async fn issue(rt: &AcmeRuntime) -> anyhow::Result<()> {
    // HTTP-01 tokens must stay served until the CA has fetched them, i.e. until
    // the order reports ready; only then are they removed.
    let mut pending: Vec<String> = Vec::new();
    let result = issue_order(rt, &mut pending).await;
    for token in &pending {
        state().clear_challenge(token);
    }
    result
}

async fn issue_order(rt: &AcmeRuntime, pending: &mut Vec<String>) -> anyhow::Result<()> {
    let account = login(rt).await?;
    let identifiers: Vec<Identifier> = rt
        .domains
        .iter()
        .filter(|d| !d.is_empty())
        .cloned()
        .map(Identifier::Dns)
        .collect();
    if identifiers.is_empty() {
        anyhow::bail!("no usable domain name in server_name");
    }
    let mut order = account
        .new_order(&NewOrder::new(identifiers.as_slice()))
        .await?;

    let mut authorizations = order.authorizations();
    while let Some(result) = authorizations.next().await {
        let mut authz = result?;
        match authz.status {
            AuthorizationStatus::Valid => continue,
            AuthorizationStatus::Pending => {}
            other => anyhow::bail!("authorization is {other:?}"),
        }
        let mut challenge = authz
            .challenge(ChallengeType::Http01)
            .ok_or_else(|| anyhow::anyhow!("authorization offers no http-01 challenge"))?;
        let token = challenge.token.clone();
        let key_authorization = challenge.key_authorization().as_str().to_string();
        state().set_challenge(&token, &key_authorization);
        pending.push(token);
        challenge.set_ready().await?;
    }

    let status = order.poll_ready(&RetryPolicy::default()).await?;
    if status != OrderStatus::Ready {
        anyhow::bail!("order is {status:?}, expected ready");
    }
    let key_pem = order.finalize().await?;
    let cert_pem = order.poll_certificate(&RetryPolicy::default()).await?;

    std::fs::create_dir_all(&rt.storage)?;
    write_private(&rt.storage.join("cert.pem"), cert_pem.as_bytes())?;
    write_private(&rt.storage.join("key.pem"), key_pem.as_bytes())?;

    let ck = certified_from_pem(&cert_pem, &key_pem)?;
    rt.slot.store(Some(Arc::new(ck)));
    Ok(())
}

async fn login(rt: &AcmeRuntime) -> anyhow::Result<Account> {
    let path = rt.storage.join("account.json");
    if let Ok(data) = std::fs::read(&path) {
        match serde_json::from_slice::<AccountCredentials>(&data) {
            Ok(creds) => match Account::builder()?.from_credentials(creds).await {
                Ok(account) => return Ok(account),
                Err(e) => rt.log.warn(&format!(
                    "stored ACME account is not usable ({e}); creating a new one"
                )),
            },
            Err(e) => rt.log.warn(&format!(
                "cannot parse {} ({e}); creating a new ACME account",
                path.display()
            )),
        }
    }
    let contact: Vec<String> = rt.email.iter().map(|e| format!("mailto:{e}")).collect();
    let contacts: Vec<&str> = contact.iter().map(String::as_str).collect();
    let (account, credentials) = Account::builder()?
        .create(
            &NewAccount {
                contact: &contacts,
                terms_of_service_agreed: true,
                only_return_existing: false,
            },
            rt.directory.clone(),
            None,
        )
        .await?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    write_private(&path, &serde_json::to_vec_pretty(&credentials)?)?;
    Ok(account)
}

fn load_stored(storage: &Path) -> anyhow::Result<(String, String)> {
    let cert = std::fs::read_to_string(storage.join("cert.pem"))?;
    let key = std::fs::read_to_string(storage.join("key.pem"))?;
    Ok((cert, key))
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        // Create the file with 0600 from the start: a write-then-chmod sequence
        // leaves the key readable for a moment.
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(data)?;
        f.flush()?;
        // Tighten an existing file that was created with wider permissions.
        let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        Ok(())
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, data)
    }
}

fn certified_from_pem(cert_pem: &str, key_pem: &str) -> anyhow::Result<CertifiedKey> {
    let mut cert_reader = std::io::BufReader::new(std::io::Cursor::new(cert_pem.as_bytes()));
    let certs: Vec<CertificateDer<'static>> = rustls_pemfile::certs(&mut cert_reader)
        .filter_map(|c| c.ok())
        .collect();
    if certs.is_empty() {
        anyhow::bail!("no certificates in PEM data");
    }
    let mut key_reader = std::io::BufReader::new(std::io::Cursor::new(key_pem.as_bytes()));
    let key = rustls_pemfile::private_key(&mut key_reader)?
        .ok_or_else(|| anyhow::anyhow!("no private key in PEM data"))?;
    let signing = rustls::crypto::ring::sign::any_supported_type(&key)?;
    Ok(CertifiedKey::new(certs, signing))
}

fn self_signed(domains: &[String]) -> anyhow::Result<CertifiedKey> {
    let names: Vec<String> = if domains.iter().any(|d| !d.is_empty()) {
        domains.to_vec()
    } else {
        vec!["localhost".to_string()]
    };
    let ck = rcgen::generate_simple_self_signed(names)?;
    let cert = CertificateDer::from(ck.cert.der().to_vec());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(ck.signing_key.serialize_der()));
    let signing = rustls::crypto::ring::sign::any_supported_type(&key)?;
    Ok(CertifiedKey::new(vec![cert], signing))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn challenge_lookup_requires_well_known_prefix() {
        state().set_challenge("tok123", "tok123.thumb");
        assert_eq!(
            challenge_response("/.well-known/acme-challenge/tok123").as_deref(),
            Some("tok123.thumb")
        );
        assert_eq!(
            challenge_response("/.well-known/acme-challenge/missing"),
            None
        );
        assert_eq!(challenge_response("/other/tok123"), None);
        assert_eq!(challenge_response("/.well-known/acme-challenge/"), None);
        state().clear_challenge("tok123");
        assert_eq!(
            challenge_response("/.well-known/acme-challenge/tok123"),
            None
        );
    }

    #[test]
    fn self_signed_certificate_is_usable() {
        let ck = self_signed(&["example.com".to_string()]).unwrap();
        assert!(!ck.cert.is_empty());
    }

    #[test]
    fn slots_are_reused_per_server() {
        let a = state().slot_for(4242);
        let b = state().slot_for(4242);
        assert!(Arc::ptr_eq(&a, &b));
    }
}
