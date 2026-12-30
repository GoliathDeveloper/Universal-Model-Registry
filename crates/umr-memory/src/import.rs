//! Stage 1 ArcadeDB import path (JSONL/JSON trajectory records, SQL upserts).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::{json, Value};
use umr_core::registry::ArcadedbSettings;
use umr_secrets::SecretStoreBackend;

use crate::catalog::DEFAULT_SOURCE_ID;
use crate::client::ArcadedbClient;
use crate::error::MemoryError;
use crate::schema::{ensure_source, migrate};
use crate::sha256::sha256_hex;
use crate::util::{is_valid_rid, result_rows, row_rid};

/// Import options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportOptions {
    /// Auto-run pending migrations before importing (default true).
    pub auto_migrate: bool,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self { auto_migrate: true }
    }
}

/// Summary of an import run.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct ImportReport {
    /// Number of files considered.
    pub files: usize,
    /// Number of trajectory records parsed.
    pub trajectories: usize,
    /// Records inserted as new Trajectory vertices.
    pub inserted: usize,
    /// Existing records updated because content changed.
    pub updated: usize,
    /// Existing records skipped (identical content hash).
    pub skipped: usize,
    /// Records that failed validation or backend write.
    pub failed: usize,
    /// Non-fatal warnings (unknown sources, etc.).
    pub warnings: Vec<String>,
    /// Errors (redacted server messages / parse errors).
    pub errors: Vec<String>,
}

/// Normalized input trajectory record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NormalizedTrajectory {
    pub agent: String,
    pub project: String,
    pub session_id: String,
    pub task_id: String,
    pub source_id: String,
    pub outcome: String,
    pub teacher_or_model: Option<String>,
    pub harness: Option<String>,
    pub step_count: u32,
    pub instruction_snippet: Option<String>,
    pub text_snippet: Option<String>,
    pub trust: String,
    pub recorded_at: String,
    pub steps: Vec<NormalizedStep>,
}

/// Normalized step record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NormalizedStep {
    pub idx: u32,
    pub role: String,
    pub text_snippet: String,
}

/// `true` when a path looks like a raw agent session-log directory/file and
/// therefore triggers the Stage-1 unredacted-import confirmation warning.
pub fn looks_unredacted_log(path: &Path) -> bool {
    let text = path.to_string_lossy().to_ascii_lowercase();
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_ascii_lowercase())
        .unwrap_or_default();
    text.split(['/', '\\'])
        .any(|part| part == "sessions" || part == "session-state")
        || file_name.ends_with(".log")
        || file_name.starts_with("session")
}

/// Import one or more files/directories into the configured ArcadeDB database.
pub fn import_paths(
    settings: &ArcadedbSettings,
    secrets: &dyn SecretStoreBackend,
    paths: &[PathBuf],
    options: ImportOptions,
) -> Result<ImportReport, MemoryError> {
    if paths.is_empty() {
        return Err(MemoryError::Validation(
            "at least one input path is required".to_string(),
        ));
    }
    let client = ArcadedbClient::from_settings(settings, secrets)?;
    if options.auto_migrate {
        migrate(settings, secrets, false)?;
    }
    let mut report = ImportReport::default();
    let mut records: Vec<NormalizedTrajectory> = Vec::new();
    for path in paths {
        let files = collect_input_files(path)?;
        for file in files {
            report.files += 1;
            let text = std::fs::read_to_string(&file)
                .map_err(|err| MemoryError::Io(format!("cannot read {}: {err}", file.display())))?;
            let parsed = parse_input_text(&text, &file);
            report.warnings.extend(parsed.warnings);
            report.errors.extend(parsed.errors);
            report.failed += parsed.failed;
            records.extend(parsed.records);
        }
    }
    report.trajectories = records.len();
    for record in records {
        match upsert_trajectory(&client, &record, &mut report.warnings) {
            Ok(TrajectoryOutcome::Inserted) => report.inserted += 1,
            Ok(TrajectoryOutcome::Updated) => report.updated += 1,
            Ok(TrajectoryOutcome::Skipped) => report.skipped += 1,
            Err(err) => {
                report.failed += 1;
                report.errors.push(format!(
                    "trajectory {}:{}:{}: {}",
                    record.agent, record.project, record.session_id, err
                ));
            }
        }
    }
    Ok(report)
}

