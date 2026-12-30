//! `umr-desktop` — thin Tauri 2 shell over the UMR loopback API (M6 increment 6b).
//!
//! The whole service surface is delegated to `umr-api` (M6.6a): this binary
//! starts the loopback HTTP server **in-process** on an ephemeral `127.0.0.1`
//! port and opens the Tauri window at `http://127.0.0.1:<port>/`. The vanilla
//! browser UI served by `umr-api` then fetches same-origin `/api/v1/...`, so
//! there is zero CORS surface and zero duplicated service logic.
//!
//! Usage:
//! ```text
//! umr-desktop [--registry <PATH>] [--port <N>]
//! ```
//!
//! Registry path precedence mirrors `umr-api` / `umr_cli`:
//! `--registry` > `$UMR_CONFIG` > `$HOME/.config/umr/registry.jsonc`.
//! Only loopback addresses are ever bound; `--port` defaults to `0`
//! (ephemeral free port chosen by the OS).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Arc;
use std::time::Duration;

use clap::Parser;
use serde_json::json;
use tauri::menu::{MenuBuilder, MenuItem, MenuItemBuilder, SubmenuBuilder};
use tauri::tray::TrayIconBuilder;
use tauri::{Manager, Url, WebviewUrl, WebviewWindowBuilder};
use umr_api::{display_url, Api};

mod sysstats;

const WINDOW_LABEL: &str = "main";
const WINDOW_TITLE: &str = "UMR — Universal Model Registry";
const SETTINGS_WINDOW_LABEL: &str = "settings";
const SETTINGS_WINDOW_TITLE: &str = "UMR Settings";
const SETTINGS_WINDOW_WIDTH: f64 = 1040.0;
const SETTINGS_WINDOW_HEIGHT: f64 = 760.0;
const SETTINGS_WINDOW_MIN_WIDTH: f64 = 820.0;
const SETTINGS_WINDOW_MIN_HEIGHT: f64 = 560.0;
const TRAY_ID: &str = "umr-tray";
const TRAY_TOOLTIP: &str = "UMR — Universal Model Registry";
const WINDOW_WIDTH: f64 = 1200.0;
const WINDOW_HEIGHT: f64 = 800.0;
const WINDOW_MIN_WIDTH: f64 = 900.0;
const WINDOW_MIN_HEIGHT: f64 = 600.0;
/// Read/write/connect timeout for the tiny loopback JSON client used by the
/// tray gateway controls.
const API_TIMEOUT: Duration = Duration::from_secs(4);
/// Default interval between tray refresh cycles when `desktop.json` / the API
/// does not provide a valid `refresh_interval_secs` preference.
const DEFAULT_REFRESH_INTERVAL_SECS: u64 = 2;
/// Bounds for the `refresh_interval_secs` desktop preference.
const MIN_REFRESH_INTERVAL_SECS: u64 = 1;
const MAX_REFRESH_INTERVAL_SECS: u64 = 60;
/// Delays between loopback API readiness probes for the one-shot auto-start
/// thread (25 × 200 ms = 5 s max wait).
const AUTO_START_PROBE_ATTEMPTS: u32 = 25;
const AUTO_START_PROBE_DELAY: Duration = Duration::from_millis(200);

/// Build the native application menu.
///
/// On macOS a real application menu is required for standard webview editing
/// shortcuts (Cmd+C/V/X/A/Z) to reach the WKWebView, so we add the conventional
/// App / Edit / Window submenus. Other platforms fall back to the default menu.
#[cfg(target_os = "macos")]
fn build_menu<R: tauri::Runtime>(
    handle: &tauri::AppHandle<R>,
) -> tauri::Result<tauri::menu::Menu<R>> {
    use tauri::menu::{AboutMetadata, MenuBuilder, SubmenuBuilder};

    let about = AboutMetadata {
        name: Some("UMR".to_string()),
        version: Some(env!("CARGO_PKG_VERSION").to_string()),
        short_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        ..Default::default()
    };

    let settings_item = MenuItemBuilder::with_id("settings", "Settings…")
        .accelerator("CmdOrCtrl+,")
        .build(handle)?;

    let app_menu = SubmenuBuilder::new(handle, "UMR")
        .about(Some(about))
        .separator()
        .item(&settings_item)
        .separator()
        .hide()
        .hide_others()
        .show_all()
        .separator()
        .quit()
        .build()?;

    let edit_menu = SubmenuBuilder::new(handle, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;

    let window_menu = SubmenuBuilder::new(handle, "Window")
        .minimize()
        .maximize()
        .separator()
        .close_window()
        .build()?;

    MenuBuilder::new(handle)
        .item(&app_menu)
        .item(&edit_menu)
        .item(&window_menu)
        .build()
}

/// Non-macOS fallback: keep the platform default menu (no custom shortcuts).
#[cfg(not(target_os = "macos"))]
fn build_menu<R: tauri::Runtime>(
    handle: &tauri::AppHandle<R>,
) -> tauri::Result<tauri::menu::Menu<R>> {
    tauri::menu::Menu::default(handle)
}

/// UMR desktop shell (Tauri 2) hosting the loopback API + embedded browser UI.
#[derive(Debug, Parser)]
#[command(name = "umr-desktop", version, about)]
struct Args {
    /// Path to the registry `.jsonc` file (defaults to $UMR_CONFIG or
    /// ~/.config/umr/registry.jsonc).
    #[arg(long)]
    registry: Option<PathBuf>,

    /// Loopback TCP port for the in-process API. 0 (default) lets the OS pick a
    /// free ephemeral port on 127.0.0.1.
    #[arg(long, default_value_t = 0)]
    port: u16,
}

/// Resolve the registry file path using the same precedence as `umr-api`/CLI.
///
/// `$HOME` is the primary home-directory variable on macOS/Linux; on Windows
/// `$HOME` is often unset, so fall back to `%USERPROFILE%` before `.`.
fn resolve_registry(flag: Option<PathBuf>) -> PathBuf {
    if let Some(path) = flag {
        return path;
    }
    if let Ok(env) = std::env::var("UMR_CONFIG") {
        if !env.is_empty() {
            return PathBuf::from(env);
        }
    }
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("umr")
        .join("registry.jsonc")
}

/// Path to the desktop preference file (`~/.config/umr/desktop.json`).
///
/// Uses `$HOME` (falling back to `%USERPROFILE%` on Windows, then `.`) to match
/// the registry path resolution above. `$UMR_CONFIG` is deliberately not
/// consulted: it names the registry file, not the config directory.
fn desktop_pref_path() -> PathBuf {
    let home = std::env::var("HOME")
        .or_else(|_| std::env::var("USERPROFILE"))
        .unwrap_or_else(|_| ".".to_string());
    PathBuf::from(home)
        .join(".config")
        .join("umr")
        .join("desktop.json")
}

/// Read the persisted `show_in_dock` preference. Defaults to `true` (Dock +
/// Cmd+Tab visible) when the file is missing, unreadable, malformed, or lacks
/// a boolean `show_in_dock` field.
fn read_show_in_dock() -> bool {
    let Ok(raw) = std::fs::read_to_string(desktop_pref_path()) else {
        return true;
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return true;
    };
    value
        .get("show_in_dock")
        .and_then(|v| v.as_bool())
        .unwrap_or(true)
}

/// Persist the `show_in_dock` preference to `~/.config/umr/desktop.json`.
/// Creates the config directory if needed and sets restrictive permissions on
/// Unix (dir `0o700`, file `0o600`) best-effort. All errors are ignored.
fn write_show_in_dock(show: bool) {
    let path = desktop_pref_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    // Preserve any other preference keys written by the API / Settings UI;
    // fall back to a fresh object when the file is missing or malformed.
    let mut obj = std::fs::read_to_string(&path)
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .filter(|value| value.is_object())
        .unwrap_or_else(|| json!({}));
    if let Some(map) = obj.as_object_mut() {
        map.insert("show_in_dock".to_string(), json!(show));
    }
    let body = obj.to_string();
    if std::fs::write(&path, format!("{body}\n")).is_ok() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
    }
}

