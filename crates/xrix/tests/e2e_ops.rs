//! Operational behaviour: configuration reload and log reopen/rotation.

mod common;

use std::process::Command;

use common::*;

fn signal(pid: u32, sig: &str) {
    let status = Command::new("kill")
        .arg(format!("-{sig}"))
        .arg(pid.to_string())
        .status()
        .expect("run kill");
    assert!(status.success(), "kill -{sig} failed");
}

fn reload_config(port: u16, body: &str) -> String {
    format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 128; }}

http {{
    server {{
        listen 127.0.0.1:{port};
        location / {{
            return 200 "{body}\n";
        }}
    }}
}}
"#
    )
}

#[test]
fn sighup_reloads_configuration() {
    let port = free_port();
    let srv = Server::start(&[], &reload_config(port, "one"), port);
    assert_eq!(get(port, "/").text(), "one\n");

    std::fs::write(srv.dir.join("nginx.conf"), reload_config(port, "two")).unwrap();
    signal(srv.pid(), "HUP");

    wait_until(|| get(port, "/").text() == "two\n", "reloaded response");
}

#[test]
fn sigusr1_reopens_access_log() {
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log info;
events {{ worker_connections 128; }}

http {{
    access_log logs/access.log combined;
    server {{
        listen 127.0.0.1:{port};
        location / {{
            return 200 "ok\n";
        }}
    }}
}}
"#
    );
    let srv = Server::start(&[], &conf, port);

    assert_eq!(get(port, "/first").status, 200);
    wait_until(
        || srv.log("logs/access.log").contains("GET /first"),
        "first access log line",
    );

    std::fs::rename(
        srv.dir.join("logs/access.log"),
        srv.dir.join("logs/access.log.old"),
    )
    .unwrap();
    signal(srv.pid(), "USR1");
    // SIGUSR1 is handled asynchronously: a request issued right after `kill`
    // may still be logged to the renamed file before the writer thread swaps
    // its descriptor. Keep sending requests until one lands in the new file.
    wait_until(
        || {
            assert_eq!(get(port, "/second").status, 200);
            srv.log("logs/access.log").contains("GET /second")
        },
        "access log reopened",
    );
    assert!(srv.log("logs/access.log.old").contains("GET /first"));
}

#[test]
fn access_log_rotates_by_size() {
    let port = free_port();
    let conf = format!(
        r#"
worker_processes 1;
error_log logs/error.log error;
events {{ worker_connections 128; }}

http {{
    access_log logs/access.log combined rotate=400 rotate_keep=3;
    server {{
        listen 127.0.0.1:{port};
        location / {{
            return 200 "ok\n";
        }}
    }}
}}
"#
    );
    let srv = Server::start(&[], &conf, port);
    for _ in 0..40 {
        assert_eq!(get(port, "/rotate").status, 200);
    }
    wait_until(
        || srv.dir.join("logs/access.log.1").exists(),
        "rotated access log",
    );
}
