//! Build script for the `xrix` binary.
//!
//! It records the target platform in the binary (`xrix --version` shows the
//! triple) and emits the platform-specific plugin library suffix used when
//! packaging builds. Cross-compilation hints are printed as cargo warnings.

use std::env;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=RIX_BUILD_PROFILE");

    let target = env::var("TARGET").unwrap_or_else(|_| "unknown".to_string());
    let host = env::var("HOST").unwrap_or_default();
    let os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_else(|_| "unknown".to_string());
    let arch = env::var("CARGO_CFG_TARGET_ARCH").unwrap_or_else(|_| "unknown".to_string());
    let profile = env::var("PROFILE").unwrap_or_else(|_| "debug".to_string());

    // Suffix cargo uses for `cdylib` outputs on this platform; plugins follow it.
    let plugin_ext = match os.as_str() {
        "windows" => "dll",
        "macos" | "ios" => "dylib",
        _ => "so",
    };

    println!("cargo:rustc-env=RIX_TARGET_TRIPLE={target}");
    println!("cargo:rustc-env=RIX_TARGET_OS={os}");
    println!("cargo:rustc-env=RIX_TARGET_ARCH={arch}");
    println!("cargo:rustc-env=RIX_BUILD_PROFILE={profile}");
    println!("cargo:rustc-env=RIX_PLUGIN_EXT={plugin_ext}");

    // Winsock must be linked explicitly for GNU toolchains.
    if os == "windows" {
        println!("cargo:rustc-link-lib=ws2_32");
    }

    if !matches!(
        arch.as_str(),
        "x86_64" | "aarch64" | "riscv64" | "loongarch64"
    ) {
        println!(
            "cargo:warning=untested architecture `{arch}`: xrix targets 64-bit Linux, macOS and Windows"
        );
    }
    if target.contains("wasm") || os == "none" || os == "unknown" {
        println!(
            "cargo:warning=target `{target}` is not officially supported: xrix requires a hosted OS with sockets"
        );
    }
    if !host.is_empty() && host != target {
        println!(
            "cargo:warning=cross-compiling for `{target}`; plugin libraries end in `.{}` and must be built for the same target",
            plugin_ext
        );
    }
}
