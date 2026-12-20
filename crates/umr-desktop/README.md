# umr-desktop (M6 increment 6b)

Thin **Tauri 2** desktop shell over the `umr-api` loopback local API and its
embedded vanilla browser UI (M6.6a).

- **No duplicated service logic.** `umr-desktop` starts the `umr-api` server
  **in-process** on an ephemeral `127.0.0.1` port (background thread, blocking
  `std::net::TcpListener`, no tokio/axum) and opens a Tauri window at
  `http://127.0.0.1:<port>/`. The embedded UI fetches same-origin
  `/api/v1/...`, so there is no CORS surface and every route goes straight to
  the existing `umr-config` / `umr-adapters` / `umr-core` service layer.
- **Excluded from the default workspace.** This crate is its own standalone
  workspace (`[workspace]` in its `Cargo.toml`) and is *not* a member of the
  root UMR workspace. The core `cargo build --workspace` / `cargo test
  --workspace` / clippy gate stays light and never compiles Tauri's large
  dependency tree.
- **Same sandboxing as 6a.** Loopback-only binding, `confirm: true` on every
  mutation, backup-before-write, secret references only (never raw values).

## Layout

```
crates/umr-desktop/
├── Cargo.toml            # standalone [workspace]; tauri 2 + umr-api path dep
├── build.rs              # tauri_build::build()
├── tauri.conf.json       # productName UMR, id dev.umr.desktop, frontendDist ../umr-api/assets
├── capabilities/
│   └── default.json      # main window capability (`core:default`)
├── icons/icon.png        # minimal 32x32 RGBA icon for the window/context
├── icons/tray-template.png # 44x44 monochrome (alpha-only) macOS menu-bar template icon
└── src/main.rs           # bind loopback API in-process, open WebviewWindow + tray/menu-bar icon
```

## OS support matrix

| Platform | Webview runtime | Window chrome | Packaging |
|----------|-----------------|---------------|-----------|
| **macOS** | WKWebView (built into the OS) | Native overlay title bar (`TitleBarStyle::Overlay` + `hidden_title`) with traffic lights over the content; native app menu (UMR/Edit/Window); menu-bar tray icon (template image) with dropdown; close hides to menu bar (reopen via tray or Dock); sidebar reserves ~80px for the traffic lights via `.platform-macos` | `.app` bundle via `installer/scripts/bundle-macos-app.sh` (ad-hoc signed; Developer ID + notarization for distribution) |
| **Linux** | WebKitGTK (`webkit2gtk-4.1` runtime); build needs `libwebkit2gtk-4.1-dev`, `libgtk-3-dev`, `libayatana-appindicator3-dev`, `librsvg2-dev`, `patchelf`; **runtime** needs `libayatana-appindicator3` (AppIndicator) for the tray icon to appear | Standard decorated OS window, default platform menu, system-tray icon with dropdown menu; normal close quits | Desktop packaging (`.deb` / AppImage) is a follow-up (Tauri bundler or dedicated script) |
| **Windows** | Microsoft Edge WebView2 runtime (preinstalled on Windows 10/11; installable bootstrapper on older 10) | Standard decorated OS window, default platform menu, system-tray icon (notification area) with dropdown menu; normal close quits | Desktop packaging (MSI/NSIS) is a follow-up |

The **browser UI served by `umr-api` is fully OS-agnostic** and is the fallback
for any platform that cannot or does not want to run the Tauri shell: any
modern browser on Linux, Windows or macOS can open `http://127.0.0.1:<port>/`
(the same assets, zero platform-specific code required). Styling defaults to a
normal decorated window; the macOS traffic-light inset only applies when the
shell injects the `.platform-macos` root class before load.

Cross-platform compilation of the desktop crate is checked in CI by
`.github/workflows/desktop.yml` (`cargo check` matrix over `macos-14`,
`ubuntu-latest`, `windows-latest`, with the Tauri 2 Linux system deps installed
on Ubuntu).

## Native macOS window + menu

On macOS the main window uses Tauri 2's `TitleBarStyle::Overlay` plus
`hidden_title(true)` so the traffic-light controls overlay the web content with
no separate title bar (the window is a native, embedded-feeling content view).
The window opens at `1200x800` with a `900x600` minimum inner size and the title
`UMR — Universal Model Registry`. All of this is inside
`#[cfg(target_os = "macos")]`; other platforms get the standard decorated
window with the same title/size/min-size and the platform default menu.

