use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};
use umr_core::registry::{ArcadedbSettings, ArcadedbTimeouts};
use umr_core::secret::{SecretRef, SecretStore};
use umr_memory::{check_status, import_paths, migrate, query_memory, ImportOptions};
use umr_secrets::{InMemorySecretStore, SecretStoreBackend};

#[derive(Default)]
struct FakeState {
    db_exists: bool,
    auth_fail: bool,
    delay_query_ms: u64,
    commands: Vec<String>,
    trajectories: Vec<Value>,
    steps: Vec<Value>,
    sources: Vec<Value>,
    meta: Option<Value>,
    fulltext_step_rows: Vec<Value>,
    fulltext_traj_rows: Vec<Value>,
    traversal_rows: Vec<Value>,
    queried_sql: Vec<String>,
    fail_once_contains: Option<String>,
    next_rid: u64,
}

impl FakeState {
    fn next_rid(&mut self) -> String {
        self.next_rid += 1;
        format!("#10:{}", self.next_rid)
    }
}

struct FakeArcadeDb {
    base_url: String,
    state: Arc<Mutex<FakeState>>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl FakeArcadeDb {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake server");
        listener.set_nonblocking(true).expect("nonblocking");
        let addr = listener.local_addr().expect("addr");
        let state = Arc::new(Mutex::new(FakeState::default()));
        let stop = Arc::new(AtomicBool::new(false));
        let thread_state = Arc::clone(&state);
        let thread_stop = Arc::clone(&stop);
        let handle = std::thread::spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        let _ = stream.set_nonblocking(false);
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
                        if let Some((method, path, body)) = read_http(&mut stream) {
                            let (status, response) =
                                handle_request(&thread_state, &method, &path, &body);
                            let body_text = response.to_string();
                            let reason = if status == 200 { "OK" } else { "Error" };
                            let head = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body_text.len()
                            );
                            let _ = stream.write_all(head.as_bytes());
                            let _ = stream.write_all(body_text.as_bytes());
                            let _ = stream.flush();
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            base_url: format!("http://{addr}"),
            state,
            stop,
            handle: Some(handle),
        }
    }

    fn settings(&self) -> ArcadedbSettings {
        ArcadedbSettings {
            enabled: true,
            base_url: self.base_url.clone(),
            database: "umr_experience".to_string(),
            username: "root".to_string(),
            password_ref: SecretRef::keychain("arcadedb"),
            timeouts: ArcadedbTimeouts {
                health_ms: 1000,
                query_ms: 250,
                batch_ms: 10000,
            },
            max_connections: 2,
        }
    }
}

