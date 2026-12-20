//! M10 cross-platform end-to-end regression suite for the `umr` CLI.
//!
//! Every test drives the real `umr` binary (located via
//! `env!("CARGO_BIN_EXE_umr")`) in an isolated temporary directory and never
//! talks to the network or an external host. The suite is cross-platform
//! (macOS/Linux/Windows-friendly):
//!
//! * **Fixture strategy.** Each test creates a unique temp directory (process
//!   id + atomic counter + nanos) and writes JSON/JSONC fixture files with
//!   `std::fs`, normalising line endings to `\n`. A `TestDir` drop guard removes
//!   the directory at test end (errors ignored, so Windows file-handle timing
//!   can never fail a test).
//! * **Isolated home.** The child process always receives `HOME` and
//!   `USERPROFILE` pointing at the temp directory and has `UMR_CONFIG` removed,
//!   so agent detection never sees the machine's real OpenCode/Pi configs.
//! * **No shell assumptions.** All processes are spawned directly with
//!   `std::process::Command`, stdin is `/dev/null`-equivalent (`Stdio::null()`),
//!   and only `--yes` is used for mutating commands so no prompt can block.
//! * **Platform gating.** The only Unix-specific assertion is the owner-only
//!   permission check on the registry backup in
//!   `import_apply_mixed_fixture_skips_literal_and_persists_env_ref`, guarded by
//!   `#[cfg(unix)]`. The `serve` smoke test is gated to
//!   `#[cfg(any(unix, windows))]` because it uses raw loopback TCP sockets.
//! * **Timing/port flake mitigation.** The `local check` test probes a loopback
//!   port that was just bound and released (immediate connection refusal, no
//!   connect timeout) and asserts the command finishes well under 5 seconds.
//!   The `serve` test binds `127.0.0.1:0` to pick a free port, polls for the
//!   listener with short 25 ms sleeps for at most 5 seconds, and always kills
//!   the child via a drop guard, even on panic.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

/// Minimal valid registry fixture with one provider ("acme", env-ref bearer).
fn minimal_registry_json() -> &'static str {
    r#"{
  "version": 1,
  "providers": {
    "existing": {
      "name": "Existing Provider",
      "protocol": "openai-chat-completions",
      "base_url": "https://existing.example/v1",
      "authentication": { "type": "none" }
    }
  }
}
"#
}

/// Minimal registry fixture containing only the `acme` provider that the sync
/// tests reconcile into an OpenCode config.
fn acme_registry_json() -> &'static str {
    r#"{
  "version": 1,
  "providers": {
    "acme": {
      "name": "Acme AI",
      "protocol": "openai-chat-completions",
      "base_url": "https://acme.example/v1",
      "authentication": {
        "type": "bearer",
        "secret_ref": "environment:ACME_API_KEY"
      }
    }
  }
}
"#
}

/// OpenCode config fixture with one env-reference provider (`acme`) and one
/// provider carrying a literal secret (`literalcorp`), JSONC comment + trailing
/// comma included.
fn opencode_mixed_fixture() -> &'static str {
    r#"{
  // OpenCode regression fixture: env reference plus a literal secret.
  "providers": [
    {
      "id": "acme",
      "display_name": "Acme AI",
      "protocol": "openai-chat-completions",
      "api_base": "https://acme.example/v1",
      "api_key": "${ACME_API_KEY}",
    },
    {
      "id": "literalcorp",
      "display_name": "Literal Corp",
      "protocol": "openai-chat-completions",
      "api_base": "https://literal.example/v1",
      "api_key": "sk-literal-test-value",
    },
  ],
}
"#
}

/// OpenCode config fixture with only the importable `acme` provider.
fn opencode_env_only_fixture() -> &'static str {
    r#"{
  // OpenCode regression fixture: env reference only.
  "providers": [
    {
      "id": "acme",
      "display_name": "Acme AI",
      "protocol": "openai-chat-completions",
      "api_base": "https://acme.example/v1",
      "api_key": "${ACME_API_KEY}",
    },
  ],
}
"#
}

/// Temp directory with recursive cleanup on drop.
struct TestDir {
    path: PathBuf,
}

impl TestDir {
    fn new(tag: &str) -> Self {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("umr-regression-{pid}-{tag}-{n}-{nanos}"));
        std::fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    fn path(&self) -> &Path {
        &self.path
    }

