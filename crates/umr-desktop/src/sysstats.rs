//! Live system + serving statistics backing the tray submenus.
//!
//! Two independent halves:
//!
//! * **System Stats (macOS only)** — pure parsers for the output of read-only
//!   Apple system utilities (`vm_stat`, `sysctl`, `ps`, `ioreg`, `pmset`) plus
//!   thin collectors that shell out to those binaries. Collectors run only on
//!   the background tray refresh thread; every failure yields `None` / `—`,
//!   never a panic. Command choice (measured on an Apple M4 Pro):
//!   - memory: `sysctl -n hw.memsize hw.pagesize` (~2 ms) + `vm_stat` (~3 ms)
//!   - load avg / uptime / cores: `sysctl -n vm.loadavg`,
//!     `sysctl -n kern.boottime`, `sysctl -n hw.ncpu` (~2 ms each)
//!   - CPU usage: `ps -A -o %cpu=` (~11 ms) summed and divided by
//!     `hw.ncpu` (aggregate busy fraction, same scale as `top`'s
//!     `user + sys`, but ~30x faster than `top -l 1 -n 0 -stats cpu` at
//!     ~300 ms)
//!   - GPU: `ioreg -r -d 1 -w 0 -c IOAccelerator` (~25 ms, Apple Silicon
//!     `PerformanceStatistics` keys)
//!   - thermal: `pmset -g therm` (~10 ms; on hosts without a readable
//!     thermal warning/limit it yields `—`)
//!   Total ≈ 55–80 ms per refresh, comfortably inside the 2 s tick.
//!
//! * **Serving Stats (all platforms)** — parses the `GET /api/v1/stats`
//!   JSON value into the labels of the gateway usage submenu.
//!
//! All pure parsers/formatters are unit-tested with literal fixture strings
//! and never touch host commands.

use serde_json::Value;

// ---------------------------------------------------------------------------
// Formatters (pure, portable)
// ---------------------------------------------------------------------------

/// Format a byte count as decimal GB with one decimal place (`51.5 GB`).
pub fn format_bytes_gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
}

/// Compact human token/count format (`912.8K`, `1.2M`, `3.4B`).
pub fn format_human(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    let (value, suffix) = if n < 1_000_000 {
        (n as f64 / 1_000.0, "K")
    } else if n < 1_000_000_000 {
        (n as f64 / 1_000_000.0, "M")
    } else {
        (n as f64 / 1_000_000_000.0, "B")
    };
    format!("{value:.1}{suffix}")
}

/// Exact token/count format with thousands separators (`912,812`).
pub fn format_exact_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (idx, ch) in digits.chars().enumerate() {
        if idx > 0 && (digits.len() - idx) % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// `number_scale` desktop preference (`"higher"` | `"exact"`, default
/// `"higher"`) controlling how token/count figures are formatted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum NumberScale {
    /// Compact human suffix (`912.8K`).
    #[default]
    Higher,
    /// Exact digits with thousands separators (`912,812`).
    Exact,
}

impl NumberScale {
    /// Parse the preference string leniently; anything other than `"exact"`
    /// falls back to the default `"higher"`.
    pub fn from_pref(value: Option<&str>) -> Self {
        match value {
            Some("exact") => Self::Exact,
            _ => Self::Higher,
        }
    }

    /// Format a token/count figure according to the preference.
    pub fn format_count(self, n: u64) -> String {
        match self {
            Self::Higher => format_human(n),
            Self::Exact => format_exact_count(n),
        }
    }
}

/// Per-item visibility for the tray submenus (`tray_items` preference; each
/// flag defaults to `true` when absent or malformed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrayItems {
    pub cpu: bool,
    pub gpu: bool,
    pub memory: bool,
    pub serving: bool,
}

impl Default for TrayItems {
    fn default() -> Self {
        Self {
            cpu: true,
            gpu: true,
            memory: true,
            serving: true,
        }
    }
}

impl TrayItems {
    /// Parse a `tray_items` object leniently: missing or non-boolean flags
    /// keep their default (`true`).
    pub fn from_value(value: &Value) -> Self {
        let flag = |key: &str| value.get(key).and_then(Value::as_bool).unwrap_or(true);
        Self {
            cpu: flag("cpu"),
            gpu: flag("gpu"),
            memory: flag("memory"),
            serving: flag("serving"),
        }
    }
}

/// Label shown in place of a tray metric hidden via `tray_items`.
pub const HIDDEN_SERVING_LABEL: &str = "Serving stats hidden in Settings";

/// Format an estimated cost in USD with four decimal places (`$0.0021`).
pub fn format_cost(cost: f64) -> String {
    if !cost.is_finite() {
        return "$0.0000".to_string();
    }
    format!("${:.4}", cost)
}

// ---------------------------------------------------------------------------
// System stats parsers (pure, portable)
// ---------------------------------------------------------------------------

/// Memory breakdown in bytes derived from `vm_stat` page counts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemBreakdown {
    pub wired_bytes: u64,
    pub active_bytes: u64,
    pub compressed_bytes: u64,
    pub free_bytes: u64,
}

impl MemBreakdown {
    /// Bytes considered "used" by the tray summary: wired + active + compressed.
    pub fn total_used(&self) -> u64 {
        self.wired_bytes
            .saturating_add(self.active_bytes)
            .saturating_add(self.compressed_bytes)
    }
}