/// Desktop preferences consumed by the shell, parsed leniently from
/// `GET /api/v1/desktop/preferences` (`{"preferences": {...}}`). Missing or
/// malformed fields fall back to the documented defaults, so an unreachable
/// or older API never breaks the tray refresh loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DesktopPreferences {
    /// `None` when the response lacked a boolean `show_in_dock` (used by the
    /// macOS sync to ignore malformed responses).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    show_in_dock: Option<bool>,
    auto_start_gateway: bool,
    refresh_interval_secs: u64,
    number_scale: sysstats::NumberScale,
    tray_items: sysstats::TrayItems,
}

impl Default for DesktopPreferences {
    fn default() -> Self {
        Self {
            show_in_dock: None,
            auto_start_gateway: false,
            refresh_interval_secs: DEFAULT_REFRESH_INTERVAL_SECS,
            number_scale: sysstats::NumberScale::default(),
            tray_items: sysstats::TrayItems::default(),
        }
    }
}

impl DesktopPreferences {
    /// Parse the API response body (`{preferences: {...}}`; a bare preferences
    /// object is also accepted). All known keys are validated leniently.
    fn from_api_value(value: &serde_json::Value) -> Self {
        let prefs = value.get("preferences").unwrap_or(value);
        let refresh_interval_secs = prefs
            .get("refresh_interval_secs")
            .and_then(|v| v.as_u64())
            .unwrap_or(DEFAULT_REFRESH_INTERVAL_SECS)
            .clamp(MIN_REFRESH_INTERVAL_SECS, MAX_REFRESH_INTERVAL_SECS);
        Self {
            show_in_dock: prefs.get("show_in_dock").and_then(|v| v.as_bool()),
            auto_start_gateway: prefs
                .get("auto_start_gateway")
                .and_then(|v| v.as_bool())
                .unwrap_or(false),
            refresh_interval_secs,
            number_scale: sysstats::NumberScale::from_pref(
                prefs.get("number_scale").and_then(|v| v.as_str()),
            ),
            tray_items: prefs
                .get("tray_items")
                .map(sysstats::TrayItems::from_value)
                .unwrap_or_default(),
        }
    }
}

/// Build the pre-load initialization script that tags the document root with
/// the host OS (`platform-macos` / `platform-windows` / `platform-linux`).
///
/// `app.css` uses this class to apply macOS-only window chrome adjustments
/// (the extra left inset for the overlaid traffic-light controls). On Linux,
/// Windows and plain browsers no class (or a non-macOS one) is present, so the
/// sidebar/topbar keep their normal decorated-window spacing.
fn platform_init_script() -> String {
    let platform = std::env::consts::OS;
    format!(
        "(function(){{var c='platform-{platform}';\
         function tag(){{if(document.documentElement)document.documentElement.classList.add(c);}}\
         if(document.documentElement){{tag();}}\
         else{{document.addEventListener('DOMContentLoaded',tag,{{once:true}});}}}})();"
    )
}

/// Start the loopback API in a background thread and return its base URL and
/// the bound port.
///
/// The listener is bound only to `127.0.0.1`; a bind failure is reported with a
/// clear message and exits non-zero before any window is created.
fn start_loopback_api(registry: PathBuf, port: u16) -> (String, u16) {
    let addr = format!("127.0.0.1:{port}");
    let listener = match TcpListener::bind(&addr) {
        Ok(listener) => listener,
        Err(e) => {
            eprintln!("error: failed to bind loopback API on {addr}: {e}");
            eprintln!(
                "hint: the port may already be in use; omit --port to let the OS choose a free port"
            );
            std::process::exit(1);
        }
    };
    let bound_port = match listener.local_addr() {
        Ok(local) => local.port(),
        Err(e) => {
            eprintln!("error: failed to read bound loopback address: {e}");
            std::process::exit(1);
        }
    };

    let api = Arc::new(
        Api::new(registry)
            .with_secrets_backend(umr_api::platform_secret_backend())
            .with_external_gateway_probe(umr_api::DEFAULT_GATEWAY_PORT),
    );
    std::thread::Builder::new()
        .name("umr-api-loopback".to_string())
        .spawn(move || {
            if let Err(e) = umr_api::serve(listener, api) {
                eprintln!("error: loopback API server stopped: {e}");
            }
        })
        .unwrap_or_else(|e| {
            eprintln!("error: failed to spawn loopback API thread: {e}");
            std::process::exit(1);
        });

    let base = display_url("127.0.0.1", bound_port);
    println!("umr api listening on {base}");
    (base, bound_port)
}