    /// A per-test home directory (created on demand) used for HOME/USERPROFILE.
    fn home(&self) -> PathBuf {
        let home = self.path.join("home");
        std::fs::create_dir_all(&home).expect("create temp home");
        home
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        // Best-effort: on Windows a still-closing handle can briefly block
        // removal; failing to clean a temp dir must never fail the test.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Write a fixture file (creating parent directories) with `\n` line endings.
fn write_file(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("create fixture parent");
    }
    let normalized = contents.replace("\r\n", "\n");
    std::fs::write(path, normalized).expect("write fixture file");
}

fn stdout_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[track_caller]
fn assert_ok(out: &Output, what: &str) {
    assert!(
        out.status.success(),
        "{what} failed: exit={:?}\nstdout:\n{}\nstderr:\n{}",
        out.status.code(),
        stdout_of(out),
        stderr_of(out)
    );
}

#[track_caller]
fn parse_json_stdout(out: &Output, what: &str) -> Value {
    let text = stdout_of(out);
    serde_json::from_str(&text)
        .unwrap_or_else(|e| panic!("{what}: stdout is not valid JSON: {e}\n{text}"))
}

#[track_caller]
fn run_umr(home: &Path, registry: &Path, args: &[&str]) -> Output {
    run_umr_env(home, registry, args, &[])
}

/// Spawn the real `umr` binary with an isolated HOME/USERPROFILE, no inherited
/// `UMR_CONFIG`, and stdin closed so accidental prompts cannot block.
#[track_caller]
fn run_umr_env(home: &Path, registry: &Path, args: &[&str], envs: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_umr"));
    cmd.env("HOME", home)
        .env("USERPROFILE", home)
        .env_remove("UMR_CONFIG")
        .arg("--registry")
        .arg(registry)
        .args(args)
        .stdin(Stdio::null());
    for (key, value) in envs {
        cmd.env(key, value);
    }
    cmd.output().expect("failed to run umr binary")
}

fn path_str(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// Find exactly one registry backup directory under `<registry_dir>/.umr-backups`
/// and return `(backup_dir, backup_file)` where `backup_file` is `registry.json`.
fn find_single_registry_backup(registry: &Path) -> (PathBuf, PathBuf) {
    let root = registry
        .parent()
        .expect("registry has parent")
        .join(".umr-backups");
    let entries: Vec<PathBuf> = std::fs::read_dir(&root)
        .unwrap_or_else(|e| panic!("read backups dir {}: {e}", root.display()))
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(
        entries.len(),
        1,
        "expected exactly one registry backup dir under {}, found {:?}",
        root.display(),
        entries
    );
    let backup_dir = entries.into_iter().next().expect("one backup dir");
    let name = backup_dir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    assert!(
        name.starts_with("registry-"),
        "unexpected backup dir name: {name}"
    );
    let backup_file = backup_dir.join("registry.json");
    assert!(
        backup_file.is_file(),
        "missing backup file {}",
        backup_file.display()
    );
    (backup_dir, backup_file)
}

// ---------------------------------------------------------------------------
// 1. Core CLI happy path
// ---------------------------------------------------------------------------

#[test]
fn core_cli_happy_path() {
    let dir = TestDir::new("core");
    let home = dir.home();
    let registry = dir.path().join("reg").join("registry.jsonc");

    let init = run_umr(&home, &registry, &["init"]);
    assert_ok(&init, "init");
    assert!(
        stdout_of(&init).contains("initialised new registry"),
        "unexpected init stdout: {}",
        stdout_of(&init)
    );
    assert!(registry.is_file(), "init must create the registry file");
    let initial_bytes = std::fs::read(&registry).expect("read initial registry");

    let validate = run_umr(&home, &registry, &["validate"]);
    assert_ok(&validate, "validate");
    assert!(
        stdout_of(&validate).starts_with("valid: "),
        "unexpected validate stdout: {}",
        stdout_of(&validate)
    );

    let status = run_umr(&home, &registry, &["--json", "status"]);
    assert_ok(&status, "status --json");
    let json = parse_json_stdout(&status, "status --json");
    assert_eq!(json["schema"], 1);
    assert_eq!(json["command"], "status");
    let data = &json["data"];
    for key in ["providers", "models", "deployments", "profiles"] {
        assert!(
            data[key].is_u64(),
            "status data.{key} must be a numeric count: {json}"
        );
    }
    assert!(
        data["providers"].as_u64().expect("providers count") > 0,
        "sample registry should have providers: {json}"
    );
    assert_eq!(data["valid"], true);
    assert_eq!(data["problems"].as_array().map(Vec::len), Some(0));

    // Re-init without --force refuses and leaves the registry untouched.
    let again = run_umr(&home, &registry, &["init"]);
    assert!(
        !again.status.success(),
        "second init without --force must fail; stdout={}",
        stdout_of(&again)
    );
    let stderr = stderr_of(&again);
    assert!(
        stderr.contains("error:"),
        "refused init should print an error, got: {stderr}"
    );
    assert_eq!(
        std::fs::read(&registry).expect("read registry after refused init"),
        initial_bytes,
        "refused init must not overwrite the registry"
    );

    // --force is the explicit overwrite path.
    let forced = run_umr(&home, &registry, &["init", "--force"]);
    assert_ok(&forced, "init --force");
}

// ---------------------------------------------------------------------------
// 2. Provider lifecycle
// ---------------------------------------------------------------------------

#[test]
fn provider_lifecycle_lists_provider_and_redacts_secret() {
    let dir = TestDir::new("provider");
    let home = dir.home();
    let registry = dir.path().join("registry.jsonc");
    assert_ok(&run_umr(&home, &registry, &["init"]), "init");

    let add = run_umr(
        &home,
        &registry,
        &[
            "provider",
            "add",
            "acme",
            "--name",
            "Acme AI",
            "--protocol",
            "openai-chat-completions",
            "--url",
            "https://example.com/v1",
            "--secret-ref",
            "environment:EX_KEY",
        ],
    );
    assert_ok(&add, "provider add");
    assert!(
        stdout_of(&add).contains("added provider 'acme'"),
        "unexpected provider add stdout: {}",
        stdout_of(&add)
    );

    let raw_secret = "sk-ex-secret-value-0123456789";
    let list_json = run_umr_env(
        &home,
        &registry,
        &["--json", "provider", "list"],
        &[("EX_KEY", raw_secret)],
    );
    assert_ok(&list_json, "provider list --json");
    let json = parse_json_stdout(&list_json, "provider list --json");
    assert_eq!(json["schema"], 1);
    assert_eq!(json["command"], "provider list");
    let providers = json["data"]["providers"]
        .as_array()
        .expect("data.providers array");
    let acme = providers
        .iter()
        .find(|p| p["id"] == "acme")
        .expect("provider list JSON must include acme");
    assert_eq!(acme["name"], "Acme AI");
    assert_eq!(acme["protocol"], "openai-chat-completions");
    assert_eq!(acme["base_url"], "https://example.com/v1");
    assert_eq!(acme["authentication"]["type"], "bearer");
    assert_eq!(acme["authentication"]["secret_ref"], "environment:EX_KEY");
    assert!(
        !stdout_of(&list_json).contains(raw_secret),
        "provider list --json must never print the raw secret value"
    );
    assert!(
        !stdout_of(&list_json).contains("sk-ex-secret"),
        "provider list --json leaked a secret-shaped value"
    );

    let list_human = run_umr_env(
        &home,
        &registry,
        &["provider", "list"],
        &[("EX_KEY", raw_secret)],
    );
    assert_ok(&list_human, "provider list");
    assert!(stdout_of(&list_human).contains("acme"));
    assert!(
        !stdout_of(&list_human).contains(raw_secret),
        "provider list must never print the raw secret value"
    );
    assert!(
        !std::fs::read_to_string(&registry)
            .expect("read registry")
            .contains(raw_secret),
        "registry file must only hold the secret reference"
    );
}

// ---------------------------------------------------------------------------
// 3. Import preview (read-only)
// ---------------------------------------------------------------------------

#[test]
fn import_plan_is_read_only_and_json_parses() {
    let dir = TestDir::new("import-plan");
    let home = dir.home();
    let registry = dir.path().join("registry.jsonc");
    let config = home.join(".config").join("opencode.jsonc");

    assert_ok(&run_umr(&home, &registry, &["init"]), "init");
    let registry_before = std::fs::read(&registry).expect("read registry before");
    write_file(&config, opencode_mixed_fixture());
    let config_before = std::fs::read(&config).expect("read config before");

    let human = run_umr(
        &home,
        &registry,
        &["import", "plan", "opencode", &path_str(&config)],
    );
    assert_ok(&human, "import plan (human)");
    let human_out = stdout_of(&human);
    assert!(
        human_out.contains("import plan (read-only"),
        "unexpected import plan stdout: {human_out}"
    );
    assert!(
        human_out.contains("acme"),
        "missing acme in plan: {human_out}"
    );
    assert!(
        human_out.contains("literalcorp"),
        "missing literalcorp in plan: {human_out}"
    );
    assert!(
        !human_out.contains("sk-literal-test-value"),
        "import plan must never print a literal secret value: {human_out}"
    );

    let json_out = run_umr(
        &home,
        &registry,
        &["--json", "import", "plan", "opencode", &path_str(&config)],
    );
    assert_ok(&json_out, "import plan --json");
    let json_text = stdout_of(&json_out);
    assert!(
        !json_text.contains("sk-literal-test-value"),
        "import plan JSON must never print a literal secret value: {json_text}"
    );
    let json = parse_json_stdout(&json_out, "import plan --json");
    assert_eq!(json["schema"], 1);
    assert_eq!(json["command"], "import plan");
    let providers = json["data"]["providers"]
        .as_array()
        .expect("data.providers array");
    let ids: Vec<&str> = providers.iter().filter_map(|p| p["id"].as_str()).collect();
    assert!(ids.contains(&"acme"), "acme missing from proposal: {json}");
    assert!(
        ids.contains(&"literalcorp"),
        "literalcorp missing from proposal: {json}"
    );
    let credentials = json["data"]["credentials"]
        .as_array()
        .expect("data.credentials array");
    let acme_cred = credentials
        .iter()
        .find(|c| c["provider"] == "acme")
        .expect("acme credential entry");
    assert_eq!(acme_cred["status"], "environment_ref");
    let literal_cred = credentials
        .iter()
        .find(|c| c["provider"] == "literalcorp")
        .expect("literalcorp credential entry");
    assert_eq!(literal_cred["status"], "present");

    // Read-only: neither the registry nor the agent config changed, and no
    // backup directory was created.
    assert_eq!(
        std::fs::read(&registry).expect("read registry after"),
        registry_before,
        "import plan must not modify the registry"
    );
    assert_eq!(
        std::fs::read(&config).expect("read config after"),
        config_before,
        "import plan must not modify the agent config"
    );
    assert!(
        !registry
            .parent()
            .expect("registry parent")
            .join(".umr-backups")
            .exists(),
        "import plan must not create a backup"
    );
}

// ---------------------------------------------------------------------------
// 4. Import apply
// ---------------------------------------------------------------------------

#[test]
fn import_apply_mixed_fixture_skips_literal_and_persists_env_ref() {
    let dir = TestDir::new("import-apply");
    let home = dir.home();
    let registry = dir.path().join("reg").join("registry.jsonc");
    let config = dir.path().join("fixtures").join("opencode.jsonc");

    write_file(&registry, minimal_registry_json());
    write_file(&config, opencode_mixed_fixture());
    assert_ok(
        &run_umr(&home, &registry, &["validate"]),
        "validate fixture registry",
    );
    let registry_before = std::fs::read(&registry).expect("read registry before");

    let apply = run_umr(
        &home,
        &registry,
        &["import", "apply", "opencode", &path_str(&config), "--yes"],
    );
    // The literal credential is reported as a conflict (provider skipped), so
    // the command adds the env-ref provider but exits non-zero.
    assert_eq!(
        apply.status.code(),
        Some(1),
        "literal credential conflict should exit 1; stdout:\n{}\nstderr:\n{}",
        stdout_of(&apply),
        stderr_of(&apply)
    );
    let out = stdout_of(&apply);
    assert!(
        out.contains("providers added"),
        "expected apply summary: {out}"
    );
    assert!(
        out.contains("never persisted"),
        "expected literal-skip conflict message: {out}"
    );
    assert!(
        !out.contains("sk-literal-test-value"),
        "import apply must never print a literal secret value: {out}"
    );

    // The registry gained the env-ref provider + deployment, and never contains
    // the literal secret value.
    let registry_text_after = std::fs::read_to_string(&registry).expect("read registry after");
    assert!(
        !registry_text_after.contains("sk-literal-test-value"),
        "literal secret value must never be persisted to the registry"
    );
    let after: Value = serde_json::from_str(&registry_text_after).expect("registry is valid JSON");
    let providers = after["providers"].as_object().expect("providers map");
    assert!(providers.contains_key("existing"), "existing provider kept");
    let acme = providers.get("acme").expect("acme provider added");
    assert_eq!(acme["name"], "Acme AI");
    assert_eq!(acme["protocol"], "openai-chat-completions");
    assert_eq!(acme["base_url"], "https://acme.example/v1");
    assert_eq!(
        acme["authentication"]["secret_ref"],
        "environment:ACME_API_KEY"
    );
    assert!(
        !providers.contains_key("literalcorp"),
        "literal-credential provider must be skipped"
    );
    let deployments = after["deployments"].as_object().expect("deployments map");
    assert!(
        deployments
            .keys()
            .any(|k| k.starts_with("acme-") && k.ends_with("-acme")),
        "expected an acme deployment, got keys {:?}",
        deployments.keys().collect::<Vec<_>>()
    );
    let models = after["models"].as_object().expect("models map");
    assert!(models.contains_key("acme"), "acme model added");

    // A backup of the pre-apply registry exists and mirrors the original bytes.
    let (backup_dir, backup_file) = find_single_registry_backup(&registry);
    assert_eq!(
        std::fs::read(&backup_file).expect("read backup file"),
        registry_before,
        "backup must hold the pre-apply registry bytes"
    );

    // Owner-only permissions on the backup (M10 MED-1), Unix-only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let file_mode = std::fs::metadata(&backup_file)
            .expect("backup file metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(file_mode, 0o600, "backup file must be owner read/write");
        let dir_mode = std::fs::metadata(&backup_dir)
            .expect("backup dir metadata")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "backup dir must be owner-only");
    }

    // A clean env-ref-only fixture applies with exit 0 and no conflicts.
    let dir2 = TestDir::new("import-apply-clean");
    let home2 = dir2.home();
    let registry2 = dir2.path().join("reg").join("registry.jsonc");
    let config2 = dir2.path().join("fixtures").join("opencode.jsonc");
    write_file(&registry2, acme_registry_json());
    write_file(&config2, opencode_env_only_fixture());
    let clean = run_umr(
        &home2,
        &registry2,
        &["import", "apply", "opencode", &path_str(&config2), "--yes"],
    );
    assert_ok(&clean, "clean import apply");
    let clean_out = stdout_of(&clean);
    assert!(
        clean_out.contains("conflicts: none"),
        "expected a conflict-free apply summary: {clean_out}"
    );
    let clean_after: Value =
        serde_json::from_str(&std::fs::read_to_string(&registry2).expect("read clean registry"))
            .expect("clean registry JSON");
    assert_eq!(clean_after["providers"]["acme"]["name"], "Acme AI");
}

// ---------------------------------------------------------------------------
// 5. Sync lifecycle (OpenCode)
// ---------------------------------------------------------------------------

#[test]
fn sync_lifecycle_opencode_plan_apply_status_rollback() {
    let dir = TestDir::new("sync");
    let home = dir.home();
    let registry = dir.path().join("registry.jsonc");
    let config = dir.path().join("agent").join("opencode.jsonc");

    write_file(&registry, acme_registry_json());
    assert_ok(
        &run_umr(&home, &registry, &["validate"]),
        "validate fixture registry",
    );
    write_file(
        &config,
        r#"// UMR_REGRESSION_MARKER: pre-existing user config (must survive rollback)
{
  "providers": [
    {
      "id": "legacy",
      "display_name": "Legacy",
      "api_base": "https://legacy.example/v1",
    },
  ],
}
"#,
    );
    let original = std::fs::read(&config).expect("read original config");
    let reg_str = path_str(&registry);
    let cfg_str = path_str(&config);
    let backups_root = config.parent().expect("config parent").join(".umr-backups");

    // --- sync plan: read-only, exit 0, no backup dir created ---
    let plan = run_umr(
        &home,
        &registry,
        &["sync", "plan", "opencode", &reg_str, &cfg_str, "umr"],
    );
    assert_ok(&plan, "sync plan");
    let plan_out = stdout_of(&plan);
    assert!(
        plan_out.contains("sync plan (read-only"),
        "unexpected sync plan stdout: {plan_out}"
    );
    assert!(
        plan_out.contains("acme"),
        "sync plan should mention the missing acme provider: {plan_out}"
    );
    assert_eq!(
        std::fs::read(&config).expect("read config after plan"),
        original,
        "sync plan must not modify the agent config"
    );
    assert!(!backups_root.exists(), "sync plan must not create backups");

    let plan_json_out = run_umr(
        &home,
        &registry,
        &[
            "--json", "sync", "plan", "opencode", &reg_str, &cfg_str, "umr",
        ],
    );
    assert_ok(&plan_json_out, "sync plan --json");
    let plan_json = parse_json_stdout(&plan_json_out, "sync plan --json");
    assert_eq!(plan_json["schema"], 1);
    assert_eq!(plan_json["command"], "sync plan");
    assert_eq!(plan_json["data"]["has_conflicts"], false);
    assert_eq!(
        plan_json["data"]["conflicts"].as_array().map(Vec::len),
        Some(0)
    );
    assert!(
        plan_json["data"]["changes"]
            .as_array()
            .is_some_and(|c| !c.is_empty()),
        "sync plan JSON should list at least one change: {plan_json}"
    );

    // --- sync apply: writes the config and creates a backup ---
    let apply = run_umr(
        &home,
        &registry,
        &[
            "sync", "apply", "opencode", &reg_str, &cfg_str, "umr", "--yes",
        ],
    );
    assert_ok(&apply, "sync apply");
    let apply_out = stdout_of(&apply);
    assert!(
        apply_out.contains("sync applied"),
        "unexpected sync apply stdout: {apply_out}"
    );
    let applied_bytes = std::fs::read(&config).expect("read config after apply");
    assert_ne!(
        applied_bytes, original,
        "sync apply must rewrite the agent config"
    );
    let applied_text = String::from_utf8_lossy(&applied_bytes).into_owned();
    assert!(
        applied_text.contains("\"acme\""),
        "synced config should include the acme provider: {applied_text}"
    );
    let applied_json: Value =
        serde_json::from_str(&applied_text).expect("synced config should be valid JSON");
    let provider_ids: Vec<&str> = applied_json["providers"]
        .as_array()
        .expect("providers array")
        .iter()
        .filter_map(|p| p["id"].as_str())
        .collect();
    assert!(provider_ids.contains(&"legacy"), "existing provider kept");
    assert!(provider_ids.contains(&"acme"), "acme provider written");

    assert!(
        backups_root.is_dir(),
        "sync apply must create {}",
        backups_root.display()
    );
    let backup_dirs: Vec<PathBuf> = std::fs::read_dir(&backups_root)
        .expect("read backups root")
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    assert_eq!(
        backup_dirs.len(),
        1,
        "expected exactly one agent backup, got {:?}",
        backup_dirs
    );
    let backup_dir = backup_dirs.into_iter().next().expect("agent backup dir");
    let backup_id = backup_dir
        .file_name()
        .and_then(|n| n.to_str())
        .expect("backup id UTF-8")
        .to_string();
    assert!(
        backup_id.starts_with("opencode-"),
        "unexpected backup id: {backup_id}"
    );
    let backup_file = backup_dir.join("opencode.jsonc");
    assert!(
        backup_file.is_file(),
        "backup file missing: {}",
        backup_file.display()
    );
    assert_eq!(
        std::fs::read(&backup_file).expect("read backup"),
        original,
        "agent backup must hold the pre-sync config bytes"
    );

    // --- sync status: human + JSON list the backup id ---
    let status = run_umr(&home, &registry, &["sync", "status", "opencode", &cfg_str]);
    assert_ok(&status, "sync status");
    let status_out = stdout_of(&status);
    assert!(
        status_out.contains("present (valid)"),
        "unexpected sync status stdout: {status_out}"
    );
    assert!(
        status_out.contains(&backup_id),
        "sync status should list backup id {backup_id}: {status_out}"
    );

    let status_json_out = run_umr(
        &home,
        &registry,
        &["--json", "sync", "status", "opencode", &cfg_str],
    );
    assert_ok(&status_json_out, "sync status --json");
    let status_json = parse_json_stdout(&status_json_out, "sync status --json");
    assert_eq!(status_json["schema"], 1);
    assert_eq!(status_json["command"], "sync status");
    assert_eq!(status_json["data"]["state"], "present (valid)");
    let backups = status_json["data"]["backups"]
        .as_array()
        .expect("backups array");
    assert_eq!(backups.len(), 1);
    assert_eq!(backups[0]["id"], backup_id.as_str());

    // --- sync rollback: restores the exact pre-sync bytes ---
    let rollback = run_umr(
        &home,
        &registry,
        &[
            "sync", "rollback", "opencode", &cfg_str, &backup_id, "--yes",
        ],
    );
    assert_ok(&rollback, "sync rollback");
    assert!(
        stdout_of(&rollback).contains("rolled back"),
        "unexpected sync rollback stdout: {}",
        stdout_of(&rollback)
    );
    assert_eq!(
        std::fs::read(&config).expect("read config after rollback"),
        original,
        "sync rollback must restore the original config bytes"
    );
}

// ---------------------------------------------------------------------------
// 6. Agent detection (read-only)
// ---------------------------------------------------------------------------

#[test]
fn agent_detection_and_inspect_are_read_only() {
    let dir = TestDir::new("detect");
    let home = dir.home();
    // Deliberately do not create the registry: detect/inspect are read-only and
    // must not create one either.
    let registry = dir.path().join("not-created").join("registry.jsonc");
    // `detect_opencode_in(home)` checks `{home}/opencode.jsonc` and
    // `{home}/opencode/config.json` directly (see umr-adapters/src/opencode.rs).
    let opencode_config = home.join("opencode.jsonc");
    write_file(
        &opencode_config,
        r#"{
  // Detected OpenCode fixture with env-ref and literal providers.
  "providers": [
    {
      "id": "acme",
      "display_name": "Acme AI",
      "protocol": "openai-chat-completions",
      "api_base": "https://acme.example/v1",
      "api_key": "${ACME_API_KEY}",
    },
    {
      "id": "literalcorp",
      "display_name": "Literal Corp",
      "protocol": "openai-chat-completions",
      "api_base": "https://literal.example/v1",
      "api_key": "sk-agent-inspect-secret-value",
    },
  ],
}
"#,
    );
    let config_before = std::fs::read(&opencode_config).expect("read config before");