/// Apple Silicon GPU utilization and in-use memory from `ioreg`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuStats {
    /// `Device Utilization %` (0–100).
    pub utilization_pct: f32,
    /// `In use system memory` (or `Alloc system memory`) in bytes.
    pub mem_bytes: u64,
}

/// Parse `vm_stat` output into a byte breakdown. Missing lines/tokens fall
/// back to zero; multiplication saturates.
pub fn parse_vm_stat(text: &str, page_size: u64) -> MemBreakdown {
    fn page_count(text: &str, key: &str) -> u64 {
        text.lines()
            .find_map(|line| {
                let (name, rest) = line.split_once(':')?;
                if name.trim() != key {
                    return None;
                }
                rest.trim()
                    .trim_end_matches('.')
                    .parse::<u64>()
                    .ok()
            })
            .unwrap_or(0)
    }

    let pages = |key: &str| page_count(text, key).saturating_mul(page_size);
    MemBreakdown {
        wired_bytes: pages("Pages wired down"),
        active_bytes: pages("Pages active"),
        compressed_bytes: pages("Pages occupied by compressor"),
        free_bytes: pages("Pages free"),
    }
}

/// Parse two whitespace/newline separated `sysctl` numbers into
/// `(memsize_bytes, page_size_bytes)`.
pub fn parse_mem_sysctl(text: &str) -> Option<(u64, u64)> {
    let mut nums = text.split_whitespace().filter_map(|t| t.parse::<u64>().ok());
    let total = nums.next()?;
    let page = nums.next()?;
    Some((total, page))
}

/// Parse a `vm.loadavg` value like `{ 3.46 4.82 4.20 }`. Malformed input
/// yields `[0.0; 3]`.
pub fn parse_loadavg(text: &str) -> [f64; 3] {
    let mut out = [0.0; 3];
    let Some(inner) = text
        .split('{')
        .nth(1)
        .and_then(|s| s.split('}').next())
    else {
        return out;
    };
    let values: Vec<f64> = inner
        .split_whitespace()
        .take(3)
        .filter_map(|tok| tok.parse::<f64>().ok())
        .collect();
    if values.len() == 3 {
        out = [values[0], values[1], values[2]];
    }
    out
}

/// Parse the `sec = <epoch>` field of `sysctl -n kern.boottime`.
pub fn parse_boottime(text: &str) -> Option<i64> {
    let idx = text.find("sec")?;
    let after = &text[idx + 3..];
    let after = after.trim_start().strip_prefix('=')?.trim_start();
    let digits: String = after
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '-')
        .collect();
    digits.parse::<i64>().ok()
}