The shell also injects a pre-load initialization script that tags
`document.documentElement` with `platform-macos` / `platform-windows` /
`platform-linux` (from `std::env::consts::OS`), so `app.css` can gate the
macOS-only sidebar/toolbar padding and the UI remains clean in a plain browser
(no platform class).

A native application menu is installed on macOS via
`tauri::menu::{MenuBuilder, SubmenuBuilder, AboutMetadata}`:

- **UMR** — About UMR, Settings… (⌘,), Hide, Hide Others, Show All, Quit UMR (Cmd+Q)
  (Settings… opens or focuses the separate native **UMR Settings** window — see
  below)
- **Edit** — Undo, Redo, Cut, Copy, Paste, Select All (makes Cmd+C/V/X/A/Z work
  inside the WKWebView inputs)
- **Window** — Minimize, Zoom, Close Window

Non-macOS builds fall back to the platform default menu. The API-server startup
and ephemeral loopback URL logic are unchanged.

### Separate native Settings window

The macOS app-menu **Settings…** (⌘,) item and the tray **Settings…** item open
a dedicated secondary window (`label = "settings"`, title `UMR Settings`,
`1040x760` default, `820x560` minimum, resizable) instead of switching tabs in
the main window. It loads the loopback UI at `<base_url>/#settings-window`, which
renders the Settings screen in a settings-only layout (inner categories column +
right pane, no main sidebar/topbar). On macOS the window uses the same
`TitleBarStyle::Overlay` + `hidden_title(true)` treatment as the main window,
with a draggable top strip in the categories column that reserves space for the
overlaid traffic lights; other platforms get a standard decorated window. If the
Settings window is already open, invoking Settings… shows/unminimizes/focuses it.

Closing the Settings window with its red button destroys it normally (the
macOS hide-on-close interception applies only to the main `main` window), so the
next Settings… invocation recreates it fresh. The main window is unaffected
either way — it can stay hidden to the menu bar while Settings is open.

Both windows are covered by `capabilities/default.json` (`"windows": ["main",
"settings"]`) so the drag region and standard core permissions apply to each.

### Window dragging (macOS overlay title bar)

Because both windows use `TitleBarStyle::Overlay` + `hidden_title(true)` on
macOS (no OS title bar), they are dragged via in-webview drag regions:

- **Main window** — the full `.sidebar-header` strip (wordmark/title area) and
  the `.topbar` strip across the top of the main content. Both carry
  `data-tauri-drag-region="deep"`, so clicks on their text children also drag;
  interactive controls (`button`, `a`, `input`, `select`, `textarea`, `label`,
  `summary`) still block drag and remain clickable.
- **Settings window** — the `.settings-nav-header` (categories column top) and a
  transparent `.settings-drag-strip` spanning the top edge of the window in both
  columns. The strip sits in reserved top padding, so it never covers category
  buttons or pane controls; on macOS the header keeps the ~78px left / ~36px top
  inset for the overlaid traffic lights.

Double-clicking any drag region zooms/maximizes the window (on macOS this is
handled on mouse-up so a moving cursor cancels it). This uses Tauri 2's built-in
drag-region script (`plugin:window|start_dragging` and
`plugin:window|internal_toggle_maximize`); the capability explicitly grants
`core:window:allow-start-dragging`, `core:window:allow-internal-toggle-maximize`
and `core:window:allow-toggle-maximize` for both windows (`core:window:default`
also covers `allow-is-maximized` and `allow-internal-toggle-maximize`, but
`start-dragging` is not in the default set).

**Remote-origin IPC ACL:** the UI is loaded from the loopback HTTP server
(`http://127.0.0.1:<port>/`), which Tauri treats as a *remote* origin. Tauri 2
capability permissions (including `core:window:allow-start-dragging`) only apply
to remote origins when the capability declares `remote.urls`, so
`capabilities/default.json` declares:

```json
"remote": {
  "urls": ["http://127.0.0.1:*", "http://localhost:*"]
}
```