fn collect_input_files(path: &Path) -> Result<Vec<PathBuf>, MemoryError> {
    if path.is_file() {
        return Ok(vec![path.to_path_buf()]);
    }
    if !path.is_dir() {
        return Err(MemoryError::Io(format!(
            "input path does not exist: {}",
            path.display()
        )));
    }
    let mut files = Vec::new();
    collect_dir(path, &mut files)?;
    files.sort();
    Ok(files)
}

fn collect_dir(dir: &Path, out: &mut Vec<PathBuf>) -> Result<(), MemoryError> {
    let entries = std::fs::read_dir(dir)
        .map_err(|err| MemoryError::Io(format!("cannot read {}: {err}", dir.display())))?;
    for entry in entries {
        let entry = entry.map_err(|err| MemoryError::Io(err.to_string()))?;
        let path = entry.path();
        if path.is_dir() {
            collect_dir(&path, out)?;
        } else if is_supported_input(&path) {
            out.push(path);
        }
    }
    Ok(())
}

fn is_supported_input(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .as_deref(),
        Some("jsonl") | Some("json") | Some("ndjson") | Some("csv")
    )
}

#[derive(Debug, Default)]
struct ParseOutcome {
    records: Vec<NormalizedTrajectory>,
    warnings: Vec<String>,
    errors: Vec<String>,
    failed: usize,
}

fn parse_input_text(text: &str, path: &Path) -> ParseOutcome {
    let mut out = ParseOutcome::default();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        out.warnings
            .push(format!("{}: empty input file", path.display()));
        return out;
    }
    if path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.eq_ignore_ascii_case("csv"))
        .unwrap_or(false)
    {
        return parse_csv_input(text, path);
    }
    let mut values: Vec<(Option<usize>, Value)> = Vec::new();
    if trimmed.starts_with('[') {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(Value::Array(items)) => {
                for (i, item) in items.into_iter().enumerate() {
                    values.push((Some(i + 1), item));
                }
            }
            Ok(_) => {
                out.failed += 1;
                out.errors
                    .push(format!("{}: expected a JSON array", path.display()));
                return out;
            }
            Err(err) => {
                out.failed += 1;
                out.errors
                    .push(format!("{}: invalid JSON: {err}", path.display()));
                return out;
            }
        }
    } else if let Ok(value) = serde_json::from_str::<Value>(trimmed) {
        values.push((Some(1), value));
    } else {
        for (idx, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            match serde_json::from_str::<Value>(line) {
                Ok(value) => values.push((Some(idx + 1), value)),
                Err(err) => {
                    out.failed += 1;
                    out.errors.push(format!(
                        "{}:{}: invalid JSON: {err}",
                        path.display(),
                        idx + 1
                    ));
                }
            }
        }
    }
    for (line_no, value) in values {
        match normalize_trajectory(&value) {
            Ok(record) => out.records.push(record),
            Err(message) => {
                out.failed += 1;
                match line_no {
                    Some(line) => out
                        .errors
                        .push(format!("{}:{line}: {message}", path.display())),
                    None => out.errors.push(format!("{}: {message}", path.display())),
                }
            }
        }
    }
    out
}

fn parse_csv_input(text: &str, path: &Path) -> ParseOutcome {
    let mut out = ParseOutcome::default();
    let rows = parse_csv_rows(text);
    if rows.is_empty() {
        out.warnings
            .push(format!("{}: empty CSV input", path.display()));
        return out;
    }
    let headers: Vec<String> = rows[0]
        .iter()
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    for (row_idx, row) in rows.into_iter().enumerate().skip(1) {
        if row.iter().all(|cell| cell.trim().is_empty()) {
            continue;
        }
        let mut obj = serde_json::Map::new();
        for (col, header) in headers.iter().enumerate() {
            if header.is_empty() {
                continue;
            }
            let value = row.get(col).cloned().unwrap_or_default();
            if header == "steps" {
                if value.trim().is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(&value) {
                    Ok(steps) => {
                        obj.insert("steps".to_string(), steps);
                    }
                    Err(err) => {
                        out.failed += 1;
                        out.errors.push(format!(
                            "{}:{}: invalid JSON in 'steps' column: {err}",
                            path.display(),
                            row_idx + 1
                        ));
                    }
                }
            } else {
                obj.insert(header.clone(), Value::String(value));
            }
        }
        match normalize_trajectory(&Value::Object(obj)) {
            Ok(record) => out.records.push(record),
            Err(message) => {
                out.failed += 1;
                out.errors
                    .push(format!("{}:{}: {message}", path.display(), row_idx + 1));
            }
        }
    }
    out
}