/// Format the uptime between boot and now (`2h 56m`, `3d 4h`, `12m`).
pub fn parse_uptime(boottime_secs: i64, now_secs: i64) -> String {
    let secs = now_secs.saturating_sub(boottime_secs).max(0) as u64;
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    let mins = (secs % 3_600) / 60;
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

/// Parse the `top -l 1` aggregate CPU usage line
/// (`CPU usage: 5.26% user, 8.77% sys, 85.96% idle`) into `user + sys` (%).
///
/// The live collector prefers the faster `ps` path ([`parse_ps_cpu_percent`]);
/// this parser is retained for fixture parity/tests and as a fallback format.
#[allow(dead_code)]
pub fn parse_cpu_percent(text: &str) -> Option<f32> {
    fn percent_for(line: &str, label: &str) -> Option<f32> {
        let mut prev = "";
        for tok in line.split_whitespace() {
            if tok.trim_end_matches(',') == label {
                return prev.trim_end_matches('%').parse::<f32>().ok();
            }
            prev = tok;
        }
        None
    }
    let line = text
        .lines()
        .find(|line| line.trim_start().starts_with("CPU usage:"))?;
    let user = percent_for(line, "user")?;
    let sys = percent_for(line, "sys")?;
    Some((user + sys).clamp(0.0, 100.0))
}

/// Sum the `%cpu` column of `ps -A -o %cpu=`. Empty/non-numeric output is
/// rejected (`None`).
pub fn parse_ps_cpu_sum(text: &str) -> Option<f64> {
    let mut any = false;
    let mut sum = 0.0;
    for line in text.lines() {
        let token = line.trim();
        if token.is_empty() {
            continue;
        }
        let value: f64 = token.parse().ok()?;
        sum += value;
        any = true;
    }
    any.then_some(sum)
}

/// Aggregate CPU busy percentage from `ps -A -o %cpu=` divided by core count,
/// clamped to 0–100.
pub fn parse_ps_cpu_percent(text: &str, ncpu: u32) -> Option<f32> {
    if ncpu == 0 {
        return None;
    }
    let sum = parse_ps_cpu_sum(text)?;
    Some((sum / f64::from(ncpu)).clamp(0.0, 100.0) as f32)
}

/// Find the first `<key><ws>=<ws><number>` occurrence and parse the number.
/// Handles both quoted ioreg keys (`"Device Utilization %"=11`) and plain
/// `pmset` keys (`CPU_Speed_Limit = 100`), skipping mentions of the key that
/// are not followed by `=` (e.g. IOReport channel-name strings).
fn numeric_after_key(text: &str, key: &str) -> Option<f64> {
    let mut offset = 0;
    while let Some(pos) = text[offset..].find(key) {
        let after = offset + pos + key.len();
        if let Some(rest) = text[after..].trim_start().strip_prefix('=') {
            let rest = rest.trim_start();
            let end = rest
                .find(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-' | '+')))
                .unwrap_or(rest.len());
            if let Ok(value) = rest[..end].parse::<f64>() {
                return Some(value);
            }
        }
        offset = after;
        if offset >= text.len() {
            break;
        }
    }
    None
}

/// Parse `ioreg -r -d 1 -w 0 -c IOAccelerator` output into GPU utilization
/// and in-use memory. Newer Apple Silicon reports `In use system memory`;
/// older drivers only `Alloc system memory` (both are byte values).
pub fn parse_ioreg_gpu(text: &str) -> Option<GpuStats> {
    let utilization = numeric_after_key(text, "\"Device Utilization %\"")? as f32;
    let mem_bytes = numeric_after_key(text, "\"In use system memory\"")
        .or_else(|| numeric_after_key(text, "\"Alloc system memory\""))
        .filter(|v| *v >= 0.0)
        .unwrap_or(0.0) as u64;
    Some(GpuStats {
        utilization_pct: utilization.clamp(0.0, 100.0),
        mem_bytes,
    })
}

/// Parse a thermal limit from `pmset -g therm` output (`CPU_Scheduler_Limit = 100`
/// / `CPU_Speed_Limit = 100`). Hosts that only print "No thermal warning level
/// has been recorded" yield `None`.
pub fn parse_thermal(text: &str) -> Option<String> {
    let limit = numeric_after_key(text, "CPU_Scheduler_Limit")
        .or_else(|| numeric_after_key(text, "CPU_Speed_Limit"))?;
    Some(format!("CPU limit {:.0}%", limit))
}

// ---------------------------------------------------------------------------
// System stats snapshot + labels
// ---------------------------------------------------------------------------

/// Raw collected system stats; every field is optional so a failing command
/// simply renders as `—`.
#[derive(Debug, Clone, Default)]
pub struct SystemSnapshot {
    pub cpu_pct: Option<f32>,
    pub cpu_cores: Option<u32>,
    pub loadavg: Option<[f64; 3]>,
    pub gpu: Option<GpuStats>,
    /// (page breakdown, total physical memory bytes)
    pub mem: Option<(MemBreakdown, u64)>,
    pub thermal: Option<String>,
    pub uptime: Option<String>,
}

/// Text labels for the `System Stats` submenu items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SystemLabels {
    pub cpu: String,
    pub gpu: String,
    pub mem: String,
    pub mem_detail: String,
    pub thermal: String,
    pub uptime: String,
}

impl SystemSnapshot {
    /// Render the six tray item labels with all items visible (pure; testable
    /// without host commands).
    #[cfg(test)]
    pub fn labels(&self) -> SystemLabels {
        self.labels_with_tray_items(&TrayItems::default())
    }

    /// Render the six tray item labels, replacing disabled System Stats items
    /// with a `hidden in Settings` placeholder. `thermal` and `uptime` are not
    /// controlled by `tray_items`; `memory = false` hides both `mem` and
    /// `mem_detail`.
    pub fn labels_with_tray_items(&self, items: &TrayItems) -> SystemLabels {
        let mut labels = self.compute_labels();
        if !items.cpu {
            labels.cpu = "CPU: hidden in Settings".to_string();
        }
        if !items.gpu {
            labels.gpu = "GPU: hidden in Settings".to_string();
        }
        if !items.memory {
            labels.mem = "Memory: hidden in Settings".to_string();
            labels.mem_detail = "Memory: hidden in Settings".to_string();
        }
        labels
    }

    fn compute_labels(&self) -> SystemLabels {
        // CPU: percentage, core count and load average, joined with ` · `.
        let mut cpu_parts: Vec<String> = Vec::new();
        match self.cpu_pct {
            Some(pct) => cpu_parts.push(format!("{pct:.1}%")),
            None => cpu_parts.push("—".to_string()),
        }
        if let Some(cores) = self.cpu_cores {
            cpu_parts.push(format!("{cores} cores"));
        }
        if let Some([l1, l5, l15]) = self.loadavg {
            cpu_parts.push(format!("load {l1:.2} {l5:.2} {l15:.2}"));
        }
        let cpu = format!("CPU: {}", cpu_parts.join(" · "));

        let gpu = match self.gpu {
            Some(gpu) => format!(
                "GPU: {:.0}% · {}",
                gpu.utilization_pct,
                format_bytes_gb(gpu.mem_bytes)
            ),
            None => "GPU: —".to_string(),
        };

        let (mem, mem_detail) = match self.mem {
            Some((breakdown, total)) => (
                format!(
                    "Memory: {} / {} used",
                    format_bytes_gb(breakdown.total_used()),
                    format_bytes_gb(total)
                ),
                format!(
                    "Wired {} · Active {} · Compressed {} · Free {}",
                    format_bytes_gb(breakdown.wired_bytes),
                    format_bytes_gb(breakdown.active_bytes),
                    format_bytes_gb(breakdown.compressed_bytes),
                    format_bytes_gb(breakdown.free_bytes)
                ),
            ),
            None => (
                "Memory: —".to_string(),
                "Wired — · Active — · Compressed — · Free —".to_string(),
            ),
        };

        let thermal = match &self.thermal {
            Some(value) => format!("Thermal: {value}"),
            None => "Thermal: —".to_string(),
        };
        let uptime = match &self.uptime {
            Some(value) => format!("Uptime: {value}"),
            None => "Uptime: —".to_string(),
        };

        SystemLabels {
            cpu,
            gpu,
            mem,
            mem_detail,
            thermal,
            uptime,
        }
    }
}

// ---------------------------------------------------------------------------
// macOS collectors (thin; called only on the background refresh thread)
// ---------------------------------------------------------------------------

/// Run a read-only system binary, returning its stdout when it exits
/// successfully with non-empty output.
#[cfg(target_os = "macos")]
fn run_output(program: &str, args: &[&str]) -> Option<String> {
    let output = std::process::Command::new(program)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

#[cfg(target_os = "macos")]
fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(target_os = "macos")]
fn collect_memory() -> Option<(MemBreakdown, u64)> {
    let (total, page_size) = match run_output("sysctl", &["-n", "hw.memsize", "hw.pagesize"])
        .as_deref()
        .and_then(parse_mem_sysctl)
    {
        Some(pair) => pair,
        None => {
            let total = run_output("sysctl", &["-n", "hw.memsize"])
                .and_then(|t| t.trim().parse::<u64>().ok())?;
            let page = run_output("sysctl", &["-n", "hw.pagesize"])
                .and_then(|t| t.trim().parse::<u64>().ok())
                .unwrap_or(16_384);
            (total, page)
        }
    };
    let vm = run_output("vm_stat", &[])?;
    Some((parse_vm_stat(&vm, page_size), total))
}

#[cfg(target_os = "macos")]
fn collect_cpu() -> (Option<f32>, Option<u32>) {
    let ncpu = run_output("sysctl", &["-n", "hw.ncpu"])
        .and_then(|t| t.trim().parse::<u32>().ok())
        .filter(|n| *n > 0);
    let cpu_pct = match (run_output("ps", &["-A", "-o", "%cpu="]), ncpu) {
        (Some(ps), Some(n)) => parse_ps_cpu_percent(&ps, n),
        _ => None,
    };
    (cpu_pct, ncpu)
}

/// Collect one live system snapshot from the macOS read-only utilities.
#[cfg(target_os = "macos")]
pub fn collect_system_snapshot() -> SystemSnapshot {
    let (cpu_pct, cpu_cores) = collect_cpu();
    let loadavg = run_output("sysctl", &["-n", "vm.loadavg"])
        .filter(|t| t.contains('{'))
        .map(|t| parse_loadavg(&t));
    let mem = collect_memory();
    let gpu = run_output(
        "ioreg",
        &["-r", "-d", "1", "-w", "0", "-c", "IOAccelerator"],
    )
    .and_then(|t| parse_ioreg_gpu(&t));
    let thermal = run_output("pmset", &["-g", "therm"]).and_then(|t| parse_thermal(&t));
    let uptime = run_output("sysctl", &["-n", "kern.boottime"])
        .and_then(|t| parse_boottime(&t))
        .map(|boot| parse_uptime(boot, now_unix_secs()));

    SystemSnapshot {
        cpu_pct,
        cpu_cores,
        loadavg,
        gpu,
        mem,
        thermal,
        uptime,
    }
}

// ---------------------------------------------------------------------------
// Serving stats (GET /api/v1/stats → labels), portable
// ---------------------------------------------------------------------------

/// Parsed `/api/v1/stats` gateway section plus the top models by total tokens.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ServingStats {
    pub running: bool,
    pub url: Option<String>,
    pub requests: u64,
    pub last_latency_ms: Option<f64>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub estimated_cost: f64,
    /// `(model, requests, total_tokens)`, sorted by total tokens desc (max 3).
    pub top_models: Vec<(String, u64, u64)>,
    pub unavailable: bool,
}

