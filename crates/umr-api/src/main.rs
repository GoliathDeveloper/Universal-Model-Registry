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
    /// are refused unless `--allow-remote` is given.
    #[arg(long, default_value = "127.0.0.1")]
    host: String,

    /// TCP port to listen on.
    #[arg(long, default_value_t = 8787)]
    port: u16,

    /// Allow binding a non-loopback host. Requires remote-access API keys to be
    /// configured first (Settings → Remote access / `POST /api/v1/remote-keys`);
    /// every API request must then present an admin-scope bearer token.
    #[arg(long)]
    allow_remote: bool,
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

    let remote = !is_loopback_host(&args.host);
    if remote {
        if !args.allow_remote {
            eprintln!(
                "error: refusing to bind non-loopback host '{}' without --allow-remote (loopback addresses are 127.0.0.1, ::1, localhost)",
                args.host
            );
            std::process::exit(2);
        }
        // Fail closed: remote exposure requires at least one configured key.
        let home = std::env::var("HOME")
            .ok()
            .filter(|h| !h.is_empty())
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| std::path::PathBuf::from("."));
        let keys_path = umr_secrets::remote_keys::default_remote_keys_path(&home);
        let keys = umr_secrets::remote_keys::RemoteKeyStore::load(&keys_path)
            .map(|s| s.keys.len())
            .unwrap_or(0);
        if keys == 0 {
            eprintln!(
                "error: refusing to bind non-loopback host '{}' without remote-access API keys: create a key first in UMR Settings → Remote access (or via the local API: POST /api/v1/remote-keys); key file: {}",
                args.host,
                keys_path.display()
            );
            std::process::exit(2);
        }
        eprintln!(
            "note: binding remote host '{}' — every /api/v1 request requires an admin-scope bearer token ({} key(s) configured)",
            args.host, keys
        );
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

    let api = Arc::new(
        Api::new(registry)
            .with_secrets_backend(umr_api::platform_secret_backend())
            .with_external_gateway_probe(umr_api::DEFAULT_GATEWAY_PORT)
            .with_require_auth(remote),
    );
    println!(
        "umr api listening on {}",
        display_url(&args.host, args.port)
    );
    if let Err(e) = serve(listener, api) {
        eprintln!("error: server stopped: {e}");
        std::process::exit(1);
    }
}