Patterns follow the standard URLPattern constructor-string syntax (the bare
`http://127.0.0.1:*` pattern matches any loopback port, path, query and hash).
Without `remote.urls`, the `plugin:window|start_dragging` IPC invoke from the
embedded UI is denied even though the window has the drag-region attributes and
the permission is granted. The shell only binds `127.0.0.1`; an IPv6 literal
pattern (`http://[::1]:*`) is rejected by Tauri's URLPattern parser and is not
listed. On Linux/Windows the standard decorated OS title bar is still present,
so the drag regions are harmless and layout is unchanged.

## Menu-bar / system-tray icon

UMR registers a Tauri 2 tray icon (`TrayIconBuilder`, id `umr-tray`, tooltip
`UMR — Universal Model Registry`) in the `Builder` setup hook with a dropdown
menu that doubles as a live control surface:

- **UMR — Universal Model Registry** (`status`, disabled header item)
- **Gateway: …** (`gateway-status`, disabled dynamic status item) — refreshed
  every tray cycle (default 2 s, configurable via `refresh_interval_secs`) from
  `GET /api/v1/gateway/status` on the in-process loopback API:
  `Gateway: checking…` at startup → `Gateway: stopped` →
  `Gateway: running — http://127.0.0.1:<port>` → `Gateway: error — <message>`
  when an action fails → `Gateway: unknown (API unreachable)` when the poll
  cannot reach the API. The same text is applied to the tray tooltip.
  At startup a detached one-shot thread honours `auto_start_gateway` (see
  **Desktop preferences** below).
- **Start Gateway** (`start-gateway`) — enabled only while the gateway is
  stopped; spawns a short-lived background thread that `POST`s
  `/api/v1/gateway/start` with `{"confirm": true}` (default gateway port) and
  refreshes the status item. API errors (e.g. port 8765 already in use) are
  surfaced verbatim in the status item as `Gateway: error — <message>`.
- **Stop Gateway** (`stop-gateway`) — enabled only while the gateway is
  running; spawns a background thread that `POST`s `/api/v1/gateway/stop` with
  `{"confirm": true}` and refreshes the status item.
