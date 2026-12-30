//! `umr memory …` commands — Stage 1 ArcadeDB HTTP integration.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use clap::Subcommand;
use umr_core::error::{Error, Result as UmrResult};
use umr_core::registry::Registry;
use umr_memory::ImportOptions;
use umr_memory::{
    check_status, import_paths, looks_unredacted_log, migrate, query_memory, MemoryError,
};
use umr_secrets::SecretStoreBackend;

use super::{emit_json, load_or_new, prompt_confirm};

#[derive(Debug, Subcommand)]
pub enum MemoryCommand {
    /// Show ArcadeDB connection/migration status (Stage 1).
    Status {},
    /// Run idempotent ArcadeDB schema migrations.
    Migrate {
        /// Create the configured database if it does not exist.
        #[arg(long)]
        create_db: bool,
        /// Approve the migration non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
    },
    /// Import trajectory records (JSONL/JSON) into ArcadeDB.
    Import {
        /// Files or directories to import.
        paths: Vec<PathBuf>,
        /// Approve the import non-interactively.
        #[arg(long = "yes", alias = "approve", alias = "confirm")]
        yes: bool,
        /// Explicitly allow importing files that look like unredacted logs.
        #[arg(long)]
        confirm_unredacted: bool,
        /// Skip automatic migration before import.
        #[arg(long)]
        no_migrate: bool,
    },
    /// Query trajectories/steps with BM25 full-text search (Stage 1b).
    Query {
        /// Search text.
        query: String,
        /// Maximum number of results.
        #[arg(long, default_value_t = 10)]
        limit: usize,
    },
}

fn secret_backend() -> Arc<dyn SecretStoreBackend> {
    #[cfg(feature = "keychain")]
    {
        umr_secrets::platform_secret_backend()
    }
    #[cfg(not(feature = "keychain"))]
    {
        Arc::new(umr_secrets::InMemorySecretStore::new())
    }
}

fn map_memory_error(err: MemoryError) -> Error {
    match err {
        MemoryError::DatabaseMissing(db) => Error::operational(format!(
            "ArcadeDB database '{db}' does not exist; run `umr memory migrate --create-db --yes` first"
        )),
        other => Error::operational(other.to_string()),
    }
}

pub fn run_memory(cmd: MemoryCommand, registry_path: &Path, json: bool) -> UmrResult<i32> {
    let registry = load_or_new(registry_path)?;
    match cmd {
        MemoryCommand::Status {} => cmd_status(&registry, json),
        MemoryCommand::Migrate { create_db, yes } => cmd_migrate(&registry, create_db, yes, json),
        MemoryCommand::Import {
            paths,
            yes,
            confirm_unredacted,
            no_migrate,
        } => cmd_import(&registry, &paths, yes, confirm_unredacted, no_migrate, json),
        MemoryCommand::Query { query, limit } => cmd_query(&registry, &query, limit, json),
    }
}

fn cmd_status(registry: &Registry, json: bool) -> UmrResult<i32> {
    let secrets = secret_backend();
    let report = check_status(&registry.settings.arcadedb, secrets.as_ref());
    let code = match report.state.as_str() {
        "disabled" | "ok" => 0,
        _ => 1,
    };
    if json {
        let value = serde_json::to_value(&report)
            .map_err(|e| Error::operational(format!("failed to serialize status: {e}")))?;
        emit_json("memory status", value)?;
    } else {
        println!("ArcadeDB: {}", report.state);
        println!("  database: {}", report.database);
        println!("  base_url: {}", report.base_url);
        if let Some(version) = &report.server_version {
            println!("  server_version: {version}");
        }
        if let Some(schema_version) = report.schema_version {
            println!("  schema_version: {schema_version}");
        }
        if let Some(counts) = &report.counts {
            println!(
                "  counts: trajectories={} steps={} sources={}",
                counts.trajectories, counts.steps, counts.sources
            );
        }
        if let Some(message) = &report.message {
            println!("  message: {message}");
        }
    }
    Ok(code)
}

fn cmd_migrate(registry: &Registry, create_db: bool, yes: bool, json: bool) -> UmrResult<i32> {
    if !registry.settings.arcadedb.enabled {
        return Err(Error::operational(
            "ArcadeDB is disabled in settings.arcadedb",
        ));
    }
    let mut input = std::io::stdin().lock();
    let action = if create_db {
        "Create the ArcadeDB database if missing and run schema migrations?"
    } else {
        "Run ArcadeDB schema migrations?"
    };
    if !prompt_confirm(action, yes, &mut input) {
        eprintln!("aborted");
        return Ok(0);
    }
    let secrets = secret_backend();
    let report = migrate(&registry.settings.arcadedb, secrets.as_ref(), create_db)
        .map_err(map_memory_error)?;
    if json {
        let value = serde_json::to_value(&report)
            .map_err(|e| Error::operational(format!("failed to serialize report: {e}")))?;
        emit_json("memory migrate", value)?;
    } else {
        println!(
            "migrated {} -> schema_version {} (already_current={}, created_database={}, sources_seeded={})",
            report.database,
            report.schema_version,
            report.already_current,
            report.created_database,
            report.sources_seeded
        );
        println!("applied steps: {}", report.applied_steps.join(", "));
    }
    Ok(0)
}

