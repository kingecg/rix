//! End-to-end tests for plugin-provided configuration directives: the
//! `autossl` module and automatic certificate handling.

mod common;

use std::path::PathBuf;
use std::process::Command;

use common::*;

fn plugin_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?.parent()?;
    let path = dir.join("librix_mod_autossl.so");
    path.exists().then_some(path)
}

fn tls_config(_port: u16, plugin: &std::path::Path, listen: &str, directive: &str) -> String {
    format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
pid logs/rix.pid;
load_module {};

events {{ worker_connections 64; }}

http {{
    default_type text/plain;
    server {{
        listen {listen};
        server_name localhost;
        {directive}
        location / {{
            return 200 "secure ok\n";
        }}
    }}
}}
"#,
        plugin.display()
    )
}

#[test]
fn autossl_serves_placeholder_then_issues() {
    let Some(plugin) = plugin_path() else {
        eprintln!("skipping autossl test: librix_mod_autossl.so not built");
        return;
    };
    let port = free_port();
    // Unreachable directory: issuance fails fast and keeps retrying without
    // blocking the listener.
    let srv = Server::start_with_env(
        &[],
        &tls_config(
            port,
            &plugin,
            &format!("127.0.0.1:{port} ssl http2"),
            "autossl 30;",
        ),
        port,
        &[("RIX_ACME_DIRECTORY", "http://127.0.0.1:1/directory")],
    );

    let out = Command::new("openssl")
        .args([
            "s_client",
            "-connect",
            &format!("127.0.0.1:{port}"),
            "-servername",
            "localhost",
        ])
        .stdin(std::process::Stdio::null())
        .output();
    match out {
        Ok(out) => {
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(text.contains("Cipher is"), "TLS handshake failed: {text}");
            assert!(
                text.contains("self signed") || text.contains("self-signed"),
                "expected placeholder certificate: {text}"
            );
        }
        Err(e) => eprintln!("openssl not available, skipping handshake check: {e}"),
    }

    let log = srv.log("logs/error.log");
    assert!(log.contains("automatic certificate enabled"), "log: {log}");
    assert!(log.contains("self-signed placeholder"), "log: {log}");
    assert!(log.contains("ACME issuance"), "log: {log}");
}

#[test]
fn autossl_is_ignored_without_ssl_listener() {
    let Some(plugin) = plugin_path() else {
        eprintln!("skipping autossl test: librix_mod_autossl.so not built");
        return;
    };
    let port = free_port();
    let srv = Server::start(
        &[],
        &tls_config(port, &plugin, &format!("127.0.0.1:{port}"), "autossl 30;"),
        port,
    );

    let r = get(port, "/");
    assert_eq!(r.status, 200);
    assert_eq!(r.text(), "secure ok\n");
    wait_until(
        || srv.log("logs/error.log").contains("no ssl/quic listener"),
        "ignored notice",
    );
    assert!(
        !srv.dir.join("acme").exists(),
        "no automatic certificate should be created"
    );
}

#[test]
fn autossl_validates_its_argument() {
    let Some(plugin) = plugin_path() else {
        eprintln!("skipping autossl test: librix_mod_autossl.so not built");
        return;
    };
    let port = free_port();
    let dir = std::env::temp_dir().join(format!(
        "rix-autossl-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("nginx.conf"),
        tls_config(
            port,
            &plugin,
            &format!("127.0.0.1:{port} ssl"),
            "autossl abc;",
        ),
    )
    .unwrap();

    let out = Command::new(bin())
        .arg("-t")
        .arg("-c")
        .arg(dir.join("nginx.conf"))
        .arg("-p")
        .arg(&dir)
        .output()
        .expect("run xrix -t");
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!out.status.success(), "invalid period must fail -t");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("expects a number of days"),
        "unexpected output: {text}"
    );
}