- — separator —
- **System Stats ▸** (macOS only, submenu of disabled text items refreshed
  each tray cycle from local read-only system utilities by `src/sysstats.rs`;
  measurements on an Apple M4 Pro put a full collection at ~55–80 ms). Items
  disabled via `tray_items` show `CPU: hidden in Settings` /
  `GPU: hidden in Settings` / `Memory: hidden in Settings` in place of their
  live text (Tauri menu items do not support reliable visibility toggling, so
  hiding is text-based; `tray_items.memory = false` hides both `sys-mem` and
  `sys-mem-detail`; `thermal`/`uptime` are not controlled by `tray_items`):
  - `CPU: <%> · <N> cores · load <1m> <5m> <15m>` (`sys-cpu`) — aggregate
    busy percent from `ps -A -o %cpu=` divided by `hw.ncpu` (fast, ~11 ms;
    the parser also understands `top -l 1`'s `CPU usage:` line), core count
    from `sysctl -n hw.ncpu`, load average from `sysctl -n vm.loadavg`.
  - `GPU: <%> · <GB>` (`sys-gpu`) — `Device Utilization %` and `In use
    system memory` (falling back to `Alloc system memory`, bytes reported as
    GB) parsed from `ioreg -r -d 1 -w 0 -c IOAccelerator`.
  - `Memory: <used> / <total> used` (`sys-mem`) — wired + active + compressed
    pages from `vm_stat` × `hw.pagesize`, total from `hw.memsize`.
  - `Wired <GB> · Active <GB> · Compressed <GB> · Free <GB>`
    (`sys-mem-detail`) — the full `vm_stat` page breakdown.
  - `Thermal: <limit>` / `Thermal: —` (`sys-thermal`) — `pmset -g therm`
    (`CPU_Scheduler_Limit` / `CPU_Speed_Limit`); hosts that only report "No
    thermal warning level has been recorded" show `—`.
  - `Uptime: <2h 56m | 3d 4h>` (`sys-uptime`) — from `sysctl -n kern.boottime`.
  - Any command failure/empty output degrades to `—`, never panics; the
    submenu is omitted entirely on Linux/Windows.
- **Serving Stats ▸** (all platforms, submenu of disabled text items refreshed
  each tray cycle from `GET /api/v1/stats`). Token/count figures follow
  `number_scale`: `"higher"` (default) uses the compact suffix
  (`Tokens: 912.8K (prompt 882.4K · output 30.4K)`, `9.0K tok`), while
  `"exact"` uses comma-separated digits
  (`Tokens: 912,812 (prompt 882,400 · output 30,400)`, `9,000 tok`). Cost keeps
  its fixed `$0.00xx` USD style and System Stats memory/GPU stay GB/% (the
  preference applies to count/token figures). When `tray_items.serving` is
  `false`, `serve-req`, `serve-tok`, `serve-cost` and `serve-model-*` show
  `Serving stats hidden in Settings` while `serve-gw` keeps showing live
  gateway status:
  - `Gateway: running — http://127.0.0.1:<port>/` or `Gateway: stopped`
    (`serve-gw`)
  - `Requests: N · Last latency: X ms` (`serve-req`; latency `—` when no
    usage aggregate is present)
  - `Tokens: 912.8K (prompt 882.4K · output 30.4K)` (`serve-tok`)
  - `Cost: $0.0021` (`serve-cost`)
  - top three models by total tokens: `model — N req · X tok`
    (`serve-model-1`/`-2`/`-3`, `—` when none)
  - When the gateway is stopped the counters show zero/`—`; if the loopback
    API is unreachable every item shows `Stats: unavailable (API unreachable)`
    (the existing `gateway-status` item independently shows
    `Gateway: unknown (API unreachable)`).
- — separator —
- **Open UMR** (`show`) — show, unminimize and focus the main window
- **Open Web UI** (`web`) — open `http://127.0.0.1:<api_port>/` in the default
  browser (`open` on macOS, `xdg-open` on Linux, `cmd /C start "" <url>` on
  Windows); the bound loopback port is shared with the handler via
  `Arc<AtomicU16>`
- **Settings…** (`settings`) — open the separate native **UMR Settings** window
  (or show/unminimize/focus it if already open); same handler as the macOS
  app-menu **Settings…** (⌘,) item
- — separator —
- **Hide UMR** (`hide`) — hide the main window
- **Hide from Dock & Cmd+Tab** / **Show in Dock & Cmd+Tab** (`toggle-dock`, macOS
  only) — toggles Dock and Cmd+Tab visibility by switching the activation policy
  between `Regular` (Dock icon + Cmd+Tab + menu-bar tray) and `Accessory`
  (menu-bar tray only). The label reflects the current state and the choice is
  persisted in `~/.config/umr/desktop.json` as `{"show_in_dock": true|false}`
  (default `true` — shown in Dock and Cmd+Tab on first launch; missing,
  unreadable or malformed files fall back to shown). On Unix the config directory
  is created `0o700` and the file `0o600` (best-effort). The menu-bar tray icon
  is always present in both modes. Cmd+Tab visibility specifically requires the
  `Regular` activation policy (macOS accessory apps do not appear in Cmd+Tab).
  Changes to `show_in_dock` made from the UI's Settings tab (via
  `PUT /api/v1/desktop/preferences`, which writes `desktop.json`) are applied
  live by the tray refresh thread, which polls
  `GET /api/v1/desktop/preferences` each cycle and reconciles the in-memory
  preference, activation policy and tray label (the tray toggle stays in sync;
  the toggle write preserves any other keys in `desktop.json`).
- — separator —
- **Quit UMR** (`quit`) — `app.exit(0)`, which quits even on macOS where close
  only hides

### Desktop preferences consumed by the tray

The shell reads `GET /api/v1/desktop/preferences` once per tray refresh cycle
(and leniently falls back to defaults on any API/parse failure), so changes
saved from the Settings screen via `PUT /api/v1/desktop/preferences` take effect
on the next cycle without restarting the app:

- **`auto_start_gateway`** (default `false`) — at startup, after the app is set
  up, a detached one-shot thread probes
  `GET /api/v1/desktop/preferences` (up to 25 × 200 ms) without blocking window
  creation. When `preferences.auto_start_gateway` is `true` it `POST`s
  `/api/v1/gateway/start` with `{"confirm": true}` once and ignores errors
  (already running, port conflict); the regular refresh thread then shows the
  resulting status. When `false` it does nothing.