/// Text labels for the `Serving Stats` submenu items.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServingLabels {
    pub gateway: String,
    pub requests: String,
    pub tokens: String,
    pub cost: String,
    pub models: [String; 3],
}

impl ServingStats {
    /// Marker used when `GET /api/v1/stats` is unreachable.
    pub fn unavailable() -> Self {
        Self {
            unavailable: true,
            ..Self::default()
        }
    }

    /// Extract the gateway usage view from a full `/api/v1/stats` JSON value.
    /// When the gateway is stopped (or usage is null) all counters stay zero.
    pub fn from_stats_value(value: &Value) -> Self {
        let gateway = value.get("gateway");
        let running = gateway
            .and_then(|g| g.get("running"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let url = gateway
            .and_then(|g| g.get("url"))
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty());
        let usage = gateway
            .and_then(|g| g.get("usage"))
            .filter(|u| running && u.is_object());
        let Some(usage) = usage else {
            return Self {
                running,
                url,
                ..Self::default()
            };
        };

        let num_u64 = |key: &str| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
        let last_latency_ms = usage.get("last_latency_ms").and_then(Value::as_f64);
        let estimated_cost = usage
            .get("estimated_cost")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);

        let mut top_models: Vec<(String, u64, u64)> = usage
            .get("models")
            .and_then(Value::as_object)
            .map(|models| {
                models
                    .iter()
                    .map(|(name, stat)| {
                        let requests = stat.get("requests").and_then(Value::as_u64).unwrap_or(0);
                        let tokens = stat.get("total_tokens").and_then(Value::as_u64).unwrap_or(0);
                        (name.clone(), requests, tokens)
                    })
                    .collect()
            })
            .unwrap_or_default();
        top_models.sort_by(|a, b| {
            b.2.cmp(&a.2)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        top_models.truncate(3);

        Self {
            running,
            url,
            requests: num_u64("requests"),
            last_latency_ms,
            prompt_tokens: num_u64("prompt_tokens"),
            completion_tokens: num_u64("completion_tokens"),
            total_tokens: num_u64("total_tokens"),
            estimated_cost,
            top_models,
            unavailable: false,
        }
    }

    /// Render the seven tray item labels with default formatting and all
    /// items visible (pure; testable without the API).
    #[cfg(test)]
    pub fn labels(&self) -> ServingLabels {
        self.labels_with(NumberScale::Higher, true)
    }

    /// Render the seven tray item labels. `number_scale` controls token/count
    /// formatting (`higher` compact suffix vs `exact` comma-separated digits;
    /// cost keeps its `$0.00xx` style). When `serving_visible` is false the
    /// non-gateway items show a `hidden in Settings` placeholder while the
    /// gateway status label stays live.
    pub fn labels_with(&self, number_scale: NumberScale, serving_visible: bool) -> ServingLabels {
        const UNAVAILABLE: &str = "Stats: unavailable (API unreachable)";
        let gateway = if self.unavailable {
            UNAVAILABLE.to_string()
        } else if self.running {
            match &self.url {
                Some(url) => format!("Gateway: running — {url}"),
                None => "Gateway: running".to_string(),
            }
        } else {
            "Gateway: stopped".to_string()
        };

        if !serving_visible {
            let hidden = HIDDEN_SERVING_LABEL.to_string();
            return ServingLabels {
                gateway,
                requests: hidden.clone(),
                tokens: hidden.clone(),
                cost: hidden.clone(),
                models: [hidden.clone(), hidden.clone(), hidden],
            };
        }

        if self.unavailable {
            return ServingLabels {
                gateway,
                requests: UNAVAILABLE.to_string(),
                tokens: UNAVAILABLE.to_string(),
                cost: UNAVAILABLE.to_string(),
                models: [
                    UNAVAILABLE.to_string(),
                    UNAVAILABLE.to_string(),
                    UNAVAILABLE.to_string(),
                ],
            };
        }

        let latency = match self.last_latency_ms {
            Some(ms) => format!("{ms:.1} ms"),
            None => "—".to_string(),
        };
        let requests = format!("Requests: {} · Last latency: {latency}", self.requests);
        let tokens = format!(
            "Tokens: {} (prompt {} · output {})",
            number_scale.format_count(self.total_tokens),
            number_scale.format_count(self.prompt_tokens),
            number_scale.format_count(self.completion_tokens)
        );
        let cost = format!("Cost: {}", format_cost(self.estimated_cost));
        let models = [0usize, 1, 2].map(|idx| match self.top_models.get(idx) {
            Some((model, requests, tokens)) => format!(
                "{model} — {requests} req · {} tok",
                number_scale.format_count(*tokens)
            ),
            None => "—".to_string(),
        });

        ServingLabels {
            gateway,
            requests,
            tokens,
            cost,
            models,
        }
    }
}

// ---------------------------------------------------------------------------
// Tests — literal fixtures only; no host commands.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const VM_STAT: &str = "\
Mach Virtual Memory Statistics: (page size of 16384 bytes)
Pages free:                                   769748.
Pages active:                                 708050.
Pages inactive:                              1268051.
Pages speculative:                             48112.
Pages wired down:                             230136.
Pages occupied by compressor:                  65887.
";

    #[test]
    fn parses_vm_stat_fixture() {
        let mem = parse_vm_stat(VM_STAT, 16_384);
        assert_eq!(mem.wired_bytes, 230_136 * 16_384);
        assert_eq!(mem.active_bytes, 708_050 * 16_384);
        assert_eq!(mem.compressed_bytes, 65_887 * 16_384);
        assert_eq!(mem.free_bytes, 769_748 * 16_384);
        assert_eq!(
            mem.total_used(),
            (230_136 + 708_050 + 65_887) * 16_384
        );
    }

    #[test]
    fn vm_stat_missing_lines_default_to_zero() {
        let mem = parse_vm_stat("Pages active: 10.\n", 4096);
        assert_eq!(mem.active_bytes, 40_960);
        assert_eq!(mem.wired_bytes, 0);
        assert_eq!(mem.compressed_bytes, 0);
        assert_eq!(mem.free_bytes, 0);
        assert_eq!(mem.total_used(), 40_960);
        let empty = parse_vm_stat("", 16_384);
        assert_eq!(empty, MemBreakdown::default());
    }

    #[test]
    fn parses_mem_sysctl_pair() {
        assert_eq!(
            parse_mem_sysctl("51539607552\n16384\n"),
            Some((51_539_607_552, 16_384))
        );
        assert_eq!(parse_mem_sysctl("nope"), None);
    }

    #[test]
    fn parses_loadavg() {
        let v = parse_loadavg("{ 3.46 4.82 4.20 }");
        assert_eq!(v, [3.46, 4.82, 4.20]);
        assert_eq!(parse_loadavg("{ 3.46 4.82 4.20 }\n"), [3.46, 4.82, 4.20]);
        assert_eq!(parse_loadavg("garbage"), [0.0, 0.0, 0.0]);
        assert_eq!(parse_loadavg("{ 1.0 2.0 }"), [0.0, 0.0, 0.0]);
    }

    #[test]
    fn parses_uptime_formats() {
        assert_eq!(parse_uptime(1000, 1000 + 2 * 3600 + 56 * 60), "2h 56m");
        assert_eq!(
            parse_uptime(0, 3 * 86_400 + 4 * 3600 + 59),
            "3d 4h"
        );
        assert_eq!(parse_uptime(1000, 1000 + 42 * 60 + 9), "42m");
        assert_eq!(parse_uptime(2000, 1000), "0m");
    }

    #[test]
    fn parses_boottime() {
        let out = "{ sec = 1797752685, usec = 408351 } Sun Dec 20 07:44:45 2026";
        assert_eq!(parse_boottime(out), Some(1_797_752_685));
        assert_eq!(
            parse_boottime("{ sec = 0, usec = 1 }"),
            Some(0)
        );
        assert_eq!(parse_boottime("no boot time here"), None);
    }

    #[test]
    fn parses_top_cpu_usage_line() {
        let top = "\
Processes: 751 total, 2 running, 749 sleeping
Load Avg: 3.46, 4.82, 4.20
CPU usage: 6.51% user, 10.15% sys, 83.33% idle
PhysMem: 35G used";
        let pct = parse_cpu_percent(top).unwrap();
        assert!((pct - 16.66).abs() < 0.01, "got {pct}");
        assert_eq!(parse_cpu_percent("no cpu line"), None);
    }

    #[test]
    fn parses_ps_cpu_percent() {
        let ps = " 10.0\n  0.0\n 13.0\n";
        // sum = 23.0, 14 cores -> 1.642857%
        let pct = parse_ps_cpu_percent(ps, 14).unwrap();
        assert!((pct - (23.0 / 14.0) as f32).abs() < 0.001);
        assert_eq!(parse_ps_cpu_percent("", 14), None);
        assert_eq!(parse_ps_cpu_percent("abc", 14), None);
        assert_eq!(parse_ps_cpu_percent("10.0", 0), None);
        // Clamped to 100.
        assert_eq!(parse_ps_cpu_percent("1000.0", 2), Some(100.0));
    }

    #[test]
    fn parses_ioreg_gpu_fixture() {
        let ioreg = r#"+-o AGXAcceleratorG16X
    {
      "PerformanceStatistics" = {"In use system memory (driver)"=0,"Alloc system memory"=3244015616,"Tiler Utilization %"=7,"Device Utilization %"=11,"In use system memory"=1231978496}
      "IOReportLegend" = ({"IOReportChannels"=((2,6442450945,"In use system memory")),"IOReportGroupName"="Internal Statistics"})
    }"#;
        let gpu = parse_ioreg_gpu(ioreg).unwrap();
        assert!((gpu.utilization_pct - 11.0).abs() < 0.01);
        assert_eq!(gpu.mem_bytes, 1_231_978_496);
    }

    #[test]
    fn ioreg_gpu_falls_back_to_alloc_memory() {
        let ioreg = r#""PerformanceStatistics" = {"Alloc system memory"=3244015616,"Device Utilization %"=18}"#;
        let gpu = parse_ioreg_gpu(ioreg).unwrap();
        assert_eq!(gpu.utilization_pct, 18.0);
        assert_eq!(gpu.mem_bytes, 3_244_015_616);
    }

    #[test]
    fn ioreg_gpu_without_keys_is_none() {
        assert!(parse_ioreg_gpu("no gpu here").is_none());
        assert!(parse_ioreg_gpu("\"Device Utilization %\"=7").is_some());
        assert!(parse_ioreg_gpu("\"Alloc system memory\"=100").is_none());
    }

    #[test]
    fn parses_thermal() {
        assert_eq!(parse_thermal("CPU_Speed_Limit = 100\n"), Some("CPU limit 100%".to_string()));
        assert_eq!(
            parse_thermal("CPU_Scheduler_Limit = 80\nCPU_Speed_Limit = 100\n"),
            Some("CPU limit 80%".to_string())
        );
        assert_eq!(
            parse_thermal(
                "Note: No thermal warning level has been recorded\nNote: No performance warning level has been recorded\n"
            ),
            None
        );
    }

    #[test]
    fn formats_helpers() {
        assert_eq!(format_bytes_gb(51_539_607_552), "51.5 GB");
        assert_eq!(format_bytes_gb(1_231_978_496), "1.2 GB");
        assert_eq!(format_bytes_gb(0), "0.0 GB");

        assert_eq!(format_human(0), "0");
        assert_eq!(format_human(999), "999");
        assert_eq!(format_human(912_800), "912.8K");
        assert_eq!(format_human(1_200_000), "1.2M");
        assert_eq!(format_human(3_400_000_000), "3.4B");

        assert_eq!(format_cost(0.0021), "$0.0021");
        assert_eq!(format_cost(0.0), "$0.0000");
        assert_eq!(format_cost(f64::NAN), "$0.0000");
    }

    #[test]
    fn system_labels_with_full_data() {
        let snap = SystemSnapshot {
            cpu_pct: Some(16.7),
            cpu_cores: Some(14),
            loadavg: Some([3.46, 4.82, 12.2]),
            gpu: Some(GpuStats {
                utilization_pct: 11.0,
                mem_bytes: 1_231_978_496,
            }),
            mem: Some((
                MemBreakdown {
                    wired_bytes: 3_500_000_000,
                    active_bytes: 10_800_000_000,
                    compressed_bytes: 1_000_000_000,
                    free_bytes: 1_200_000_000,
                },
                51_539_607_552,
            )),
            thermal: None,
            uptime: Some("2h 56m".to_string()),
        };
        let l = snap.labels();
        assert_eq!(l.cpu, "CPU: 16.7% · 14 cores · load 3.46 4.82 12.20");
        assert_eq!(l.gpu, "GPU: 11% · 1.2 GB");
        assert_eq!(l.mem, "Memory: 15.3 GB / 51.5 GB used");
        assert_eq!(
            l.mem_detail,
            "Wired 3.5 GB · Active 10.8 GB · Compressed 1.0 GB · Free 1.2 GB"
        );
        assert_eq!(l.thermal, "Thermal: —");
        assert_eq!(l.uptime, "Uptime: 2h 56m");
    }

    #[test]
    fn system_labels_with_no_data() {
        let l = SystemSnapshot::default().labels();
        assert_eq!(l.cpu, "CPU: —");
        assert_eq!(l.gpu, "GPU: —");
        assert_eq!(l.mem, "Memory: —");
        assert_eq!(
            l.mem_detail,
            "Wired — · Active — · Compressed — · Free —"
        );
        assert_eq!(l.thermal, "Thermal: —");
        assert_eq!(l.uptime, "Uptime: —");
    }

    #[test]
    fn serving_stats_running_with_usage() {
        let value = json!({
            "gateway": {
                "running": true,
                "url": "http://127.0.0.1:8765/",
                "port": 8765,
                "usage": {
                    "requests": 42,
                    "prompt_tokens": 882_400,
                    "completion_tokens": 30_400,
                    "total_tokens": 912_800,
                    "estimated_cost": 0.0021,
                    "last_latency_ms": 123.4,
                    "providers": {},
                    "models": {
                        "small": {"requests": 2, "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 100, "estimated_cost": 0.0},
                        "alpha": {"requests": 5, "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 9000, "estimated_cost": 0.001},
                        "beta": {"requests": 10, "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 5000, "estimated_cost": 0.001},
                        "gamma": {"requests": 1, "prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2000, "estimated_cost": 0.0}
                    }
                }
            },
            "registry": {}
        });
        let stats = ServingStats::from_stats_value(&value);
        assert!(!stats.unavailable);
        assert_eq!(stats.requests, 42);
        assert_eq!(stats.total_tokens, 912_800);
        assert_eq!(stats.estimated_cost, 0.0021);
        assert_eq!(stats.top_models.len(), 3);
        assert_eq!(stats.top_models[0].0, "alpha");
        assert_eq!(stats.top_models[1].0, "beta");
        assert_eq!(stats.top_models[2].0, "gamma");

        let l = stats.labels();
        assert_eq!(l.gateway, "Gateway: running — http://127.0.0.1:8765/");
        assert_eq!(l.requests, "Requests: 42 · Last latency: 123.4 ms");
        assert_eq!(
            l.tokens,
            "Tokens: 912.8K (prompt 882.4K · output 30.4K)"
        );
        assert_eq!(l.cost, "Cost: $0.0021");
        assert_eq!(l.models[0], "alpha — 5 req · 9.0K tok");
        assert_eq!(l.models[1], "beta — 10 req · 5.0K tok");
        assert_eq!(l.models[2], "gamma — 1 req · 2.0K tok");
    }

    #[test]
    fn serving_stats_stopped_shows_zeros_and_dashes() {
        let value = json!({
            "gateway": {"running": false, "url": null, "port": null, "usage": null},
            "registry": {}
        });
        let stats = ServingStats::from_stats_value(&value);
        let l = stats.labels();
        assert_eq!(l.gateway, "Gateway: stopped");
        assert_eq!(l.requests, "Requests: 0 · Last latency: —");
        assert_eq!(l.tokens, "Tokens: 0 (prompt 0 · output 0)");
        assert_eq!(l.cost, "Cost: $0.0000");
        assert_eq!(l.models, ["—", "—", "—"]);
        assert_eq!(stats.top_models.len(), 0);
    }

    #[test]
    fn serving_stats_unavailable_labels() {
        let l = ServingStats::unavailable().labels();
        let msg = "Stats: unavailable (API unreachable)";
        assert_eq!(l.gateway, msg);
        assert_eq!(l.requests, msg);
        assert_eq!(l.tokens, msg);
        assert_eq!(l.cost, msg);
        assert_eq!(l.models, [msg, msg, msg]);
    }

    #[test]
    fn serving_stats_missing_gateway_section_is_stopped() {
        let stats = ServingStats::from_stats_value(&json!({"registry": {}}));
        assert!(!stats.unavailable);
        assert!(!stats.running);
        assert_eq!(stats.labels().gateway, "Gateway: stopped");
    }

    #[test]
    fn format_exact_count_uses_thousands_separators() {
        assert_eq!(format_exact_count(0), "0");
        assert_eq!(format_exact_count(999), "999");
        assert_eq!(format_exact_count(1_000), "1,000");
        assert_eq!(format_exact_count(912_812), "912,812");
        assert_eq!(format_exact_count(1_234_567_890), "1,234,567,890");
        assert_eq!(
            format_exact_count(u64::MAX),
            "18,446,744,073,709,551,615"
        );
    }

    #[test]
    fn number_scale_parses_and_formats() {
        assert_eq!(NumberScale::from_pref(Some("exact")), NumberScale::Exact);
        assert_eq!(NumberScale::from_pref(Some("higher")), NumberScale::Higher);
        assert_eq!(NumberScale::from_pref(Some("bogus")), NumberScale::Higher);
        assert_eq!(NumberScale::from_pref(None), NumberScale::Higher);
        assert_eq!(NumberScale::default(), NumberScale::Higher);
        assert_eq!(NumberScale::Higher.format_count(912_812), "912.8K");
        assert_eq!(NumberScale::Exact.format_count(912_812), "912,812");
        assert_eq!(NumberScale::Exact.format_count(0), "0");
    }

    #[test]
    fn serving_labels_exact_number_scale() {
        let value = json!({
            "gateway": {
                "running": true,
                "url": "http://127.0.0.1:8765/",
                "usage": {
                    "requests": 42,
                    "prompt_tokens": 882_400,
                    "completion_tokens": 30_400,
                    "total_tokens": 912_812,
                    "estimated_cost": 0.0021,
                    "last_latency_ms": 123.4,
                    "models": {
                        "alpha": {"requests": 5, "total_tokens": 9000}
                    }
                }
            },
            "registry": {}
        });
        let stats = ServingStats::from_stats_value(&value);
        let l = stats.labels_with(NumberScale::Exact, true);
        assert_eq!(
            l.tokens,
            "Tokens: 912,812 (prompt 882,400 · output 30,400)"
        );
        assert_eq!(l.models[0], "alpha — 5 req · 9,000 tok");
        assert_eq!(l.models[1], "—");
        // Cost keeps its fixed-decimal USD format regardless of number_scale.
        assert_eq!(l.cost, "Cost: $0.0021");
    }

    #[test]
    fn serving_labels_hidden_keeps_gateway_live() {
        let value = json!({
            "gateway": {
                "running": true,
                "url": "http://127.0.0.1:8765/",
                "usage": {"requests": 1, "total_tokens": 1000}
            },
            "registry": {}
        });
        let stats = ServingStats::from_stats_value(&value);
        let l = stats.labels_with(NumberScale::Higher, false);
        assert_eq!(l.gateway, "Gateway: running — http://127.0.0.1:8765/");
        assert_eq!(l.requests, HIDDEN_SERVING_LABEL);
        assert_eq!(l.tokens, HIDDEN_SERVING_LABEL);
        assert_eq!(l.cost, HIDDEN_SERVING_LABEL);
        assert_eq!(l.models, [HIDDEN_SERVING_LABEL; 3]);
    }

    #[test]
    fn serving_labels_hidden_when_api_unavailable() {
        let l = ServingStats::unavailable().labels_with(NumberScale::Exact, false);
        assert_eq!(l.gateway, "Stats: unavailable (API unreachable)");
        assert_eq!(l.requests, HIDDEN_SERVING_LABEL);
        assert_eq!(l.tokens, HIDDEN_SERVING_LABEL);
        assert_eq!(l.cost, HIDDEN_SERVING_LABEL);
        assert_eq!(l.models, [HIDDEN_SERVING_LABEL; 3]);
    }

    #[test]
    fn tray_items_parse_leniently() {
        assert_eq!(TrayItems::default(), TrayItems::from_value(&json!({})));
        let items = TrayItems::from_value(&json!({
            "cpu": false,
            "gpu": true,
            "memory": false,
            "serving": 0
        }));
        assert_eq!(
            items,
            TrayItems {
                cpu: false,
                gpu: true,
                memory: false,
                serving: true,
            }
        );
        assert_eq!(TrayItems::from_value(&json!(null)), TrayItems::default());
    }

    #[test]
    fn system_labels_hide_disabled_items() {
        let snap = SystemSnapshot {
            cpu_pct: Some(16.7),
            cpu_cores: Some(14),
            gpu: Some(GpuStats {
                utilization_pct: 11.0,
                mem_bytes: 1_231_978_496,
            }),
            mem: Some((MemBreakdown::default(), 51_539_607_552)),
            thermal: Some("CPU limit 100%".to_string()),
            uptime: Some("2h 56m".to_string()),
            ..Default::default()
        };
        let items = TrayItems {
            cpu: false,
            gpu: false,
            memory: false,
            serving: false,
        };
        let l = snap.labels_with_tray_items(&items);
        assert_eq!(l.cpu, "CPU: hidden in Settings");
        assert_eq!(l.gpu, "GPU: hidden in Settings");
        assert_eq!(l.mem, "Memory: hidden in Settings");
        assert_eq!(l.mem_detail, "Memory: hidden in Settings");
        // Thermal/uptime are not controlled by tray_items.
        assert_eq!(l.thermal, "Thermal: CPU limit 100%");
        assert_eq!(l.uptime, "Uptime: 2h 56m");

        // Default (all true) matches the plain labels() output.
        let all = TrayItems::default();
        assert_eq!(snap.labels_with_tray_items(&all), snap.labels());
    }
}