impl Drop for FakeArcadeDb {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn read_http(stream: &mut TcpStream) -> Option<(String, String, String)> {
    let mut buf = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end;
    loop {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            return None;
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = find_subslice(&buf, b"\r\n\r\n") {
            header_end = pos + 4;
            break;
        }
        if buf.len() > 128 * 1024 {
            return None;
        }
    }
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let mut lines = head.lines();
    let first = lines.next()?;
    let mut parts = first.split_whitespace();
    let method = parts.next()?.to_string();
    let path = parts.next()?.to_string();
    let mut content_length = 0usize;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            if k.eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = buf[header_end..].to_vec();
    while body.len() < content_length {
        let n = stream.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&tmp[..n]);
    }
    body.truncate(content_length);
    Some((method, path, String::from_utf8_lossy(&body).to_string()))
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn ok(rows: Vec<Value>) -> (u16, Value) {
    (200, json!({"result": rows, "count": rows.len()}))
}

fn err(status: u16, message: &str) -> (u16, Value) {
    (status, json!({"error": message}))
}

fn params_of(body: &Value) -> Value {
    body.get("params").cloned().unwrap_or_else(|| json!({}))
}

fn p_str(params: &Value, key: &str) -> String {
    params
        .get(key)
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string()
}

fn p_u64(params: &Value, key: &str) -> u64 {
    params.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn matches_trajectory(row: &Value, params: &Value) -> bool {
    p_str(params, "agent").is_empty()
        || (row.get("agent").and_then(Value::as_str) == Some(&p_str(params, "agent"))
            && row.get("project").and_then(Value::as_str) == Some(&p_str(params, "project"))
            && row.get("session_id").and_then(Value::as_str) == Some(&p_str(params, "session_id"))
            && row.get("task_id").and_then(Value::as_str) == Some(&p_str(params, "task_id")))
}

fn handle_request(
    state: &Arc<Mutex<FakeState>>,
    method: &str,
    path: &str,
    raw_body: &str,
) -> (u16, Value) {
    let mut guard = match state.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    };
    if guard.auth_fail {
        return (401, json!({"error": "unauthorized"}));
    }
    if path == "/api/v1/server" && method == "GET" {
        return (200, json!({"version": "26.12.1"}));
    }
    let body: Value = serde_json::from_str(raw_body).unwrap_or_else(|_| json!({}));
    if path == "/api/v1/server" && method == "POST" {
        let command = body.get("command").and_then(Value::as_str).unwrap_or("");
        if command.starts_with("create database") {
            guard.db_exists = true;
            return ok(vec![
                json!({"operation": "create database", "created": true}),
            ]);
        }
        return err(400, "unsupported server command");
    }
    if !guard.db_exists {
        return err(404, "Database 'umr_experience' not found");
    }
    if path.contains("/query/") && guard.delay_query_ms > 0 {
        let delay = guard.delay_query_ms;
        drop(guard);
        std::thread::sleep(Duration::from_millis(delay));
        guard = match state.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
    }
    let sql = body.get("command").and_then(Value::as_str).unwrap_or("");
    let params = params_of(&body);
    guard.queried_sql.push(sql.to_string());
    if let Some(needle) = guard.fail_once_contains.clone() {
        if sql.contains(&needle) {
            guard.fail_once_contains = None;
            return err(500, "injected transient failure");
        }
    }
    let is_query = path.contains("/query/");
    let _ = is_query;
    if sql.starts_with("CREATE ")
        || sql.starts_with("INSERT INTO Meta")
        || sql.starts_with("UPDATE Meta")
    {
        if sql.contains("Meta") {
            let version = params
                .get("schema_version")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32;
            let applied = params
                .get("applied_steps")
                .and_then(Value::as_str)
                .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                .unwrap_or_default();
            guard.meta = Some(json!({
                "@rid": "#meta:1",
                "schema_version": version,
                "applied_steps": applied,
            }));
        }
        return ok(vec![json!({"created": true})]);
    }
    if sql.starts_with("SELECT 1 AS ok") {
        return ok(vec![json!({"ok": 1})]);
    }
    if sql.starts_with("SELECT schema_version, applied_steps FROM Meta") {
        let rows = guard.meta.clone().map(|m| vec![m]).unwrap_or_default();
        return ok(rows);
    }
    if sql.starts_with("SELECT schema_version FROM Meta") {
        let rows = guard
            .meta
            .as_ref()
            .map(|m| vec![json!({"schema_version": m.get("schema_version")})])
            .unwrap_or_default();
        return ok(rows);
    }
    if sql.starts_with("SELECT @rid FROM Meta") {
        let rows = guard
            .meta
            .as_ref()
            .map(|m| vec![json!({"@rid": m.get("@rid")})])
            .unwrap_or_default();
        return ok(rows);
    }
    if sql.starts_with("SELECT count(*) AS n FROM ") {
        let type_name = sql.rsplit(' ').next().unwrap_or("");
        let count = match type_name {
            "Trajectory" => guard.trajectories.len(),
            "Step" => guard.steps.len(),
            "Source" => guard.sources.len(),
            _ => 0,
        };
        return ok(vec![json!({"n": count as u64})]);
    }
    if sql.contains("TRAVERSE both('same_task_family')") {
        return ok(guard.traversal_rows.clone());
    }
    if sql.contains("FROM Step WHERE SEARCH_FIELDS") {
        return ok(guard.fulltext_step_rows.clone());
    }
    if sql.contains("FROM Trajectory WHERE SEARCH_FIELDS") {
        return ok(guard.fulltext_traj_rows.clone());
    }
    if sql.starts_with(
        "SELECT outcome, source_id, recorded_at, project, task_id FROM Trajectory WHERE @rid =",
    ) {
        let rid = sql
            .rsplit_once('=')
            .map(|(_, tail)| tail.split_whitespace().next().unwrap_or("").to_string())
            .unwrap_or_default();
        let rows: Vec<Value> = guard
            .trajectories
            .iter()
            .filter(|row| row.get("@rid").and_then(Value::as_str) == Some(rid.as_str()))
            .map(|row| {
                json!({
                    "outcome": row.get("outcome"),
                    "source_id": row.get("source_id"),
                    "recorded_at": row.get("recorded_at"),
                    "project": row.get("project"),
                    "task_id": row.get("task_id"),
                })
            })
            .collect();
        return ok(rows);
    }
    if sql.starts_with("SELECT @rid, content_hash FROM Trajectory") {
        let rows: Vec<Value> = guard
            .trajectories
            .iter()
            .filter(|row| matches_trajectory(row, &params))
            .map(|row| {
                json!({
                    "@rid": row.get("@rid"),
                    "content_hash": row.get("content_hash"),
                })
            })
            .collect();
        return ok(rows);
    }
    if sql.starts_with("UPDATE Trajectory SET") {
        for row in &mut guard.trajectories {
            if matches_trajectory(row, &params) {
                if let (Some(obj), Some(p)) = (row.as_object_mut(), params.as_object()) {
                    for (k, v) in p {
                        obj.insert(k.clone(), v.clone());
                    }
                }
            }
        }
        return ok(vec![json!({"updated": 1})]);
    }
    if sql.starts_with("INSERT INTO Trajectory SET") {
        let rid = guard.next_rid();
        let mut row = params.clone();
        if let Some(obj) = row.as_object_mut() {
            obj.insert("@rid".to_string(), json!(rid));
        }
        guard.trajectories.push(row);
        return ok(vec![json!({"@rid": rid})]);
    }
    if sql.starts_with("SELECT @rid FROM Trajectory WHERE") {
        let rows: Vec<Value> = guard
            .trajectories
            .iter()
            .filter(|row| matches_trajectory(row, &params))
            .filter_map(|row| row.get("@rid").map(|rid| json!({"@rid": rid})))
            .collect();
        return ok(rows);
    }
    if sql.starts_with("SELECT @rid, idx FROM Step WHERE trajectory_id") {
        let tid = p_str(&params, "tid");
        let rows: Vec<Value> = guard
            .steps
            .iter()
            .filter(|row| row.get("trajectory_id").and_then(Value::as_str) == Some(tid.as_str()))
            .map(|row| json!({"@rid": row.get("@rid"), "idx": row.get("idx")}))
            .collect();
        return ok(rows);
    }
    if sql.starts_with("UPDATE Step SET") {
        let tid = p_str(&params, "tid");
        let idx = p_u64(&params, "idx");
        for row in &mut guard.steps {
            if row.get("trajectory_id").and_then(Value::as_str) == Some(tid.as_str())
                && row.get("idx").and_then(Value::as_u64) == Some(idx)
            {
                if let Some(obj) = row.as_object_mut() {
                    obj.insert(
                        "role".to_string(),
                        params.get("role").cloned().unwrap_or(Value::Null),
                    );
                    obj.insert(
                        "text_snippet".to_string(),
                        params.get("text_snippet").cloned().unwrap_or(Value::Null),
                    );
                }
            }
        }
        return ok(vec![json!({"updated": 1})]);
    }
    if sql.starts_with("INSERT INTO Step SET") {
        let rid = guard.next_rid();
        let row = json!({
            "@rid": rid,
            "trajectory_id": params.get("tid"),
            "idx": params.get("idx"),
            "role": params.get("role"),
            "text_snippet": params.get("text_snippet"),
        });
        guard.steps.push(row);
        return ok(vec![json!({"@rid": rid})]);
    }
    if sql.starts_with("SELECT @rid FROM Step WHERE trajectory_id") {
        let tid = p_str(&params, "tid");
        let idx = p_u64(&params, "idx");
        let rows: Vec<Value> = guard
            .steps
            .iter()
            .filter(|row| {
                row.get("trajectory_id").and_then(Value::as_str) == Some(tid.as_str())
                    && row.get("idx").and_then(Value::as_u64) == Some(idx)
            })
            .filter_map(|row| row.get("@rid").map(|rid| json!({"@rid": rid})))
            .collect();
        return ok(rows);
    }
    if sql.starts_with("SELECT license, allowed_use FROM Source") {
        let name = p_str(&params, "name");
        let rows: Vec<Value> = guard
            .sources
            .iter()
            .filter(|row| row.get("name").and_then(Value::as_str) == Some(name.as_str()))
            .map(|row| {
                json!({
                    "license": row.get("license"),
                    "allowed_use": row.get("allowed_use"),
                })
            })
            .collect();
        return ok(rows);
    }
    if sql.starts_with("SELECT @rid FROM Source WHERE name") {
        let name = p_str(&params, "name");
        let rows: Vec<Value> = guard
            .sources
            .iter()
            .filter(|row| row.get("name").and_then(Value::as_str) == Some(name.as_str()))
            .filter_map(|row| row.get("@rid").map(|rid| json!({"@rid": rid})))
            .collect();
        return ok(rows);
    }
    if sql.starts_with("UPDATE Source SET") || sql.starts_with("INSERT INTO Source SET") {
        let name = p_str(&params, "name");
        if let Some(existing) = guard
            .sources
            .iter_mut()
            .find(|row| row.get("name").and_then(Value::as_str) == Some(name.as_str()))
        {
            if let (Some(obj), Some(p)) = (existing.as_object_mut(), params.as_object()) {
                for (k, v) in p {
                    obj.insert(k.clone(), v.clone());
                }
            }
        } else {
            let rid = guard.next_rid();
            let mut row = params.clone();
            if let Some(obj) = row.as_object_mut() {
                obj.insert("@rid".to_string(), json!(rid));
                obj.insert("name".to_string(), json!(name));
            }
            guard.sources.push(row);
        }
        return ok(vec![json!({"updated": 1})]);
    }
    if sql.starts_with("CREATE EDGE") {
        return ok(vec![json!({"created": 1})]);
    }
    guard.commands.push(sql.to_string());
    err(400, &format!("unsupported fake SQL: {sql}"))
}

fn store() -> InMemorySecretStore {
    let store = InMemorySecretStore::new();
    store
        .write(SecretStore::Keychain, "umr/arcadedb", "test-password")
        .expect("store secret");
    store
}

fn temp_file(name: &str, text: &str) -> (PathBuf, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "umr-memory-test-{}-{}-{}",
        std::process::id(),
        name,
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join(name);
    std::fs::write(&file, text).unwrap();
    (dir, file)
}

#[test]
fn status_disabled_and_validation_errors() {
    let store = InMemorySecretStore::new();
    let disabled = ArcadedbSettings::default();
    let status = check_status(&disabled, &store);
    assert_eq!(status.state, "disabled");

    let mut invalid = disabled.clone();
    invalid.enabled = true;
    invalid.base_url = "http://192.168.1.2:2480".to_string();
    let status = check_status(&invalid, &store);
    assert_eq!(status.state, "config-error");
    assert!(status.message.unwrap().contains("loopback"));

    let mut secret_missing = disabled;
    secret_missing.enabled = true;
    let status = check_status(&secret_missing, &store);
    assert_eq!(status.state, "secret-error");
}

#[test]
fn migrate_and_status_are_idempotent() {
    let fake = FakeArcadeDb::start();
    let store = store();
    let settings = fake.settings();

    let status = check_status(&settings, &store);
    assert_eq!(status.state, "db-missing");

    let err = migrate(&settings, &store, false).unwrap_err();
    assert_eq!(err.code(), "db-missing");

    let report = migrate(&settings, &store, true).expect("migrate with create-db");
    assert!(report.created_database);
    assert!(!report.already_current);
    assert_eq!(report.schema_version, umr_memory::CURRENT_SCHEMA_VERSION);
    assert_eq!(report.sources_seeded, 7);

    let status = check_status(&settings, &store);
    assert_eq!(status.state, "ok");
    assert_eq!(
        status.schema_version,
        Some(umr_memory::CURRENT_SCHEMA_VERSION)
    );
    assert_eq!(status.server_version.as_deref(), Some("26.12.1"));
    let counts = status.counts.expect("counts");
    assert_eq!(counts.sources, 7);

    let second = migrate(&settings, &store, false).expect("second migrate");
    assert!(second.already_current);
    assert_eq!(second.sources_seeded, 0);

    let mut state = fake.state.lock().unwrap();
    assert!(state
        .sources
        .iter()
        .any(|s| s.get("name").and_then(Value::as_str) == Some("AgentTrove")));
    state.auth_fail = true;
    drop(state);
    assert_eq!(check_status(&settings, &store).state, "auth-failed");
}

#[test]
fn status_server_unreachable_is_explicit() {
    let store = store();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    drop(listener);
    let settings = ArcadedbSettings {
        enabled: true,
        base_url: format!("http://{addr}"),
        password_ref: SecretRef::keychain("arcadedb"),
        timeouts: ArcadedbTimeouts {
            health_ms: 500,
            query_ms: 250,
            batch_ms: 10000,
        },
        ..ArcadedbSettings::default()
    };
    let status = check_status(&settings, &store);
    assert_eq!(status.state, "server-unreachable");
}

#[test]
fn import_is_idempotent_updates_on_change_and_query_returns_components() {
    let fake = FakeArcadeDb::start();
    let store = store();
    let settings = fake.settings();
    migrate(&settings, &store, true).expect("migrate");

    let input = concat!(
        r#"{"agent":"pi","project":"demo","session_id":"s1","task_id":"t1","source_id":"AgentTrove","outcome":"PASS","recorded_at":"2026-12-30T10:00:00Z","instruction_snippet":"fix flaky integration test","steps":[{"idx":0,"role":"user","text_snippet":"fix flaky test"},{"idx":1,"role":"assistant","text_snippet":"fixed test"}]}"#,
        "\n",
        r#"{"agent":"pi","project":"demo","session_id":"s2","task_id":"t2","source_id":"unknown/source","outcome":"FAIL","steps":[{"idx":0,"role":"user","text_snippet":"broken"}]}"#,
        "\n"
    );
    let (dir, file) = temp_file("trajectories.jsonl", input);

    let first = import_paths(
        &settings,
        &store,
        std::slice::from_ref(&file),
        ImportOptions::default(),
    )
    .expect("import");
    assert_eq!(first.files, 1);
    assert_eq!(first.trajectories, 2);
    assert_eq!(first.inserted, 2);
    assert_eq!(first.failed, 0);
    assert!(first.warnings.iter().any(|w| w.contains("unknown/source")));

    let second = import_paths(
        &settings,
        &store,
        std::slice::from_ref(&file),
        ImportOptions::default(),
    )
    .expect("re-import");
    assert_eq!(second.skipped, 2);
    assert_eq!(second.inserted, 0);
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(state.trajectories.len(), 2);
        assert_eq!(state.steps.len(), 3);
        assert_eq!(state.sources.len(), 8); // 7 catalog + unknown source
    }

