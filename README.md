# UMR — Universal Model Registry

UMR is a local-first, cross-platform hub for managing AI inference providers,
model deployments, credentials, profiles and coding-agent integrations from one
central source of truth. The canonical registry is a human-editable `.jsonc`
file; secrets live **only** as references to an OS credential store or the
environment — never as plaintext in the registry or SQLite.

- **One shared core** (`umr-core` / `umr-config` / `umr-adapters` / `umr-providers`)
  powers every surface: the **CLI** (`umr`), the **loopback local API + browser
  UI** (`umr-api`), the **Tauri 2 desktop shell** (`umr-desktop`) and the
  optional **inference gateway** (`umr serve`).
- **Cross-platform**, synchronous Rust workspace (no async runtime required).

## Workspace layout

| Crate | Purpose |
|-------|---------|
| `crates/umr-core` | Domain types: registry, providers, deployments, models, profiles, agents, secrets, protocols, tri-state capabilities. |
| `crates/umr-config` | JSONC parse/save (comment-preserving), JSON Schema validation, atomic registry I/O. |
| `crates/umr-adapters` | Agent detection, import proposals, native sync (OpenCode, Pi), six agent import adapters (OpenCode, Pi, Claude, Gemini, Aider, Codex), drift, secret-migration planning. |
| `crates/umr-providers` | Provider health checks, local inference-server discovery (oMLX/llama.cpp/mlx_lm), `/v1/models` + `/v1/status` telemetry, registry import, local drift reconciliation. |
| `crates/umr-secrets` | Secret reference resolution, redaction, env + in-memory stores, opt-in macOS Keychain backend (`keychain` feature). |
| `crates/umr-storage` | SQLite operational store (derived health/sync/import history only — never credentials). |
| `crates/umr-models`, `crates/umr-profiles` | Model metadata and profile helpers. |
| `crates/umr-cli` | The `umr` binary — all CLI surfaces (spec §15). |
| `crates/umr-gateway` | Optional inference gateway library: resolver, routing policies (round-robin, least-loaded, affinity, health pre-filter), canonical request + protocol codecs (OpenAI chat/compatible/responses, Anthropic, Gemini), fallback, circuit breaker, inbound HTTP server. |
| `crates/umr-api` | Loopback local HTTP API (`/api/v1/...`) + embedded static browser UI (spec §16). |
| `crates/umr-desktop` | Thin **Tauri 2** desktop shell over `umr-api`. Standalone workspace member-**excluded** crate so Tauri's dependency tree never slows the default gate (`cargo run --manifest-path crates/umr-desktop/Cargo.toml`). |
| `schemas/` | Versioned JSON Schema for the registry. |
| `installer/` | Background-sync units (systemd/launchd), release build/verify scripts, signing guide. |
| `Markdowns/` | Project documentation: process, design docs, audit reports, checkpoints, roadmap (`09-what-remains.md`). |

## Build & test

```bash
cargo build --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo test --workspace
```

The desktop shell is built separately (it is excluded from the default workspace):

```bash
cargo check --manifest-path crates/umr-desktop/Cargo.toml
cargo run   --manifest-path crates/umr-desktop/Cargo.toml -- --registry ~/.config/umr/registry.jsonc
```

## Quick start (CLI)

