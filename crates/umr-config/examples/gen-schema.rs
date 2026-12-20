//! Regenerate the canonical JSON Schema from the `umr-core` domain types.
//!
//! Usage:
//! ```text
//! cargo run -p umr-config --example gen-schema
//! ```
//! Writes `schemas/registry.schema.json` at the workspace root. After running,
//! re-run `cargo test` so the drift test confirms the checked-in file matches.

use std::path::PathBuf;
use std::process;

fn main() {
    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    // crates/umr-config -> crates -> workspace root.
    let root = match manifest.parent().and_then(|p| p.parent()) {
        Some(r) => r.to_path_buf(),
        None => {
            eprintln!("could not resolve workspace root");
            process::exit(1);
        }
    };
    let out = root.join("schemas").join("registry.schema.json");
    if let Some(parent) = out.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            eprintln!("failed to create {}: {e}", parent.display());
            process::exit(1);
        }
    }
    let schema = umr_config::generate_schema_value();
    let mut json = match serde_json::to_string_pretty(&schema) {
        Ok(j) => j,
        Err(e) => {
            eprintln!("failed to serialise schema: {e}");
            process::exit(1);
        }
    };
    json.push('\n');
    if let Err(e) = std::fs::write(&out, json) {
        eprintln!("failed to write {}: {e}", out.display());
        process::exit(1);
    }
    println!("wrote {}", out.display());
}