/// Show, unminimize and focus the main UMR window (used by the tray "Open UMR"
/// item and the macOS Dock reopen event).
fn show_main_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Loopback base URL shared with the native menu/tray closures so a settings
/// window can be created on demand after the API has bound its port.
struct SettingsWindowBaseUrl(Arc<String>);

/// Open the separate native Settings window (or show/focus the existing one).
///
/// The window loads the UI with `#settings-window`, which renders the Settings
/// screen in a settings-only layout (no main navigation chrome). On macOS it
/// uses the same overlay title bar / hidden title as the main window. When the
/// user closes it, the window is destroyed normally and recreated fresh the
/// next time this function is called.
fn open_settings_window<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(window) = app.get_webview_window(SETTINGS_WINDOW_LABEL) {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
        let _ = window.eval("window.__umrShowTab && window.__umrShowTab('settings')");
        return;
    }

    let base_url = Arc::clone(&app.state::<SettingsWindowBaseUrl>().0);
    let url_str = format!("{}/#settings-window", base_url.as_str());
    let url = match Url::parse(&url_str) {
        Ok(url) => url,
        Err(e) => {
            eprintln!("error: invalid settings window URL '{url_str}': {e}");
            return;
        }
    };

    let mut builder = WebviewWindowBuilder::new(
        app,
        SETTINGS_WINDOW_LABEL,
        WebviewUrl::External(url),
    )
    .title(SETTINGS_WINDOW_TITLE)
    .inner_size(SETTINGS_WINDOW_WIDTH, SETTINGS_WINDOW_HEIGHT)
    .min_inner_size(SETTINGS_WINDOW_MIN_WIDTH, SETTINGS_WINDOW_MIN_HEIGHT)
    .resizable(true)
    .initialization_script(platform_init_script());

    #[cfg(target_os = "macos")]
    {
        builder = builder
            .title_bar_style(tauri::TitleBarStyle::Overlay)
            .hidden_title(true);
    }

    if let Err(e) = builder.build() {
        eprintln!("error: failed to open Settings window: {e}");
    }
}

/// Open the loopback web UI in the system default browser.
fn open_in_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let result = std::process::Command::new("open").arg(url).spawn();
    #[cfg(target_os = "linux")]
    let result = std::process::Command::new("xdg-open").arg(url).spawn();
    #[cfg(target_os = "windows")]
    let result = std::process::Command::new("cmd")
        .args(["/C", "start", "", url])
        .spawn();
    if let Err(e) = result {
        eprintln!("error: failed to open {url} in browser: {e}");
    }
}

/// Send one loopback HTTP request to the in-process UMR API and parse the JSON
/// response body. Standard library only: small blocking client with short
/// timeouts, `Connection: close`, reads to EOF (the API always closes).
fn api_request(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&serde_json::Value>,
) -> Result<(u16, serde_json::Value), String> {
    let body_bytes = match body {
        Some(value) => {
            serde_json::to_vec(value).map_err(|e| format!("failed to encode request body: {e}"))?
        }
        None => Vec::new(),
    };

    let mut request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAccept: application/json\r\n"
    );
    if body.is_some() {
        request.push_str("Content-Type: application/json\r\n");
    }
    request.push_str(&format!(
        "Content-Length: {}\r\nConnection: close\r\n\r\n",
        body_bytes.len()
    ));

    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let mut stream = TcpStream::connect_timeout(&addr, API_TIMEOUT)
        .map_err(|e| format!("cannot reach API on {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(API_TIMEOUT));
    let _ = stream.set_write_timeout(Some(API_TIMEOUT));
    stream
        .write_all(request.as_bytes())
        .map_err(|e| format!("failed to write request: {e}"))?;
    if !body_bytes.is_empty() {
        stream
            .write_all(&body_bytes)
            .map_err(|e| format!("failed to write request body: {e}"))?;
    }
    let _ = stream.flush();

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("failed to read response: {e}"))?;
    parse_http_response(&raw)
}

fn parse_http_response(raw: &[u8]) -> Result<(u16, serde_json::Value), String> {
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or_else(|| "malformed HTTP response: missing header terminator".to_string())?;
    let head = std::str::from_utf8(&raw[..split])
        .map_err(|_| "malformed HTTP response: headers are not UTF-8".to_string())?;
    let status_line = head.lines().next().unwrap_or_default();
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|token| token.parse::<u16>().ok())
        .ok_or_else(|| format!("malformed HTTP status line: {status_line}"))?;

    let body = &raw[split + 4..];
    let value = if body.is_empty() {
        serde_json::Value::Null
    } else {
        match serde_json::from_slice::<serde_json::Value>(body) {
            Ok(value) => value,
            Err(_) => {
                // Tolerate non-JSON error bodies by keeping a short text snippet.
                let text = String::from_utf8_lossy(body);
                let snippet: String = text.trim().chars().take(160).collect();
                serde_json::Value::String(snippet)
            }
        }
    };
    Ok((status, value))
}

/// `GET <path>` against the loopback API; non-2xx responses become `Err`.
fn api_get(port: u16, path: &str) -> Result<serde_json::Value, String> {
    let (status, value) = api_request(port, "GET", path, None)?;
    if (200..=299).contains(&status) {
        Ok(value)
    } else {
        Err(api_error_message(status, &value))
    }
}

