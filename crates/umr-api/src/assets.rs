//! Embedded static browser UI assets (M6.6a).
//!
//! No Node/npm build step: the vanilla HTML/CSS/JS files live under
//! `crates/umr-api/assets/` and are compiled into the binary with
//! `include_str!`, so the `umr-api` executable is self-contained.

/// Bundled index page.
pub const INDEX_HTML: &str = include_str!("../assets/index.html");
/// Bundled stylesheet.
pub const APP_CSS: &str = include_str!("../assets/app.css");
/// Bundled browser application script.
pub const APP_JS: &str = include_str!("../assets/app.js");

/// Resolve a static asset path to `(content_type, body)`.
///
/// Only the three known embedded assets are served; everything else returns
/// `None` so the router can emit a JSON 404.
pub fn static_asset(path: &str) -> Option<(&'static str, &'static str)> {
    match path {
        "/" | "/index.html" => Some(("text/html; charset=utf-8", INDEX_HTML)),
        "/app.css" => Some(("text/css; charset=utf-8", APP_CSS)),
        "/app.js" => Some(("application/javascript; charset=utf-8", APP_JS)),
        _ => None,
    }
}