- **`refresh_interval_secs`** (default `2`, clamped `1..=60`) — the tray
  refresh loop sleeps this long between cycles instead of a fixed 2 s. The
  pref is read from the same `GET /api/v1/desktop/preferences` request that
  supplies `show_in_dock`, `number_scale` and `tray_items`; invalid/missing
  values fall back to 2 s.
- **`number_scale`** (`"higher"` default | `"exact"`) — controls token/count
  formatting in Serving Stats (total/prompt/output tokens and per-model token
  rows): compact `912.8K` vs exact comma-separated `912,812`. Cost stays
  `$0.00xx`, and System Stats memory/GPU remain GB/% (not count figures).
- **`tray_items`** (`{cpu, gpu, memory, serving}`, each default `true`) —
  disabled System Stats items show `<item>: hidden in Settings`
  (`memory=false` hides both `sys-mem` and `sys-mem-detail`);
  `serving=false` replaces the serving metrics/rows with
  `Serving stats hidden in Settings` while keeping `serve-gw` live. With all
  flags `true` the output matches the original behaviour. Native menu items do
  not support reliable visibility toggling, so hiding is text-based (items
  remain present but show the placeholder rather than live values).
- **`show_in_dock`** (default `true`, macOS only) — reconciled from the same
  response into the activation policy, in-memory toggle and tray label, with a
  file-write consistency guard around the tray toggle's `desktop.json` write.
- The Settings window's own `PUT` writes the shared `desktop.json`; the shell
  never writes the other prefs itself (only the tray dock toggle writes
  `show_in_dock`, preserving any sibling keys).

Both stats submenus are **text-only live readouts** native menus support; the
app's in-window **Stats** tab remains the richer surface with cards, per-model
breakdowns and graphs. The System Stats parsers/formatters and the Serving
Stats label derivation live in `src/sysstats.rs` and are unit-tested with
literal fixtures (no host commands in tests); preference parsing (`DesktopPreferences`)
is unit-tested in `src/main.rs`.

The gateway controls talk to the same in-process loopback API the browser UI
uses, via a tiny standard-library HTTP/1.1 JSON client in `main.rs`
(`api_get` / `api_post_json`, blocking `TcpStream` with short timeouts and
`Connection: close`; `serde_json` parses the body). Network/HTTP work always
happens on detached background threads so the menu never blocks; the poll
thread updates the menu items through their cloneable `MenuItem` handles and
ignores setter errors. All gateway mutations still require `confirm: true` and
bind only `127.0.0.1`. The threads die with the process.

The menu-bar tray icon is always present regardless of Dock/Cmd+Tab visibility.
Clicking the icon opens the menu on left click
(`show_menu_on_left_click(true)`). On macOS the icon uses the monochrome
`icons/tray-template.png` (black-with-alpha 44x44 "U" mark) via
`icon_templated` so the system recolours it for light/dark menu bars. On
other platforms the tray uses the app's default window icon (falling back to
the template PNG).

### macOS close-to-menu-bar behaviour

On macOS `WindowEvent::CloseRequested` is intercepted for the main window only
(`window.label() == "main"`): it is hidden (`prevent_close()` + `hide()`)
rather than destroyed, so the app keeps running in the menu bar. Reopen it from
the tray's **Open UMR** or by clicking the Dock icon — `RunEvent::Reopen`
shows/unminimizes/focuses the main window again. The separate **UMR Settings**
window is not intercepted: its red close button destroys it normally, and
Settings… recreates it fresh next time.
**Quit UMR** in the tray or the app menu (Cmd+Q) exits cleanly. On Linux and
Windows the close button behaves normally (quits the app) and the tray icon
lives in the system tray / notification area.

### Linux runtime note

Tauri 2 uses AppIndicator (via `tray-icon`) on Linux. The tray icon requires
`libayatana-appindicator3` at runtime (for Debian/Ubuntu:
`libayatana-appindicator3-1`, installed with the `-dev` package at build
time); without it the tray icon will not appear even though the app runs. Window vibrancy was intentionally
left out: Tauri's `effects()` requires a transparent window plus the
`macos-private-api` feature; that can be added later if the UI restyle wants it.

## macOS `.app` bundle

`installer/scripts/bundle-macos-app.sh` builds the crate and assembles a standard
local bundle at `dist/UMR.app` (macOS only):

