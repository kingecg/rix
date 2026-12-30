//! RIX command line entry point.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::Parser;
use rix_core::config::Config;

#[derive(Parser, Debug)]
#[command(
    name = "xrix",
    version = concat!(
        env!("CARGO_PKG_VERSION"),
        " (",
        env!("RIX_TARGET_TRIPLE"),
        ", ",
        env!("RIX_BUILD_PROFILE"),
        ")"
    ),
    about = "RIX: nginx-compatible web server and reverse proxy written in Rust"
)]
struct Cli {
    /// Path to the main configuration file
    #[arg(short = 'c', long = "config", default_value = "conf/nginx.conf")]
    config: PathBuf,

    /// Prefix for relative paths (defaults to the configuration directory)
    #[arg(short = 'p', long = "prefix")]
    prefix: Option<PathBuf>,

    /// Extra configuration directives (nginx `-g`)
    #[arg(short = 'g', long = "global", value_name = "DIRECTIVE")]
    global: Vec<String>,

    /// Test the configuration and exit
    #[arg(short = 't', long = "test")]
    test: bool,

    /// Send a signal to a running instance: reload|reopen|quit|stop
    #[arg(short = 's', long = "signal", value_name = "SIGNAL")]
    signal: Option<String>,

    /// Override worker_processes
    #[arg(long = "worker-processes")]
    worker_processes: Option<usize>,

    /// Validate only, but also load TLS/htpasswd files (implies -t)
    #[arg(long = "check-files")]
    check_files: bool,

    /// Print build target information and exit
    #[arg(long = "build-info")]
    build_info: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if cli.build_info {
        println!("version: {}", env!("CARGO_PKG_VERSION"));
        println!("target:  {}", env!("RIX_TARGET_TRIPLE"));
        println!(
            "os/arch: {}/{}",
            env!("RIX_TARGET_OS"),
            env!("RIX_TARGET_ARCH")
        );
        println!("profile: {}", env!("RIX_BUILD_PROFILE"));
        println!("plugin:  .{}", env!("RIX_PLUGIN_EXT"));
        return ExitCode::SUCCESS;
    }
    let prefix = cli
        .prefix
        .clone()
        .or_else(|| {
            cli.config
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
        })
        .unwrap_or_else(|| PathBuf::from("."));

    let mut config = match rix_server::load_config_for_run(&cli.config, &prefix, &cli.global) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("xrix: [emerg] {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Some(n) = cli.worker_processes {
        config.main.worker_processes = n.max(1);
    }

    if cli.test || cli.check_files {
        return run_test(&config, cli.check_files);
    }

    if let Some(sig) = &cli.signal {
        return send_signal(&config, sig);
    }

    run(config, cli.global.clone())
}

fn print_warnings(config: &Config) {
    for w in &config.warnings {
        eprintln!("xrix: [warn] {w}");
    }
}

fn run_test(config: &Config, check_files: bool) -> ExitCode {
    print_warnings(config);
    // `check` already validates certificates, keys and htpasswd files.
    let _ = check_files;
    let errors = rix_server::check(config);
    if errors.is_empty() {
        println!(
            "xrix: configuration file {} test is successful",
            config.source.display()
        );
        ExitCode::SUCCESS
    } else {
        for e in errors {
            eprintln!("xrix: [emerg] {e}");
        }
        ExitCode::FAILURE
    }
}

fn send_signal(config: &Config, sig: &str) -> ExitCode {
    let pid_path = config
        .main
        .pid
        .clone()
        .unwrap_or_else(|| config.prefix.join("logs/rix.pid"));
    let pid = match std::fs::read_to_string(&pid_path) {
        Ok(s) => s.trim().to_string(),
        Err(e) => {
            eprintln!("xrix: cannot read pid file {}: {e}", pid_path.display());
            return ExitCode::FAILURE;
        }
    };
    let flag = match sig {
        "reload" => "-HUP",
        "reopen" => "-USR1",
        "quit" => "-QUIT",
        "stop" => "-TERM",
        other => {
            eprintln!("xrix: unknown signal `{other}` (reload|reopen|quit|stop)");
            return ExitCode::FAILURE;
        }
    };
    match std::process::Command::new("kill")
        .arg(flag)
        .arg(&pid)
        .status()
    {
        Ok(s) if s.success() => ExitCode::SUCCESS,
        _ => {
            eprintln!("xrix: failed to signal process {pid}");
            ExitCode::FAILURE
        }
    }
}

fn run(config: Config, extra: Vec<String>) -> ExitCode {
    print_warnings(&config);
    let workers = config.main.worker_processes.max(1);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(workers)
        .enable_all()
        .thread_name("rix-worker")
        .build()
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("xrix: cannot create runtime: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(rix_server::run(config, extra)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xrix: [emerg] {e}");
            ExitCode::FAILURE
        }
    }
}
