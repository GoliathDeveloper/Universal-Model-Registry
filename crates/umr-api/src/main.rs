//! `umr-api` binary: loopback local HTTP API + embedded browser UI (M6.6a).
//!
//! Usage:
//! ```text
//! umr-api [--registry <PATH>] [--host 127.0.0.1] [--port 8787]
//! ```
//!
//! Registry path precedence mirrors `umr_cli::resolve_registry`:
//! `--registry` > `$UMR_CONFIG` > `$HOME/.config/umr/registry.jsonc`.
//! Only loopback hosts are accepted; remote access is not part of this build.

use std::net::TcpListener;
use std::path::PathBuf;
use std::sync::Arc;

use clap::Parser;

use umr_api::{bind_address, display_url, is_loopback_host, serve, Api};

/// Loopback local HTTP API + embedded browser UI for the Universal Model Registry.
#[derive(Debug, Parser)]
#[command(name = "umr-api", version, about)]
struct Args {
    /// Path to the registry `.jsonc` file (defaults to $UMR_CONFIG or
    /// ~/.config/umr/registry.jsonc).
    #[arg(long)]
    registry: Option<PathBuf>,

    /// Loopback host to bind (127.0.0.1, ::1 or localhost). Non-loopback hosts
    /// are refused.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// TCP port to listen on.
    #[arg(long, default_value_t = 8787)]
    port: u16,
}

/// Resolve the registry file path using the same precedence as the CLI.
fn resolve_registry(flag: Option<PathBuf>) -> PathBuf {
    if let Some(path) = flag {
        return path;
    }
    if let Ok(env) = std::env::var("UMR_CONFIG") {
        if !env.is_empty() {
            return PathBuf::from(env);
        }
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("umr")
        .join("registry.jsonc")
}

fn main() {
    let args = Args::parse();

    if !is_loopback_host(&args.host) {
        eprintln!(
            "error: refusing to bind non-loopback host '{}': umr-api only supports loopback addresses (127.0.0.1, ::1, localhost) in this build; remote access is not enabled",
            args.host
        );
        std::process::exit(2);
    }

    let registry = resolve_registry(args.registry);
    let addr = bind_address(&args.host, args.port);
    let listener = match TcpListener::bind(&addr) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("error: failed to bind {addr}: {e}");
            std::process::exit(1);
        }
    };

    let api = Arc::new(Api::new(registry).with_secrets_backend(umr_api::platform_secret_backend()));
    println!(
        "umr api listening on {}",
        display_url(&args.host, args.port)
    );
    if let Err(e) = serve(listener, api) {
        eprintln!("error: server stopped: {e}");
        std::process::exit(1);
    }
}