```bash
# Create a registry and validate it
umr --registry ./registry.jsonc init
umr --registry ./registry.jsonc validate

# Providers & models
umr --registry ./registry.jsonc provider add openrouter --name "OpenRouter" \
    --protocol openai-chat-completions --url https://openrouter.ai/api/v1 \
    --secret-ref environment:OPENROUTER_API_KEY
umr --registry ./registry.jsonc provider test openrouter
umr --registry ./registry.jsonc model list
umr --registry ./registry.jsonc profile use coding

# Coding agents (read-only detection / import preview / gated apply)
umr --registry ./registry.jsonc agent detect
umr --registry ./registry.jsonc import plan opencode ~/.config/opencode/opencode.jsonc
umr --registry ./registry.jsonc import apply opencode ~/.config/opencode/opencode.jsonc --yes

# Native sync (plan → apply → status → rollback) for OpenCode and Pi
umr --registry ./registry.jsonc sync plan opencode ./registry.jsonc ~/.config/opencode/opencode.jsonc umr
umr --registry ./registry.jsonc sync apply opencode ./registry.jsonc ~/.config/opencode/opencode.jsonc umr --yes
umr --registry ./registry.jsonc sync status opencode ~/.config/opencode/opencode.jsonc
umr --registry ./registry.jsonc sync rollback opencode ~/.config/opencode/opencode.jsonc <backup-id> --yes

# Local inference servers (oMLX, llama.cpp, mlx_lm)
umr --registry ./registry.jsonc local list --url http://127.0.0.1:8000
umr --registry ./registry.jsonc local check --url http://127.0.0.1:8000
umr --registry ./registry.jsonc local apply --url http://127.0.0.1:8000

# Machine-readable output for automation (valid JSON on stdout)
umr --registry ./registry.jsonc --json status
```

Commands that modify files or the registry require confirmation unless an
explicit approval flag (`--yes`) is supplied, and take a backup before writing.
Secrets are never printed. See `umr <command> --help` for every option.

### Background drift checks

`umr local check` is designed to be run on a schedule by the OS; `umr local
watch` is an opt-in in-process loop (gated on `settings.background_discovery`).
Ready-made units live in `installer/systemd/` and `installer/launchd/`.

## Inference gateway (`umr serve`)

```bash
umr --registry ./registry.jsonc serve --port 8765
# loopback only by default; a non-loopback host requires --allow-remote
```

Exposes an OpenAI-compatible front-end and routes to the registry's enabled
deployments (health-aware ranking, fallback, in-memory circuit breaker,
protocol codecs with unsupported-feature reporting):

- `POST /v1/chat/completions` — non-streaming and (for OpenAI-compatible
  upstream protocols) streaming SSE responses.
- `GET /v1/models` — the deployments known to the registry.
- `GET /v1/usage` — in-memory request/token/cost totals.

The gateway is optional and read-only: it never writes the registry.

## Local API + browser UI (`umr-api`)

```bash
umr-api --registry ./registry.jsonc --port 8787
# open http://127.0.0.1:8787/ for the embedded browser UI
```

Serves a versioned `/api/v1/...` JSON API (summary, providers, models,
deployments, profiles, agents, import, sync, settings/validate) plus a
self-contained vanilla HTML/CSS/JS UI — no Node build step. Loopback only,
mutating routes require `{"confirm": true}` and take a backup; credentials are
returned as references/status kinds, never raw values.

## Release & signing

See `installer/release.md` for packaging and signing guidance (macOS
codesign/notarytool/stapler, Linux tarball + GPG, Windows Authenticode), the
build/verify scripts under `installer/scripts/`, and
`.github/workflows/release.yml` for the cross-platform release CI.

## Security model (summary)

- Registry stores secret **references** (`store:key`), never plaintext values;
  SQLite holds derived operational data only.
- CLI/API/gateway never print or return secret values; diagnostics redact
  credentials and scrub URL userinfo.
- On Unix, registry files, backups and SQLite DBs are created owner-only
  (`0o600`, backup dirs `0o700`); writes are atomic (temp + rename) and refuse
  symlink targets.
- Loopback default binding for the gateway and local API; remote exposure is
  explicit opt-in.
- Audit reports: `Markdowns/audit/M10-audit-report.md` and
  `M10-audit-addendum.md`.

## Documentation

- Project docs index: `Markdowns/00-README.md`
- Roadmap / remaining work: `Markdowns/09-what-remains.md`
- Design docs: `Markdowns/design/` (sync, import, secret migration, background
  sync, agents, inference gateway + enrichment, CLI surface, desktop/API)
- Checkpoints (dated progress log): `Markdowns/checkpoints/`
- Specification baseline: `UMR-Technical-Specification.md` (reference copy)

## Licence

MIT — see the workspace `Cargo.toml` (`license = "MIT"`) and
`Markdowns/06-licensing-and-attribution.md`.
