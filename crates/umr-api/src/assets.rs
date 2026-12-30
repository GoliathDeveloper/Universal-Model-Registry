//! Embedded static browser UI assets (M6.6a).
//!
//! No Node/npm build step: the vanilla HTML/CSS/JS files live under
//! `crates/umr-api/assets/` and are compiled into the binary with
//! `include_str!`, so the `umr-api` executable is self-contained. The browser
//! app is native ES modules: `/app.js` (entry) imports the view modules under
//! `/js/*.js`.

/// Bundled index page.
pub const INDEX_HTML: &str = include_str!("../assets/index.html");
/// Bundled stylesheet.
pub const APP_CSS: &str = include_str!("../assets/app.css");
/// Bundled browser application entry module.
pub const APP_JS: &str = include_str!("../assets/app.js");

/// Bundled UI module `agents.js`.
pub const JS_AGENTS: &str = include_str!("../assets/js/agents.js");

/// Bundled UI module `compatibility.js`.
pub const JS_COMPATIBILITY: &str = include_str!("../assets/js/compatibility.js");

/// Bundled UI module `core.js`.
pub const JS_CORE: &str = include_str!("../assets/js/core.js");

/// Bundled UI module `dashboard.js`.
pub const JS_DASHBOARD: &str = include_str!("../assets/js/dashboard.js");

/// Bundled UI module `deployments.js`.
pub const JS_DEPLOYMENTS: &str = include_str!("../assets/js/deployments.js");

/// Bundled UI module `gateway.js`.
pub const JS_GATEWAY: &str = include_str!("../assets/js/gateway.js");

/// Bundled UI module `import.js`.
pub const JS_IMPORT: &str = include_str!("../assets/js/import.js");

/// Bundled UI module `models.js`.
pub const JS_MODELS: &str = include_str!("../assets/js/models.js");

/// Bundled UI module `nav.js`.
pub const JS_NAV: &str = include_str!("../assets/js/nav.js");

/// Bundled UI module `openrouter-actions.js`.
pub const JS_OPENROUTER_ACTIONS: &str = include_str!("../assets/js/openrouter-actions.js");

/// Bundled UI module `openrouter-core.js`.
pub const JS_OPENROUTER_CORE: &str = include_str!("../assets/js/openrouter-core.js");

/// Bundled UI module `openrouter-panels.js`.
pub const JS_OPENROUTER_PANELS: &str = include_str!("../assets/js/openrouter-panels.js");

/// Bundled UI module `openrouter-reconcile.js`.
pub const JS_OPENROUTER_RECONCILE: &str = include_str!("../assets/js/openrouter-reconcile.js");

/// Bundled UI module `profiles.js`.
pub const JS_PROFILES: &str = include_str!("../assets/js/profiles.js");

/// Bundled UI module `providers.js`.
pub const JS_PROVIDERS: &str = include_str!("../assets/js/providers.js");

/// Bundled UI module `remote-access.js`.
pub const JS_REMOTE_ACCESS: &str = include_str!("../assets/js/remote-access.js");

/// Bundled UI module `settings-actions.js`.
pub const JS_SETTINGS_ACTIONS: &str = include_str!("../assets/js/settings-actions.js");

/// Bundled UI module `settings-core.js`.
pub const JS_SETTINGS_CORE: &str = include_str!("../assets/js/settings-core.js");

/// Bundled UI module `settings-panes.js`.
pub const JS_SETTINGS_PANES: &str = include_str!("../assets/js/settings-panes.js");

/// Bundled UI module `settings-view.js`.
pub const JS_SETTINGS_VIEW: &str = include_str!("../assets/js/settings-view.js");

/// Bundled UI module `stats.js`.
pub const JS_STATS: &str = include_str!("../assets/js/stats.js");

/// Bundled UI module `sync.js`.
pub const JS_SYNC: &str = include_str!("../assets/js/sync.js");

/// Bundled UI module `usage-core.js`.
pub const JS_USAGE_CORE: &str = include_str!("../assets/js/usage-core.js");

/// Bundled UI module `usage-parts.js`.
pub const JS_USAGE_PARTS: &str = include_str!("../assets/js/usage-parts.js");

/// Bundled UI module `usage-settings.js`.
pub const JS_USAGE_SETTINGS: &str = include_str!("../assets/js/usage-settings.js");

/// Bundled UI module `usage-view.js`.
pub const JS_USAGE_VIEW: &str = include_str!("../assets/js/usage-view.js");

/// Resolve a static asset path to `(content_type, body)`.
///
/// Only the known embedded assets are served; everything else returns `None`
/// so the router can emit a JSON 404.
pub fn static_asset(path: &str) -> Option<(&'static str, &'static str)> {
    const JS: &str = "application/javascript; charset=utf-8";
    match path {
        "/" | "/index.html" => Some(("text/html; charset=utf-8", INDEX_HTML)),
        "/app.css" => Some(("text/css; charset=utf-8", APP_CSS)),
        "/app.js" => Some((JS, APP_JS)),
        "/js/agents.js" => Some((JS, JS_AGENTS)),
        "/js/compatibility.js" => Some((JS, JS_COMPATIBILITY)),
        "/js/core.js" => Some((JS, JS_CORE)),
        "/js/dashboard.js" => Some((JS, JS_DASHBOARD)),
        "/js/deployments.js" => Some((JS, JS_DEPLOYMENTS)),
        "/js/gateway.js" => Some((JS, JS_GATEWAY)),
        "/js/import.js" => Some((JS, JS_IMPORT)),
        "/js/models.js" => Some((JS, JS_MODELS)),
        "/js/nav.js" => Some((JS, JS_NAV)),
        "/js/openrouter-actions.js" => Some((JS, JS_OPENROUTER_ACTIONS)),
        "/js/openrouter-core.js" => Some((JS, JS_OPENROUTER_CORE)),
        "/js/openrouter-panels.js" => Some((JS, JS_OPENROUTER_PANELS)),
        "/js/openrouter-reconcile.js" => Some((JS, JS_OPENROUTER_RECONCILE)),
        "/js/profiles.js" => Some((JS, JS_PROFILES)),
        "/js/providers.js" => Some((JS, JS_PROVIDERS)),
        "/js/remote-access.js" => Some((JS, JS_REMOTE_ACCESS)),
        "/js/settings-actions.js" => Some((JS, JS_SETTINGS_ACTIONS)),
        "/js/settings-core.js" => Some((JS, JS_SETTINGS_CORE)),
        "/js/settings-panes.js" => Some((JS, JS_SETTINGS_PANES)),
        "/js/settings-view.js" => Some((JS, JS_SETTINGS_VIEW)),
        "/js/stats.js" => Some((JS, JS_STATS)),
        "/js/sync.js" => Some((JS, JS_SYNC)),
        "/js/usage-core.js" => Some((JS, JS_USAGE_CORE)),
        "/js/usage-parts.js" => Some((JS, JS_USAGE_PARTS)),
        "/js/usage-settings.js" => Some((JS, JS_USAGE_SETTINGS)),
        "/js/usage-view.js" => Some((JS, JS_USAGE_VIEW)),
        _ => None,
    }
}