/// `POST <path>` with a JSON body; returns `(status, parsed_body)` so callers
/// can decide how to surface API errors.
fn api_post_json(
    port: u16,
    path: &str,
    body: &serde_json::Value,
) -> Result<(u16, serde_json::Value), String> {
    api_request(port, "POST", path, Some(body))
}

/// Extract a concise human message from an API error body, falling back to a
/// short plain-text snippet or the HTTP status code.
fn api_error_message(status: u16, value: &serde_json::Value) -> String {
    if let Some(message) = value
        .pointer("/error/message")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        return short_message(message);
    }
    if let Some(text) = value.as_str().filter(|s| !s.is_empty()) {
        return short_message(text);
    }
    format!("HTTP {status}")
}

fn short_message(message: &str) -> String {
    let single_line = message.split_whitespace().collect::<Vec<_>>().join(" ");
    single_line.chars().take(160).collect()
}

/// Apply gateway state to the tray menu items + tray tooltip.
fn set_gateway_menu<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    status_item: &MenuItem<R>,
    start_item: &MenuItem<R>,
    stop_item: &MenuItem<R>,
    status_text: &str,
    start_enabled: bool,
    stop_enabled: bool,
) {
    let _ = status_item.set_text(status_text);
    let _ = start_item.set_enabled(start_enabled);
    let _ = stop_item.set_enabled(stop_enabled);
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_tooltip(Some(status_text));
    }
}

/// Query `/api/v1/gateway/status` and update the tray menu from the result.
fn refresh_gateway_status<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    port: u16,
    status_item: &MenuItem<R>,
    start_item: &MenuItem<R>,
    stop_item: &MenuItem<R>,
) {
    match api_get(port, "/api/v1/gateway/status") {
        Ok(value) => {
            let running = value
                .get("running")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let external = value.get("managed").and_then(|v| v.as_str()) == Some("external");
            if running {
                let url = value.get("url").and_then(|v| v.as_str()).unwrap_or("");
                let label = if external {
                    if url.is_empty() {
                        "Gateway: running (background service)".to_string()
                    } else {
                        format!("Gateway: running (background service) — {url}")
                    }
                } else if url.is_empty() {
                    "Gateway: running".to_string()
                } else {
                    format!("Gateway: running — {url}")
                };
                // External service: never offer Stop (the app does not own it).
                set_gateway_menu(
                    app,
                    status_item,
                    start_item,
                    stop_item,
                    &label,
                    false,
                    !external,
                );
            } else {
                set_gateway_menu(
                    app,
                    status_item,
                    start_item,
                    stop_item,
                    "Gateway: stopped",
                    true,
                    false,
                );
            }
        }
        Err(_) => set_gateway_menu(
            app,
            status_item,
            start_item,
            stop_item,
            "Gateway: unknown (API unreachable)",
            false,
            false,
        ),
    }
}

/// Show a gateway action error in the status item while still reflecting the
/// current running state for the Start/Stop enablement (if the API is up).
fn show_gateway_error<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    port: u16,
    status_item: &MenuItem<R>,
    start_item: &MenuItem<R>,
    stop_item: &MenuItem<R>,
    message: &str,
) {
    let label = format!("Gateway: error — {}", short_message(message));
    match api_get(port, "/api/v1/gateway/status") {
        Ok(value) => {
            let running = value
                .get("running")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let external = value.get("managed").and_then(|v| v.as_str()) == Some("external");
            set_gateway_menu(
                app,
                status_item,
                start_item,
                stop_item,
                &label,
                !running,
                running && !external,
            );
        }
        Err(_) => set_gateway_menu(
            app,
            status_item,
            start_item,
            stop_item,
            &label,
            false,
            false,
        ),
    }
}

/// Run a confirm-gated gateway action (`POST` on a background thread) and
/// update the tray menu from the outcome. Never blocks the UI/menu thread.
fn spawn_gateway_action<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    port: u16,
    status_item: MenuItem<R>,
    start_item: MenuItem<R>,
    stop_item: MenuItem<R>,
    path: &'static str,
    thread_name: &'static str,
) {
    let _ = std::thread::Builder::new()
        .name(thread_name.to_string())
        .spawn(
            move || match api_post_json(port, path, &json!({ "confirm": true })) {
                Ok((status, _)) if (200..=299).contains(&status) => {
                    refresh_gateway_status(&app, port, &status_item, &start_item, &stop_item);
                }
                Ok((status, value)) => {
                    let message = api_error_message(status, &value);
                    show_gateway_error(&app, port, &status_item, &start_item, &stop_item, &message);
                }
                Err(err) => {
                    let label = format!("Gateway: error — {}", short_message(&err));
                    set_gateway_menu(
                        &app,
                        &status_item,
                        &start_item,
                        &stop_item,
                        &label,
                        false,
                        false,
                    );
                }
            },
        );
}

/// Handle set for the `Serving Stats` tray submenu items (all platforms).
struct ServingMenu<R: tauri::Runtime> {
    gateway: MenuItem<R>,
    requests: MenuItem<R>,
    tokens: MenuItem<R>,
    cost: MenuItem<R>,
    model1: MenuItem<R>,
    model2: MenuItem<R>,
    model3: MenuItem<R>,
}

impl<R: tauri::Runtime> Clone for ServingMenu<R> {
    fn clone(&self) -> Self {
        Self {
            gateway: self.gateway.clone(),
            requests: self.requests.clone(),
            tokens: self.tokens.clone(),
            cost: self.cost.clone(),
            model1: self.model1.clone(),
            model2: self.model2.clone(),
            model3: self.model3.clone(),
        }
    }
}

/// Handle set for the macOS-only `System Stats` tray submenu items.
#[cfg(target_os = "macos")]
struct SystemMenu<R: tauri::Runtime> {
    cpu: MenuItem<R>,
    gpu: MenuItem<R>,
    mem: MenuItem<R>,
    mem_detail: MenuItem<R>,
    thermal: MenuItem<R>,
    uptime: MenuItem<R>,
}