    let detect_json_out = run_umr(&home, &registry, &["--json", "agent", "detect"]);
    assert_ok(&detect_json_out, "agent detect --json");
    let detect_text = stdout_of(&detect_json_out);
    assert!(
        !detect_text.contains("sk-agent-inspect-secret-value"),
        "agent detect must never print a literal secret value: {detect_text}"
    );
    let detect_json = parse_json_stdout(&detect_json_out, "agent detect --json");
    assert_eq!(detect_json["schema"], 1);
    assert_eq!(detect_json["command"], "agent-detect");
    let detected = detect_json["data"]["detected"]
        .as_array()
        .expect("detected array");
    assert_eq!(
        detected.len(),
        1,
        "expected only the temp-HOME OpenCode installation: {detect_json}"
    );
    assert_eq!(detected[0]["agent"], "opencode");
    assert_eq!(detected[0]["installation"]["id"], "opencode");
    let config_paths = detected[0]["installation"]["config_paths"]
        .as_array()
        .expect("config_paths array");
    assert!(
        config_paths
            .iter()
            .filter_map(Value::as_str)
            .any(|p| p.contains("opencode.jsonc")),
        "detected config path should point at opencode.jsonc: {detect_json}"
    );

    let detect_human = run_umr(&home, &registry, &["agent", "detect"]);
    assert_ok(&detect_human, "agent detect");
    let detect_human_out = stdout_of(&detect_human);
    assert!(
        detect_human_out.contains("opencode:"),
        "unexpected agent detect stdout: {detect_human_out}"
    );
    assert!(detect_human_out.contains("opencode.jsonc"));