fn cmd_import(
    registry: &Registry,
    paths: &[PathBuf],
    yes: bool,
    confirm_unredacted: bool,
    no_migrate: bool,
    json: bool,
) -> UmrResult<i32> {
    if paths.is_empty() {
        return Err(Error::validation("at least one input path is required"));
    }
    let log_like: Vec<&PathBuf> = paths
        .iter()
        .filter(|path| looks_unredacted_log(path))
        .collect();
    if !log_like.is_empty() && !confirm_unredacted {
        return Err(Error::validation(format!(
            "input looks like an unredacted agent session log ({}); Stage 1 has no scrub pipeline — redact first, then pass --confirm-unredacted to proceed",
            log_like
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    if !registry.settings.arcadedb.enabled {
        return Err(Error::operational(
            "ArcadeDB is disabled in settings.arcadedb",
        ));
    }
    if !log_like.is_empty() {
        eprintln!(
            "warning: importing files that look like unredacted logs; Stage 1 does not scrub — make sure they are redacted"
        );
    }
    let mut input = std::io::stdin().lock();
    let summary = format!(
        "Import {} path(s) into ArcadeDB database '{}'?",
        paths.len(),
        registry.settings.arcadedb.database
    );
    if !prompt_confirm(&summary, yes, &mut input) {
        eprintln!("aborted");
        return Ok(0);
    }
    let secrets = secret_backend();
    let report = import_paths(
        &registry.settings.arcadedb,
        secrets.as_ref(),
        paths,
        ImportOptions {
            auto_migrate: !no_migrate,
        },
    )
    .map_err(map_memory_error)?;
    let code = if report.failed > 0 { 1 } else { 0 };
    if json {
        let value = serde_json::to_value(&report)
            .map_err(|e| Error::operational(format!("failed to serialize report: {e}")))?;
        emit_json("memory import", value)?;
    } else {
        println!(
            "import: files={} trajectories={} inserted={} updated={} skipped={} failed={}",
            report.files,
            report.trajectories,
            report.inserted,
            report.updated,
            report.skipped,
            report.failed
        );
        for warning in &report.warnings {
            println!("warning: {warning}");
        }
        for error in &report.errors {
            eprintln!("error: {error}");
        }
    }
    Ok(code)
}

fn cmd_query(registry: &Registry, query: &str, limit: usize, json: bool) -> UmrResult<i32> {
    if !registry.settings.arcadedb.enabled {
        return Err(Error::operational(
            "ArcadeDB is disabled in settings.arcadedb",
        ));
    }
    let secrets = secret_backend();
    let response = query_memory(&registry.settings.arcadedb, secrets.as_ref(), query, limit)
        .map_err(map_memory_error)?;
    let code = if response.timed_out { 124 } else { 0 };
    if json {
        let value = serde_json::to_value(&response)
            .map_err(|e| Error::operational(format!("failed to serialize query response: {e}")))?;
        emit_json("memory query", value)?;
    } else if response.timed_out {
        eprintln!(
            "query timed out after {} ms (fail-open budget; no results returned)",
            response.elapsed_ms
        );
    } else if response.results.is_empty() {
        println!("no matches");
    } else {
        for item in &response.results {
            println!(
                "{:.4}  {}  {}  bm25={:.3} family={:.1} outcome={:.1} recency={:.2}  {}",
                item.score,
                item.kind,
                item.id,
                item.components.bm25_rel,
                item.components.family_match,
                item.components.outcome_weight,
                item.components.recency_decay,
                item.snippet.as_deref().unwrap_or("")
            );
        }
    }
    Ok(code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn parses_memory_subcommands() {
        let cli = crate::Cli::try_parse_from([
            "umr",
            "memory",
            "import",
            "/tmp/trajectories.jsonl",
            "--yes",
            "--confirm-unredacted",
            "--no-migrate",
        ])
        .expect("parse memory import");
        match cli.command {
            crate::Command::Memory {
                cmd:
                    MemoryCommand::Import {
                        paths,
                        yes,
                        confirm_unredacted,
                        no_migrate,
                    },
            } => {
                assert_eq!(paths, vec![PathBuf::from("/tmp/trajectories.jsonl")]);
                assert!(yes);
                assert!(confirm_unredacted);
                assert!(no_migrate);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let cli =
            crate::Cli::try_parse_from(["umr", "memory", "query", "fix flaky", "--limit", "5"])
                .expect("parse memory query");
        match cli.command {
            crate::Command::Memory {
                cmd: MemoryCommand::Query { query, limit },
            } => {
                assert_eq!(query, "fix flaky");
                assert_eq!(limit, 5);
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn disabled_status_is_ok_and_mutations_error() {
        let dir = std::env::temp_dir().join(format!(
            "umr-memory-cli-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let registry = dir.join("registry.jsonc");

        let code = run_memory(MemoryCommand::Status {}, &registry, true).expect("status");
        assert_eq!(code, 0);

        let err = run_memory(
            MemoryCommand::Query {
                query: "hello".to_string(),
                limit: 5,
            },
            &registry,
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("disabled"));

        let err = run_memory(
            MemoryCommand::Import {
                paths: vec![PathBuf::from("/tmp/trajectories.jsonl")],
                yes: true,
                confirm_unredacted: false,
                no_migrate: false,
            },
            &registry,
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("at least one") || err.to_string().contains("disabled"));

        let err = run_memory(
            MemoryCommand::Import {
                paths: vec![PathBuf::from("/tmp/.pi/agent/sessions/p/s1.jsonl")],
                yes: true,
                confirm_unredacted: false,
                no_migrate: false,
            },
            &registry,
            true,
        )
        .unwrap_err();
        assert!(err.to_string().contains("unredacted"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}