#[cfg(target_os = "macos")]
impl<R: tauri::Runtime> Clone for SystemMenu<R> {
    fn clone(&self) -> Self {
        Self {
            cpu: self.cpu.clone(),
            gpu: self.gpu.clone(),
            mem: self.mem.clone(),
            mem_detail: self.mem_detail.clone(),
            thermal: self.thermal.clone(),
            uptime: self.uptime.clone(),
        }
    }
}

/// Query `/api/v1/stats` and update the `Serving Stats` submenu items. When the
/// API is unreachable every item shows the unavailable marker. `number_scale`
/// controls token/count formatting; `serving_visible` false hides the usage
/// values behind a Settings placeholder while keeping the gateway item live.
fn refresh_serving_stats<R: tauri::Runtime>(
    port: u16,
    items: &ServingMenu<R>,
    number_scale: sysstats::NumberScale,
    serving_visible: bool,
) {
    let stats = match api_get(port, "/api/v1/stats") {
        Ok(value) => sysstats::ServingStats::from_stats_value(&value),
        Err(_) => sysstats::ServingStats::unavailable(),
    };
    let labels = stats.labels_with(number_scale, serving_visible);
    let _ = items.gateway.set_text(labels.gateway);
    let _ = items.requests.set_text(labels.requests);
    let _ = items.tokens.set_text(labels.tokens);
    let _ = items.cost.set_text(labels.cost);
    let _ = items.model1.set_text(labels.models[0].clone());
    let _ = items.model2.set_text(labels.models[1].clone());
    let _ = items.model3.set_text(labels.models[2].clone());
}

/// Collect live macOS system stats and update the `System Stats` submenu items,
/// honouring the `tray_items` visibility flags (hidden items show a Settings
/// placeholder instead of their live value).
#[cfg(target_os = "macos")]
fn refresh_system_menu<R: tauri::Runtime>(
    items: &SystemMenu<R>,
    tray_items: &sysstats::TrayItems,
) {
    let labels = sysstats::collect_system_snapshot().labels_with_tray_items(tray_items);
    let _ = items.cpu.set_text(labels.cpu);
    let _ = items.gpu.set_text(labels.gpu);
    let _ = items.mem.set_text(labels.mem);
    let _ = items.mem_detail.set_text(labels.mem_detail);
    let _ = items.thermal.set_text(labels.thermal);
    let _ = items.uptime.set_text(labels.uptime);
}

/// Cloneable handles to every dynamic tray menu item updated by the refresh
/// thread.
struct TrayRefreshTargets<R: tauri::Runtime> {
    status: MenuItem<R>,
    start: MenuItem<R>,
    stop: MenuItem<R>,
    serving: ServingMenu<R>,
    #[cfg(target_os = "macos")]
    system: SystemMenu<R>,
    #[cfg(target_os = "macos")]
    toggle_dock: MenuItem<R>,
}

/// Reconcile the in-memory `show_in_dock` preference with the remote value
/// already fetched in the tray refresh cycle (`GET /api/v1/desktop/preferences`,
/// which reflects `desktop.json` written by the Settings UI). When it differs,
/// update the atomic, apply the activation policy and re-label the tray toggle.
/// Missing route / malformed responses (`None`) are ignored so the poller keeps
/// running across the API transition.
#[cfg(target_os = "macos")]
fn sync_show_in_dock<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    show_in_dock: &AtomicBool,
    toggle_dock_item: &MenuItem<R>,
    remote: Option<bool>,
) {
    let Some(remote) = remote else {
        return;
    };
    // Consistency guard: ignore a response that raced with a file write
    // (e.g. the tray toggle updating `desktop.json` right after the GET was
    // served) so the poller never reverts a fresh change.
    if remote != read_show_in_dock() {
        return;
    }
    let current = show_in_dock.load(Ordering::Relaxed);
    if remote == current {
        return;
    }
    show_in_dock.store(remote, Ordering::Relaxed);
    let policy = if remote {
        tauri::ActivationPolicy::Regular
    } else {
        tauri::ActivationPolicy::Accessory
    };
    let _ = app.set_activation_policy(policy);
    let label = if remote {
        "Hide from Dock & Cmd+Tab"
    } else {
        "Show in Dock & Cmd+Tab"
    };
    let _ = toggle_dock_item.set_text(label);
}

/// One-shot detached startup thread honouring `auto_start_gateway`.
///
/// Waits (bounded, ~200 ms probes) for the in-process loopback API to answer
/// `GET /api/v1/desktop/preferences`, and when `preferences.auto_start_gateway`
/// is true POSTs `/api/v1/gateway/start` with `{"confirm": true}` once. Errors
/// (API never reachable, already running, port conflict) are ignored; the
/// regular tray refresh thread reflects the resulting status. Never blocks
/// window creation because it runs on its own thread.
fn spawn_auto_start_gateway(port: Arc<AtomicU16>) {
    let _ = std::thread::Builder::new()
        .name("umr-gateway-autostart".to_string())
        .spawn(move || {
            let bound_port = port.load(Ordering::Relaxed);
            let mut auto_start = false;
            for _ in 0..AUTO_START_PROBE_ATTEMPTS {
                match api_get(bound_port, "/api/v1/desktop/preferences") {
                    Ok(value) => {
                        auto_start = DesktopPreferences::from_api_value(&value).auto_start_gateway;
                        break;
                    }
                    Err(_) => std::thread::sleep(AUTO_START_PROBE_DELAY),
                }
            }
            if !auto_start {
                return;
            }
            let _ = api_post_json(
                bound_port,
                "/api/v1/gateway/start",
                &json!({ "confirm": true }),
            );
        });
}