    let changed = input.replace("fixed test", "fixed flaky test");
    std::fs::write(&file, changed).unwrap();
    let third = import_paths(&settings, &store, &[file], ImportOptions::default()).expect("update");
    assert_eq!(third.updated, 1);
    assert_eq!(third.skipped, 1);

    // Configure fake full-text query rows for Stage 1b query.
    {
        let mut state = fake.state.lock().unwrap();
        state.fulltext_step_rows = vec![json!({
            "rid": "#10:20",
            "trajectory_id": "#10:1",
            "idx": 0,
            "role": "user",
            "text_snippet": "fix flaky test",
            "score": 4.0,
            "source_id": "AgentTrove",
            "outcome": "success",
            "recorded_at": "2026-12-30T10:00:00Z",
            "project": "demo",
            "task_id": "t1"
        })];
        state.fulltext_traj_rows = vec![json!({
            "rid": "#10:1",
            "agent": "pi",
            "project": "demo",
            "session_id": "s1",
            "task_id": "t1",
            "instruction_snippet": "fix flaky integration test",
            "outcome": "success",
            "source_id": "AgentTrove",
            "recorded_at": "2026-12-30T10:00:00Z",
            "score": 2.0
        })];
        state.traversal_rows = vec![json!({
            "rid": "#10:3",
            "agent": "pi",
            "project": "demo",
            "session_id": "s3",
            "task_id": "t1",
            "instruction_snippet": "related graph neighbor",
            "outcome": "mixed",
            "source_id": "AgentTrove",
            "recorded_at": "2026-12-30T09:00:00Z"
        })];
    }
    let response = query_memory(&settings, &store, "fix flaky", 10).expect("query");
    assert!(!response.timed_out);
    assert_eq!(response.results.len(), 3);
    assert!(
        response.results.iter().any(|r| r.id == "#10:3"),
        "graph expansion should include traversal neighbor"
    );
    {
        let state = fake.state.lock().unwrap();
        assert!(state
            .queried_sql
            .iter()
            .any(|sql| sql.contains("MAXDEPTH 2") && sql.contains("TRAVERSE")));
    }
    let top = &response.results[0];
    assert_eq!(top.kind, "step");
    assert_eq!(top.source_id.as_deref(), Some("AgentTrove"));
    assert_eq!(top.license.as_deref(), Some("Apache-2.0"));
    assert_eq!(top.allowed_use, vec!["serve", "synth", "train"]);
    assert!(top.components.bm25_rel > 0.0 && top.components.bm25_rel <= 1.0);
    assert!(top.components.recency_decay >= 0.0 && top.components.recency_decay <= 1.0);
    assert!(top.score > 0.0);