    let inspect = run_umr(&home, &registry, &["agent", "inspect", "opencode"]);
    assert_ok(&inspect, "agent inspect opencode");
    let inspect_out = stdout_of(&inspect);
    assert!(
        inspect_out.contains("agent inspect (read-only"),
        "unexpected agent inspect stdout: {inspect_out}"
    );
    assert!(
        inspect_out.contains("detected: 1 installation config(s)"),
        "unexpected agent inspect detection line: {inspect_out}"
    );
    assert!(
        inspect_out.contains("acme"),
        "agent inspect should list the acme provider: {inspect_out}"
    );
    assert!(
        !inspect_out.contains("sk-agent-inspect-secret-value"),
        "agent inspect must never print a literal secret value: {inspect_out}"
    );

    // Read-only: config untouched and no registry was created.
    assert_eq!(
        std::fs::read(&opencode_config).expect("read config after"),
        config_before,
        "detection/inspection must not modify the agent config"
    );
    assert!(
        !registry.exists(),
        "agent detect/inspect must not create a registry at {}",
        registry.display()
    );
}

// ---------------------------------------------------------------------------
// 7. `local check` offline behaviour
// ---------------------------------------------------------------------------

#[test]
fn local_check_offline_skips_unreachable_server_without_hanging() {
    let dir = TestDir::new("local-check");
    let home = dir.home();
    let registry = dir.path().join("registry.jsonc");
    write_file(&registry, minimal_registry_json());
    let registry_before = std::fs::read(&registry).expect("read registry before");

    // Pick a loopback port that is certainly closed: bind an ephemeral port
    // (immediate connection refusal rather than a connect timeout).
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    let addr = listener.local_addr().expect("ephemeral addr");
    drop(listener);
    let url = format!("http://{addr}");

    let start = Instant::now();
    let out = run_umr(&home, &registry, &["local", "check", "--url", &url]);
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(5),
        "local check on a closed loopback port took {elapsed:?} (must not hang)"
    );
    assert_ok(&out, "local check (closed port)");
    let stderr = stderr_of(&out);
    assert!(
        stderr.contains("skipping") && stderr.contains(&url),
        "expected a skip notice for {url}, got stderr: {stderr}"
    );
    let stdout = stdout_of(&out);
    assert!(
        stdout.contains("no reachable local servers found"),
        "expected the no-reachable-servers line, got stdout: {stdout}"
    );
    assert_eq!(
        std::fs::read(&registry).expect("read registry after"),
        registry_before,
        "local check must not modify the registry"
    );
}