/// Detached background thread that polls the desktop preferences, gateway
/// status + serving stats each cycle, keeps the tray status text, action
/// enablement and tooltip live, and (on macOS) refreshes the System Stats
/// submenu from local collectors and syncs the `show_in_dock` preference from
/// the API / Settings UI. The sleep between cycles follows the
/// `refresh_interval_secs` preference (default 2 s, clamped 1..=60), fetched
/// from the same `GET /api/v1/desktop/preferences` request that supplies the
/// other tray preferences; changes made in Settings take effect on the next
/// cycle. API failures fall back to the defaults (2 s, all items visible).
fn spawn_tray_refresh<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    port: Arc<AtomicU16>,
    targets: TrayRefreshTargets<R>,
    #[cfg(target_os = "macos")] show_in_dock: Arc<AtomicBool>,
) {
    let _ = std::thread::Builder::new()
        .name("umr-tray-refresh".to_string())
        .spawn(move || loop {
            let bound_port = port.load(Ordering::Relaxed);
            let prefs = match api_get(bound_port, "/api/v1/desktop/preferences") {
                Ok(value) => DesktopPreferences::from_api_value(&value),
                Err(_) => DesktopPreferences::default(),
            };
            refresh_gateway_status(
                &app,
                bound_port,
                &targets.status,
                &targets.start,
                &targets.stop,
            );
            refresh_serving_stats(
                bound_port,
                &targets.serving,
                prefs.number_scale,
                prefs.tray_items.serving,
            );
            #[cfg(target_os = "macos")]
            refresh_system_menu(&targets.system, &prefs.tray_items);
            #[cfg(target_os = "macos")]
            sync_show_in_dock(
                &app,
                &show_in_dock,
                &targets.toggle_dock,
                prefs.show_in_dock,
            );
            std::thread::sleep(Duration::from_secs(prefs.refresh_interval_secs));
        });
}