    // Query timeout maps to timed_out response (not an error).
    {
        let mut state = fake.state.lock().unwrap();
        state.delay_query_ms = 600;
    }
    let settings_timeout = ArcadedbSettings {
        timeouts: ArcadedbTimeouts {
            health_ms: 1000,
            query_ms: 100,
            batch_ms: 10000,
        },
        ..settings.clone()
    };
    let timeout = query_memory(&settings_timeout, &store, "fix flaky", 10).expect("timeout query");
    assert!(timeout.timed_out);
    assert!(timeout.results.is_empty());

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn import_rerun_repairs_partial_record_after_failed_step_write() {
    let fake = FakeArcadeDb::start();
    let store = store();
    let settings = fake.settings();
    migrate(&settings, &store, true).expect("migrate");
    let input = r#"{"agent":"pi","project":"demo","session_id":"repair-s1","task_id":"repair-t1","source_id":"AgentTrove","outcome":"PASS","recorded_at":"2026-12-30T10:00:00Z","steps":[{"idx":0,"role":"user","text_snippet":"one"},{"idx":1,"role":"assistant","text_snippet":"two"}]}"#;
    let (_dir, file) = temp_file("repair.jsonl", &format!("{input}\n"));
    {
        let mut state = fake.state.lock().unwrap();
        state.fail_once_contains = Some("INSERT INTO Step SET".to_string());
    }
    let first = import_paths(
        &settings,
        &store,
        std::slice::from_ref(&file),
        ImportOptions::default(),
    )
    .expect("first import");
    assert_eq!(first.failed, 1);
    assert_eq!(first.inserted, 0);
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(state.trajectories.len(), 1);
        assert_eq!(state.steps.len(), 0);
    }
    let second =
        import_paths(&settings, &store, &[file], ImportOptions::default()).expect("repair import");
    assert_eq!(second.failed, 0);
    assert_eq!(second.skipped, 1);
    {
        let state = fake.state.lock().unwrap();
        assert_eq!(state.trajectories.len(), 1);
        assert_eq!(state.steps.len(), 2);
        assert!(
            state
                .queried_sql
                .iter()
                .filter(|sql| sql.contains("CREATE EDGE ran") && sql.contains("IF NOT EXISTS"))
                .count()
                >= 2
        );
    }
}

#[test]
fn import_reports_malformed_records_and_redaction_path_heuristic() {
    let fake = FakeArcadeDb::start();
    let store = store();
    let settings = fake.settings();
    migrate(&settings, &store, true).expect("migrate");

    let input = concat!(
        r#"{"agent":"pi","project":"demo","session_id":"s1"}"#,
        "\n",
        "not json\n",
        r#"{"agent":"pi"}"#,
        "\n"
    );
    let (_dir, file) = temp_file("bad.jsonl", input);
    let report =
        import_paths(&settings, &store, &[file], ImportOptions::default()).expect("import");
    assert_eq!(report.trajectories, 1);
    assert_eq!(report.inserted, 1);
    assert_eq!(report.failed, 2);
    assert!(report.errors.iter().any(|e| e.contains("invalid JSON")));
    assert!(umr_memory::looks_unredacted_log(std::path::Path::new(
        "/tmp/.pi/agent/sessions/project/s1.jsonl"
    )));
    assert!(!umr_memory::looks_unredacted_log(std::path::Path::new(
        "/tmp/fixtures/trajectories.jsonl"
    )));
}