fn parse_csv_rows(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if in_quotes {
            if ch == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(ch);
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() => in_quotes = true,
            ',' => {
                row.push(std::mem::take(&mut field));
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            '\n' => {
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            other => field.push(other),
        }
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(field);
        rows.push(row);
    }
    rows
}

fn normalize_trajectory(value: &Value) -> Result<NormalizedTrajectory, String> {
    let obj = value
        .as_object()
        .ok_or_else(|| "trajectory record must be a JSON object".to_string())?;
    let required = |name: &str| -> Result<String, String> {
        let text = obj
            .get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if text.is_empty() {
            Err(format!("field '{name}' must be a non-empty string"))
        } else {
            Ok(text.to_string())
        }
    };
    let optional = |name: &str| -> Option<String> {
        obj.get(name)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let agent = required("agent")?;
    let project = required("project")?;
    let session_id = required("session_id")?;
    let task_id = optional("task_id").unwrap_or_else(|| "default".to_string());
    let source_id = optional("source_id")
        .or_else(|| optional("source"))
        .unwrap_or_else(|| DEFAULT_SOURCE_ID.to_string());
    let outcome = normalize_outcome(optional("outcome").as_deref());
    let teacher_or_model = optional("teacher_or_model").or_else(|| optional("model"));
    let harness = optional("harness");
    let instruction_snippet = optional("instruction_snippet");
    let text_snippet = optional("text_snippet");
    // Missing timestamps stay empty (deterministic content hash / idempotency);
    // recency scoring treats an empty timestamp as 0 decay.
    let recorded_at = optional("recorded_at").unwrap_or_default();
    // Stage 1 ignores import-declared trust/license/allowed_use claims.
    let trust = "captured".to_string();
    let mut steps: Vec<NormalizedStep> = Vec::new();
    if let Some(raw_steps) = obj.get("steps") {
        let array = raw_steps
            .as_array()
            .ok_or_else(|| "field 'steps' must be an array".to_string())?;
        for (position, raw_step) in array.iter().enumerate() {
            let step = raw_step
                .as_object()
                .ok_or_else(|| format!("step {position} must be an object"))?;
            let idx = step
                .get("idx")
                .or_else(|| step.get("seq"))
                .and_then(Value::as_u64)
                .map(|v| v as u32)
                .unwrap_or(position as u32);
            let role = step
                .get("role")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_string();
            let text_snippet = step
                .get("text_snippet")
                .or_else(|| step.get("text"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            steps.push(NormalizedStep {
                idx,
                role,
                text_snippet,
            });
        }
    }
    steps.sort_by_key(|s| s.idx);
    for pair in steps.windows(2) {
        if pair[0].idx == pair[1].idx {
            return Err(format!("duplicate step idx {}", pair[0].idx));
        }
    }
    let step_count = steps.len() as u32;
    Ok(NormalizedTrajectory {
        agent,
        project,
        session_id,
        task_id,
        source_id,
        outcome,
        teacher_or_model,
        harness,
        step_count,
        instruction_snippet,
        text_snippet,
        trust,
        recorded_at,
        steps,
    })
}

fn normalize_outcome(raw: Option<&str>) -> String {
    let lower = raw.unwrap_or("").trim().to_ascii_lowercase();
    match lower.as_str() {
        "pass" | "passed" | "success" | "succeeded" | "ok" => "success".to_string(),
        "fail" | "failed" | "failure" | "error" => "failure".to_string(),
        "mixed" | "partial" | "partially" => "mixed".to_string(),
        _ => "unknown".to_string(),
    }
}

fn content_hash(record: &NormalizedTrajectory) -> String {
    let bytes = serde_json::to_vec(record).unwrap_or_default();
    sha256_hex(&bytes)
}

enum TrajectoryOutcome {
    Inserted,
    Updated,
    Skipped,
}

fn upsert_trajectory(
    client: &ArcadedbClient,
    record: &NormalizedTrajectory,
    warnings: &mut Vec<String>,
) -> Result<TrajectoryOutcome, MemoryError> {
    let hash = content_hash(record);
    let existing = client.query(
        "SELECT @rid, content_hash FROM Trajectory WHERE agent = :agent AND project = :project AND session_id = :session_id AND task_id = :task_id LIMIT 1",
        Some(json!({
            "agent": record.agent,
            "project": record.project,
            "session_id": record.session_id,
            "task_id": record.task_id,
        })),
        client.health_ms(),
    )?;
    let existing_row = result_rows(&existing).into_iter().next();
    let existing_hash = existing_row
        .as_ref()
        .and_then(|row| row.get("content_hash"))
        .and_then(Value::as_str)
        .map(str::to_string);
    let base_params = json!({
        "agent": record.agent,
        "project": record.project,
        "session_id": record.session_id,
        "task_id": record.task_id,
        "source_id": record.source_id,
        "outcome": record.outcome,
        "teacher_or_model": record.teacher_or_model,
        "harness": record.harness,
        "step_count": record.step_count,
        "instruction_snippet": record.instruction_snippet,
        "text_snippet": record.text_snippet,
        "trust": record.trust,
        "recorded_at": record.recorded_at,
        "content_hash": hash,
    });
    let mut outcome = TrajectoryOutcome::Skipped;
    if existing_row.is_none() {
        client.command_retry(
            "INSERT INTO Trajectory SET agent = :agent, project = :project, session_id = :session_id, task_id = :task_id, source_id = :source_id, outcome = :outcome, teacher_or_model = :teacher_or_model, harness = :harness, step_count = :step_count, instruction_snippet = :instruction_snippet, text_snippet = :text_snippet, trust = :trust, recorded_at = :recorded_at, content_hash = :content_hash",
            Some(base_params),
            client.batch_ms(),
        )?;
        outcome = TrajectoryOutcome::Inserted;
    } else if existing_hash.as_deref() != Some(hash.as_str()) {
        client.command_retry(
            "UPDATE Trajectory SET source_id = :source_id, outcome = :outcome, teacher_or_model = :teacher_or_model, harness = :harness, step_count = :step_count, instruction_snippet = :instruction_snippet, text_snippet = :text_snippet, trust = :trust, recorded_at = :recorded_at, content_hash = :content_hash WHERE agent = :agent AND project = :project AND session_id = :session_id AND task_id = :task_id",
            Some(base_params),
            client.batch_ms(),
        )?;
        outcome = TrajectoryOutcome::Updated;
    }
    let trajectory_lookup = client.query(
        "SELECT @rid FROM Trajectory WHERE agent = :agent AND project = :project AND session_id = :session_id AND task_id = :task_id LIMIT 1",
        Some(json!({
            "agent": record.agent,
            "project": record.project,
            "session_id": record.session_id,
            "task_id": record.task_id,
        })),
        client.health_ms(),
    )?;
    let trajectory_rid = result_rows(&trajectory_lookup)
        .into_iter()
        .find_map(|row| row_rid(&row))
        .ok_or_else(|| {
            MemoryError::Protocol("trajectory row not found after upsert".to_string())
        })?;

    let (source_rid, known_source) = ensure_source(client, &record.source_id)?;
    if !known_source {
        let warning = format!(
            "source '{}' is not in the trusted catalog; imported with allowed_use={{}}",
            record.source_id
        );
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }

    // Ensure steps exist and are up to date; create edges for newly inserted steps.
    let existing_steps = client.query(
        "SELECT @rid, idx FROM Step WHERE trajectory_id = :tid",
        Some(json!({"tid": trajectory_rid})),
        client.health_ms(),
    )?;
    let mut step_rids: BTreeMap<u32, String> = BTreeMap::new();
    for row in result_rows(&existing_steps) {
        if let (Some(idx), Some(rid)) = (
            row.get("idx").and_then(Value::as_u64).map(|v| v as u32),
            row_rid(&row),
        ) {
            step_rids.insert(idx, rid);
        }
    }
    for step in &record.steps {
        let existed = step_rids.contains_key(&step.idx);
        if existed {
            client.command_retry(
                "UPDATE Step SET role = :role, text_snippet = :text_snippet WHERE trajectory_id = :tid AND idx = :idx",
                Some(json!({
                    "tid": trajectory_rid,
                    "idx": step.idx,
                    "role": step.role,
                    "text_snippet": step.text_snippet,
                })),
                client.batch_ms(),
            )?;
        } else {
            client.command_retry(
                "INSERT INTO Step SET trajectory_id = :tid, idx = :idx, role = :role, text_snippet = :text_snippet",
                Some(json!({
                    "tid": trajectory_rid,
                    "idx": step.idx,
                    "role": step.role,
                    "text_snippet": step.text_snippet,
                })),
                client.batch_ms(),
            )?;
            let step_lookup = client.query(
                "SELECT @rid FROM Step WHERE trajectory_id = :tid AND idx = :idx LIMIT 1",
                Some(json!({"tid": trajectory_rid, "idx": step.idx})),
                client.health_ms(),
            )?;
            let rid = result_rows(&step_lookup)
                .into_iter()
                .find_map(|row| row_rid(&row))
                .ok_or_else(|| {
                    MemoryError::Protocol(format!("step {} not found after insert", step.idx))
                })?;
            step_rids.insert(step.idx, rid);
        }
    }
    // Edge creation is idempotent via ArcadeDB 26.12.1 `IF NOT EXISTS`
    // (also repairs partial edges left by an interrupted previous import).
    let mut previous: Option<(u32, String)> = None;
    for step in &record.steps {
        let Some(rid) = step_rids.get(&step.idx).cloned() else {
            continue;
        };
        if is_valid_rid(&trajectory_rid) && is_valid_rid(&rid) {
            client.command_retry(
                &format!("CREATE EDGE ran FROM {trajectory_rid} TO {rid} IF NOT EXISTS"),
                None,
                client.batch_ms(),
            )?;
        }
        if let Some((prev_idx, prev_rid)) = &previous {
            if is_valid_rid(prev_rid) && is_valid_rid(&rid) && prev_idx < &step.idx {
                client.command_retry(
                    &format!("CREATE EDGE next FROM {prev_rid} TO {rid} IF NOT EXISTS"),
                    None,
                    client.batch_ms(),
                )?;
            }
        }
        previous = Some((step.idx, rid));
    }
    if is_valid_rid(&trajectory_rid) && is_valid_rid(&source_rid) {
        client.command_retry(
            &format!("CREATE EDGE from_source FROM {trajectory_rid} TO {source_rid} IF NOT EXISTS"),
            None,
            client.batch_ms(),
        )?;
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn normalizes_record_and_forces_captured_trust() {
        let record = normalize_trajectory(&json!({
            "agent": "pi",
            "project": "demo",
            "session_id": "s1",
            "task_id": "t1",
            "source_id": "AgentTrove",
            "outcome": "PASS",
            "trust": "curated",
            "license": "MIT",
            "steps": [
                {"idx": 1, "role": "assistant", "text_snippet": "done"},
                {"idx": 0, "role": "user", "text_snippet": "fix bug"}
            ]
        }))
        .expect("normalize");
        assert_eq!(record.outcome, "success");
        assert_eq!(record.trust, "captured");
        assert_eq!(record.step_count, 2);
        assert_eq!(record.steps[0].idx, 0);
        assert_eq!(record.steps[1].idx, 1);
        assert!(record.recorded_at.is_empty());
    }

    #[test]
    fn rejects_missing_required_fields_and_duplicate_step_idx() {
        assert!(normalize_trajectory(&json!({"agent": "pi"})).is_err());
        let err = normalize_trajectory(&json!({
            "agent": "pi",
            "project": "p",
            "session_id": "s",
            "steps": [
                {"idx": 0, "text_snippet": "a"},
                {"idx": 0, "text_snippet": "b"}
            ]
        }))
        .unwrap_err();
        assert!(err.contains("duplicate step idx"));
    }

    #[test]
    fn parses_csv_with_quoted_fields_and_steps_json() {
        let text = concat!(
            "agent,project,session_id,task_id,source_id,outcome,instruction_snippet,steps\n",
            r#"pi,demo,csv-s1,csv-t1,AgentTrove,pass,"fix, flaky","[{""idx"":0,""role"":""user"",""text_snippet"":""hi""}]""#,
            "\n",
            "pi,demo,csv-s2,csv-t2,AgentTrove,fail,broken,\n"
        );
        let parsed = parse_input_text(text, Path::new("traj.csv"));
        assert_eq!(parsed.records.len(), 2, "{:?}", parsed.errors);
        assert_eq!(parsed.failed, 0);
        assert_eq!(
            parsed.records[0].instruction_snippet.as_deref(),
            Some("fix, flaky")
        );
        assert_eq!(parsed.records[0].steps.len(), 1);
        assert_eq!(parsed.records[1].outcome, "failure");
    }

    #[test]
    fn parses_jsonl_and_reports_malformed_lines() {
        let text = concat!(
            r#"{"agent":"pi","project":"p","session_id":"s1","steps":[{"idx":0,"text_snippet":"a"}]}"#,
            "\n",
            "not json\n",
            r#"{"agent":"pi","project":"p","session_id":"s2"}"#,
            "\n"
        );
        let parsed = parse_input_text(text, Path::new("fixture.jsonl"));
        assert_eq!(parsed.records.len(), 2);
        assert_eq!(parsed.failed, 1);
        assert_eq!(parsed.errors.len(), 1);
    }
}