```sh
# Debug build + bundle
installer/scripts/bundle-macos-app.sh

# Release build + bundle (optimized)
installer/scripts/bundle-macos-app.sh --release

# Reuse an existing binary (no cargo build)
installer/scripts/bundle-macos-app.sh --no-build

# Launch the app (Dock icon, native menu)
open dist/UMR.app
```

The generated `Info.plist` deliberately omits `LSUIElement`, so the bundle
launches as a regular app (Dock icon + Cmd+Tab) by default; the runtime
`show_in_dock` preference then decides the activation policy. The bundle contains:

```
dist/UMR.app/Contents/
├── Info.plist              # UMR / Universal Model Registry, dev.umr.desktop, v0.1.0,
│                           # LSMinimumSystemVersion 10.15, NSHighResolutionCapable,
│                           # LSApplicationCategoryType developer-tools, ATS local networking
│                           # (no LSUIElement: regular app by default)
├── PkgInfo                 # APPL????
├── MacOS/umr-desktop       # built binary
└── Resources/AppIcon.icns  # generated from icons/icon.png via sips + iconutil
                            # (falls back to AppIcon.png if tools are unavailable)
```

The script ad-hoc signs the bundle (`codesign --force --deep --sign -`) so it
launches locally. **Ad-hoc signing is for local use only.** Real distribution
(Download/Applications without Gatekeeper warnings) requires an Apple Developer
ID certificate (`Developer ID Application`), codesigning with that identity, and
notarization (`notarytool`) + stapling. Also note the checked-in
`icons/icon.png` is only 32x32, so the generated `.icns` is upscaled; replace it
with a 1024x1024 source for a crisp Dock icon.

## Run / build

From the repository root:

```sh
# Type-check (fetches/builds Tauri's dependency tree on first run — several minutes)
cargo check --manifest-path crates/umr-desktop/Cargo.toml

# Run against a registry (defaults to $UMR_CONFIG or ~/.config/umr/registry.jsonc)
cargo run --manifest-path crates/umr-desktop/Cargo.toml -- --registry ~/.config/umr/registry.jsonc

# Pin the API port instead of letting the OS choose a free ephemeral loopback port
cargo run --manifest-path crates/umr-desktop/Cargo.toml -- --port 8787

# Release build (bundle disabled in tauri.conf.json; produces target/release/umr-desktop)
cargo build --release --manifest-path crates/umr-desktop/Cargo.toml
```

CLI flags:

- `--registry <PATH>` — registry `.jsonc` file; precedence `--registry` >
  `$UMR_CONFIG` > `$HOME/.config/umr/registry.jsonc`.
- `--port <N>` — loopback port for the in-process API; `0` (default) picks a
  free ephemeral port on `127.0.0.1`. If binding fails the process prints a
  clear error and exits non-zero before creating a window.

## Platform requirements

- **macOS** — WKWebView (built into the OS); needs the Xcode command-line
  tools. `.app` bundle via `installer/scripts/bundle-macos-app.sh`.
- **Linux** — at build time `libwebkit2gtk-4.1-dev`, `libgtk-3-dev`,
  `libayatana-appindicator3-dev`, `librsvg2-dev`, `patchelf`; at run time a
  WebKitGTK 4.1 (`webkit2gtk-4.1`) runtime plus `libayatana-appindicator3`
  (AppIndicator) for the system-tray icon to show. Standard decorated window;
  `.deb` / AppImage packaging is a later increment.
- **Windows** — Microsoft Edge **WebView2** runtime (ships with Windows 10/11,
  installable via the Evergreen bootstrapper on older Windows 10); standard
  decorated window with a notification-area tray icon; MSI/NSIS packaging is a
  later increment.

`bundle.active` is `false` in `tauri.conf.json` so check/build does not require
platform bundlers (`.app`/`.dmg`, `.deb`/`.AppImage`, `.msi`/NSIS). That is a
later release increment.

## Standalone browser UI remains available

The loopback API + embedded browser UI can still be run without the desktop
shell via the `umr-api` binary (M6.6a):

```sh
cargo run -p umr-api -- --registry ~/.config/umr/registry.jsonc --port 8787
# then open http://127.0.0.1:8787/ in a browser
```

Both hosts serve the identical `crates/umr-api/assets/` UI and `/api/v1`
surface.