// ---------------------------------------------------------------------------
// 8. `serve` smoke test
// ---------------------------------------------------------------------------

#[cfg(any(unix, windows))]
use std::io::{Read, Write};

#[cfg(any(unix, windows))]
struct ChildGuard {
    child: Option<std::process::Child>,
}

#[cfg(any(unix, windows))]
impl ChildGuard {
    fn new(child: std::process::Child) -> Self {
        Self { child: Some(child) }
    }

    /// Poll for early exit; returns the status if the child already exited.
    fn exited(&mut self) -> Option<std::process::ExitStatus> {
        let child = self.child.as_mut()?;
        child.try_wait().ok().flatten()
    }

    /// Kill (optionally) and reap the child, returning its captured output.
    fn finish(&mut self, kill: bool) -> Option<Output> {
        let mut child = self.child.take()?;
        if kill {
            let _ = child.kill();
        }
        child.wait_with_output().ok()
    }
}

#[cfg(any(unix, windows))]
impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[cfg(any(unix, windows))]
fn free_loopback_port() -> u16 {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).expect("bind ephemeral port");
    let port = listener.local_addr().expect("ephemeral addr").port();
    drop(listener);
    port
}

#[test]
#[cfg(any(unix, windows))]
fn serve_smoke_responds_to_v1_models() {
    let dir = TestDir::new("serve");
    let home = dir.home();
    let registry = dir.path().join("registry.jsonc");
    // `init` seeds the sample registry (providers/models/deployments), so the
    // models response has non-empty data as well as the expected list envelope.
    assert_ok(&run_umr(&home, &registry, &["init"]), "init");

    let port = free_loopback_port();
    let port_arg = port.to_string();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_umr"));
    cmd.env("HOME", &home)
        .env("USERPROFILE", &home)
        .env_remove("UMR_CONFIG")
        .arg("--registry")
        .arg(&registry)
        .args(["serve", "--host", "127.0.0.1", "--port", &port_arg])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let child = cmd.spawn().expect("spawn umr serve");
    let mut guard = ChildGuard::new(child);

    // Poll for the listener for at most ~5 seconds with short sleeps.
    let deadline = Instant::now() + Duration::from_secs(5);
    let addr = std::net::SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = None;
    while Instant::now() < deadline {
        if let Some(status) = guard.exited() {
            let stderr = guard
                .finish(false)
                .map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
                .unwrap_or_default();
            panic!("umr serve exited early before listening ({status:?}); stderr: {stderr}");
        }
        match std::net::TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
            Ok(s) => {
                stream = Some(s);
                break;
            }
            Err(_) => std::thread::sleep(Duration::from_millis(25)),
        }
    }
    let mut stream = match stream {
        Some(s) => s,
        None => {
            let _ = guard.finish(true);
            panic!("umr serve did not accept connections on 127.0.0.1:{port} within 5s");
        }
    };

    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .expect("set read timeout");
    stream
        .set_write_timeout(Some(Duration::from_secs(3)))
        .expect("set write timeout");
    stream
        .write_all(b"GET /v1/models HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n")
        .expect("write HTTP request");
    stream.flush().expect("flush HTTP request");

    let mut response = Vec::new();
    stream
        .read_to_end(&mut response)
        .expect("read HTTP response");
    drop(stream);

    // Always stop the child before asserting on the response.
    let child_output = guard.finish(true);
    if let Some(out) = &child_output {
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.is_empty(), "umr serve wrote to stderr: {stderr}");
    }

    let text = String::from_utf8_lossy(&response).into_owned();
    assert!(
        text.starts_with("HTTP/1.1 200"),
        "expected an HTTP 200 response, got: {text}"
    );
    let (head, body) = text
        .split_once("\r\n\r\n")
        .unwrap_or_else(|| panic!("response missing header/body separator: {text}"));
    assert!(
        head.to_ascii_lowercase()
            .contains("content-type: application/json"),
        "expected JSON content type, got headers: {head}"
    );
    assert!(body.contains("\"object\""), "body missing object: {body}");
    assert!(body.contains("\"list\""), "body missing list: {body}");
    let body_json: Value = serde_json::from_str(body)
        .unwrap_or_else(|e| panic!("body is not valid JSON: {e}\n{body}"));
    assert_eq!(body_json["object"], "list");
    assert!(
        body_json["data"].is_array(),
        "expected a data array: {body}"
    );
}