fn main() {
    let args = Args::parse();
    let registry = resolve_registry(args.registry);
    let (base_url, bound_port) = start_loopback_api(registry, args.port);
    let ui_url = format!("{base_url}/");
    let parsed_url = Url::parse(&ui_url).unwrap_or_else(|e| {
        eprintln!("error: invalid loopback UI URL '{ui_url}': {e}");
        std::process::exit(1);
    });

    let api_port = Arc::new(AtomicU16::new(bound_port));
    let settings_base_url = Arc::new(base_url.clone());

    let app = tauri::Builder::default()
        .manage(SettingsWindowBaseUrl(settings_base_url))
        .menu(build_menu)
        .on_menu_event(|app, event| {
            if event.id().as_ref() == "settings" {
                open_settings_window(app);
            }
        })
        .on_window_event(|window, event| {
            // On macOS closing the main window hides it to the menu bar instead
            // of quitting; the app stays alive and can be reopened from the tray
            // icon or by clicking the Dock icon (`RunEvent::Reopen`). The
            // separate Settings window is NOT intercepted: its red close button
            // destroys it normally so the next Settings… invocation recreates
            // it fresh. Other platforms keep the standard close-quits behaviour.
            #[cfg(target_os = "macos")]
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                if window.label() == WINDOW_LABEL {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (window, event);
        })
        .setup(move |app| {
            // macOS: Dock / Cmd+Tab visibility is a persisted user preference
            // (`show_in_dock`, default true). Regular → Dock icon + Cmd+Tab +
            // menu-bar tray; Accessory → menu-bar tray only. The tray toggle
            // flips this at runtime. Non-macOS platforms are unaffected.
            #[cfg(target_os = "macos")]
            let show_in_dock = Arc::new(AtomicBool::new(read_show_in_dock()));
            #[cfg(target_os = "macos")]
            let _ = app
                .handle()
                .set_activation_policy(if show_in_dock.load(Ordering::Relaxed) {
                    tauri::ActivationPolicy::Regular
                } else {
                    tauri::ActivationPolicy::Accessory
                });

            let mut builder = WebviewWindowBuilder::new(
                app,
                WINDOW_LABEL,
                WebviewUrl::External(parsed_url.clone()),
            )
            .title(WINDOW_TITLE)
            .inner_size(WINDOW_WIDTH, WINDOW_HEIGHT)
            .min_inner_size(WINDOW_MIN_WIDTH, WINDOW_MIN_HEIGHT)
            // Tag the document root with the host OS before the UI
            // loads so app.css can apply platform-specific padding.
            .initialization_script(platform_init_script());

            // Native macOS look: traffic lights overlay the web content with no
            // separate title bar. The UI leaves room for them via CSS (only
            // when `.platform-macos` is set). Other platforms keep the standard
            // decorated OS window frame.
            #[cfg(target_os = "macos")]
            {
                builder = builder
                    .title_bar_style(tauri::TitleBarStyle::Overlay)
                    .hidden_title(true);
            }

            builder.build()?;

            // Menu-bar / system-tray icon with a dropdown menu.
            let header = MenuItemBuilder::with_id("status", TRAY_TOOLTIP)
                .enabled(false)
                .build(app)?;
            let gateway_status_item =
                MenuItemBuilder::with_id("gateway-status", "Gateway: checking…")
                    .enabled(false)
                    .build(app)?;
            let start_gateway_item = MenuItemBuilder::with_id("start-gateway", "Start Gateway")
                .enabled(false)
                .build(app)?;
            let stop_gateway_item = MenuItemBuilder::with_id("stop-gateway", "Stop Gateway")
                .enabled(false)
                .build(app)?;
            let open_item = MenuItemBuilder::with_id("show", "Open UMR").build(app)?;
            let web_item = MenuItemBuilder::with_id("web", "Open Web UI").build(app)?;
            let settings_item = MenuItemBuilder::with_id("settings", "Settings…").build(app)?;
            let hide_item = MenuItemBuilder::with_id("hide", "Hide UMR").build(app)?;
            let quit_item = MenuItemBuilder::with_id("quit", "Quit UMR").build(app)?;

            // Serving Stats submenu: live gateway usage from GET /api/v1/stats.
            let serve_gateway_item =
                MenuItemBuilder::with_id("serve-gw", "Gateway: checking…")
                    .enabled(false)
                    .build(app)?;
            let serve_requests_item =
                MenuItemBuilder::with_id("serve-req", "Requests: …")
                    .enabled(false)
                    .build(app)?;
            let serve_tokens_item = MenuItemBuilder::with_id("serve-tok", "Tokens: …")
                .enabled(false)
                .build(app)?;
            let serve_cost_item = MenuItemBuilder::with_id("serve-cost", "Cost: …")
                .enabled(false)
                .build(app)?;
            let serve_model_1_item = MenuItemBuilder::with_id("serve-model-1", "—")
                .enabled(false)
                .build(app)?;
            let serve_model_2_item = MenuItemBuilder::with_id("serve-model-2", "—")
                .enabled(false)
                .build(app)?;
            let serve_model_3_item = MenuItemBuilder::with_id("serve-model-3", "—")
                .enabled(false)
                .build(app)?;
            let serving_submenu = SubmenuBuilder::new(app, "Serving Stats")
                .item(&serve_gateway_item)
                .item(&serve_requests_item)
                .item(&serve_tokens_item)
                .item(&serve_cost_item)
                .separator()
                .item(&serve_model_1_item)
                .item(&serve_model_2_item)
                .item(&serve_model_3_item)
                .build()?;
            let serving_menu = ServingMenu {
                gateway: serve_gateway_item,
                requests: serve_requests_item,
                tokens: serve_tokens_item,
                cost: serve_cost_item,
                model1: serve_model_1_item,
                model2: serve_model_2_item,
                model3: serve_model_3_item,
            };

            // System Stats submenu (macOS only): live CPU/GPU/memory/thermal/
            // uptime from local read-only system utilities, refreshed ~2s.
            #[cfg(target_os = "macos")]
            let (system_submenu, system_menu) = {
                let sys_cpu_item = MenuItemBuilder::with_id("sys-cpu", "CPU: …")
                    .enabled(false)
                    .build(app)?;
                let sys_gpu_item = MenuItemBuilder::with_id("sys-gpu", "GPU: …")
                    .enabled(false)
                    .build(app)?;
                let sys_mem_item = MenuItemBuilder::with_id("sys-mem", "Memory: …")
                    .enabled(false)
                    .build(app)?;
                let sys_mem_detail_item =
                    MenuItemBuilder::with_id("sys-mem-detail", "Wired · Active · Compressed · Free")
                        .enabled(false)
                        .build(app)?;
                let sys_thermal_item = MenuItemBuilder::with_id("sys-thermal", "Thermal: …")
                    .enabled(false)
                    .build(app)?;
                let sys_uptime_item = MenuItemBuilder::with_id("sys-uptime", "Uptime: …")
                    .enabled(false)
                    .build(app)?;
                let submenu = SubmenuBuilder::new(app, "System Stats")
                    .item(&sys_cpu_item)
                    .item(&sys_gpu_item)
                    .item(&sys_mem_item)
                    .item(&sys_mem_detail_item)
                    .separator()
                    .item(&sys_thermal_item)
                    .item(&sys_uptime_item)
                    .build()?;
                let menu = SystemMenu {
                    cpu: sys_cpu_item,
                    gpu: sys_gpu_item,
                    mem: sys_mem_item,
                    mem_detail: sys_mem_detail_item,
                    thermal: sys_thermal_item,
                    uptime: sys_uptime_item,
                };
                (submenu, menu)
            };

            let mut tray_menu_builder = MenuBuilder::new(app)
                .item(&header)
                .item(&gateway_status_item)
                .item(&start_gateway_item)
                .item(&stop_gateway_item)
                .separator();
            #[cfg(target_os = "macos")]
            {
                tray_menu_builder = tray_menu_builder.item(&system_submenu);
            }
            tray_menu_builder = tray_menu_builder
                .item(&serving_submenu)
                .separator()
                .item(&open_item)
                .item(&web_item)
                .item(&settings_item)
                .separator()
                .item(&hide_item);

            // macOS only: Dock / Cmd+Tab visibility toggle. Label reflects the
            // current persisted preference.
            #[cfg(target_os = "macos")]
            let toggle_dock_item = {
                let label = if show_in_dock.load(Ordering::Relaxed) {
                    "Hide from Dock & Cmd+Tab"
                } else {
                    "Show in Dock & Cmd+Tab"
                };
                let item = MenuItemBuilder::with_id("toggle-dock", label).build(app)?;
                tray_menu_builder = tray_menu_builder.item(&item);
                item
            };

            let tray_menu = tray_menu_builder
                .separator()
                .item(&quit_item)
                .build()?;

            let port_for_browser = Arc::clone(&api_port);
            let port_for_actions = Arc::clone(&api_port);
            let status_for_events = gateway_status_item.clone();
            let start_for_events = start_gateway_item.clone();
            let stop_for_events = stop_gateway_item.clone();
            #[cfg(target_os = "macos")]
            let toggle_dock_for_events = toggle_dock_item.clone();
            #[cfg(target_os = "macos")]
            let show_in_dock_for_events = Arc::clone(&show_in_dock);
            let mut tray_builder = TrayIconBuilder::with_id(TRAY_ID)
                .tooltip(TRAY_TOOLTIP)
                .menu(&tray_menu)
                .show_menu_on_left_click(true)
                .on_menu_event(move |app, event| match event.id().as_ref() {
                    "show" => show_main_window(app),
                    "settings" => open_settings_window(app),
                    "web" => {
                        let port = port_for_browser.load(Ordering::Relaxed);
                        open_in_browser(&format!("http://127.0.0.1:{port}/"));
                    }
                    "hide" => {
                        if let Some(window) = app.get_webview_window(WINDOW_LABEL) {
                            let _ = window.hide();
                        }
                    }
                    #[cfg(target_os = "macos")]
                    "toggle-dock" => {
                        let now_shown = !show_in_dock_for_events.load(Ordering::Relaxed);
                        show_in_dock_for_events.store(now_shown, Ordering::Relaxed);
                        write_show_in_dock(now_shown);
                        let policy = if now_shown {
                            tauri::ActivationPolicy::Regular
                        } else {
                            tauri::ActivationPolicy::Accessory
                        };
                        let _ = app.set_activation_policy(policy);
                        let label = if now_shown {
                            "Hide from Dock & Cmd+Tab"
                        } else {
                            "Show in Dock & Cmd+Tab"
                        };
                        let _ = toggle_dock_for_events.set_text(label);
                    }
                    "quit" => app.exit(0),
                    "start-gateway" => spawn_gateway_action(
                        app.clone(),
                        port_for_actions.load(Ordering::Relaxed),
                        status_for_events.clone(),
                        start_for_events.clone(),
                        stop_for_events.clone(),
                        "/api/v1/gateway/start",
                        "umr-gateway-start",
                    ),
                    "stop-gateway" => spawn_gateway_action(
                        app.clone(),
                        port_for_actions.load(Ordering::Relaxed),
                        status_for_events.clone(),
                        start_for_events.clone(),
                        stop_for_events.clone(),
                        "/api/v1/gateway/stop",
                        "umr-gateway-stop",
                    ),
                    _ => {}
                });

            // macOS: a monochrome template image (alpha-only) so the system
            // recolours it for light/dark menu bars. Other platforms: the app's
            // default window icon, falling back to the template PNG.
            #[cfg(target_os = "macos")]
            {
                let template =
                    tauri::image::Image::from_bytes(include_bytes!("../icons/tray-template.png"))?;
                tray_builder = tray_builder.icon_templated(template);
            }
            #[cfg(not(target_os = "macos"))]
            {
                if let Some(icon) = app.default_window_icon().cloned() {
                    tray_builder = tray_builder.icon(icon);
                } else {
                    let fallback = tauri::image::Image::from_bytes(include_bytes!(
                        "../icons/tray-template.png"
                    ))?;
                    tray_builder = tray_builder.icon(fallback);
                }
            }

            tray_builder.build(app)?;

            // Optional one-shot gateway auto-start (`auto_start_gateway`
            // desktop preference); detached so the window is never blocked.
            spawn_auto_start_gateway(Arc::clone(&api_port));

            spawn_tray_refresh(
                app.handle().clone(),
                Arc::clone(&api_port),
                TrayRefreshTargets {
                    status: gateway_status_item,
                    start: start_gateway_item,
                    stop: stop_gateway_item,
                    serving: serving_menu,
                    #[cfg(target_os = "macos")]
                    system: system_menu,
                    #[cfg(target_os = "macos")]
                    toggle_dock: toggle_dock_item,
                },
                #[cfg(target_os = "macos")]
                Arc::clone(&show_in_dock),
            );
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building UMR desktop");

    app.run(|_app_handle, event| {
        // macOS Dock icon click (applicationShouldHandleReopen): re-show the
        // window if it was hidden to the menu bar.
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            show_main_window(_app_handle);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (_app_handle, event);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_prefs_default_when_missing_or_malformed() {
        for value in [json!({}), json!(null), json!({"preferences": "oops"})] {
            let prefs = DesktopPreferences::from_api_value(&value);
            assert_eq!(prefs, DesktopPreferences::default());
            assert_eq!(prefs.show_in_dock, None);
            assert!(!prefs.auto_start_gateway);
            assert_eq!(prefs.refresh_interval_secs, 2);
            assert_eq!(prefs.number_scale, sysstats::NumberScale::Higher);
            assert_eq!(prefs.tray_items, sysstats::TrayItems::default());
        }
    }

    #[test]
    fn desktop_prefs_parse_all_fields() {
        let value = json!({
            "preferences": {
                "show_in_dock": false,
                "auto_start_gateway": true,
                "refresh_interval_secs": 10,
                "number_scale": "exact",
                "tray_items": {"cpu": false, "gpu": true, "memory": false, "serving": false},
                "enhanced_readability": true
            },
            "path": "/tmp/desktop.json",
            "platform": "macos"
        });
        let prefs = DesktopPreferences::from_api_value(&value);
        assert_eq!(prefs.show_in_dock, Some(false));
        assert!(prefs.auto_start_gateway);
        assert_eq!(prefs.refresh_interval_secs, 10);
        assert_eq!(prefs.number_scale, sysstats::NumberScale::Exact);
        assert!(!prefs.tray_items.cpu);
        assert!(prefs.tray_items.gpu);
        assert!(!prefs.tray_items.memory);
        assert!(!prefs.tray_items.serving);
    }

    #[test]
    fn desktop_prefs_refresh_interval_clamps_and_falls_back() {
        let parse = |v: serde_json::Value| {
            DesktopPreferences::from_api_value(&json!({"preferences": {"refresh_interval_secs": v}}))
                .refresh_interval_secs
        };
        assert_eq!(parse(json!(0)), 1);
        assert_eq!(parse(json!(1)), 1);
        assert_eq!(parse(json!(60)), 60);
        assert_eq!(parse(json!(600)), 60);
        assert_eq!(parse(json!(-5)), 2);
        assert_eq!(parse(json!("fast")), 2);
        assert_eq!(parse(json!(null)), 2);
    }

    #[test]
    fn desktop_prefs_invalid_known_values_use_defaults() {
        let value = json!({
            "preferences": {
                "show_in_dock": "yes",
                "auto_start_gateway": 1,
                "number_scale": "medium",
                "tray_items": {"cpu": "no", "serving": false}
            }
        });
        let prefs = DesktopPreferences::from_api_value(&value);
        assert_eq!(prefs.show_in_dock, None);
        assert!(!prefs.auto_start_gateway);
        assert_eq!(prefs.number_scale, sysstats::NumberScale::Higher);
        assert!(prefs.tray_items.cpu);
        assert!(!prefs.tray_items.serving);
    }

    #[test]
    fn desktop_prefs_accepts_bare_preferences_object() {
        let value = json!({"auto_start_gateway": true, "refresh_interval_secs": 5});
        let prefs = DesktopPreferences::from_api_value(&value);
        assert!(prefs.auto_start_gateway);
        assert_eq!(prefs.refresh_interval_secs, 5);
        assert_eq!(prefs.tray_items, sysstats::TrayItems::default());
    }
}
