# UMR background-sync installer artifacts

These units make the **external scheduler** own "when to run" — the design's
strongly preferred mechanism for the background-sync loop (see
`Markdowns/design/08-background-sync.md` §2.1). They invoke the *existing*,
bounded CLI command `umr local check`, so a slow or unreachable server can never
hang the scheduler past its timeout: the work is a bounded CLI invocation.

UMR provides **one idempotent command**; the scheduler provides scheduling,
retries, log capture, resource limits, dead-server backoff and machine wake-up.

## Why not an in-process background thread?

UMR is a CLI whose registry file is the shared state. A long-lived in-process
thread would hold a runtime with no terminal to attach to — fragile and
unmonitored. The scheduler runs the CLI on a timer instead. For interactive /
desktop use where no scheduler is available, the opt-in in-process loop
(`umr local watch --interval-sec N`, gated on
`RegistrySettings.background_discovery`) is the secondary mechanism.

## Linux — systemd (user scope)

Install into `~/.config/systemd/user/`:

```sh
cp installer/systemd/umr-sync-check.service \
   installer/systemd/umr-sync-check.timer \
   ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now umr-sync-check.timer
```

The timer runs every 60 seconds (`OnUnitActiveSec=60s`) and also on boot
(`OnBootSec=30s`). `umr local check` exits non-zero when drift is found, so a
scheduler / CI can alert. To apply automatically, swap the `ExecStart` for
`umr local apply` (interactive confirmation is skipped when run unattended —
review that trade-off before enabling `auto_sync`).

## macOS — launchd

Install into `~/Library/LaunchAgents/`:

```sh
cp installer/launchd/local.umr.sync.plist \
   ~/Library/LaunchAgents/
launchctl load ~/Library/LaunchAgents/local.umr.sync.plist
```

`<StartInterval>` is 60 seconds. On first launch the daemon also fires
(`<RunAtLoad>true</RunAtLoad>`).

## Gateway background service (keep coding agents connected)

Running the inference gateway as its own OS service keeps
`http://127.0.0.1:8765/v1` available across desktop app restarts and rebuilds.
The standalone `umr serve` service also records completed-request usage events
into the same operational SQLite ledger the desktop app uses, and the desktop
app detects the external gateway and reports it as **running (background
service)** instead of trying to own the port.

Build/install the CLI binary first (the `keychain` feature is enabled by
default for `umr-cli`, so `keychain:` secret references resolve):

```sh
cargo build --release -p umr-cli
install -m 0755 target/release/umr ~/.local/bin/umr
```

### macOS — launchd

Edit the binary path in `installer/launchd/local.umr.gateway.plist` if `umr`
is not at `/usr/local/bin/umr` (for example `~/.local/bin/umr`), then:

```sh
cp installer/launchd/local.umr.gateway.plist ~/Library/LaunchAgents/
launchctl load -w ~/Library/LaunchAgents/local.umr.gateway.plist
curl -s http://127.0.0.1:8765/v1/usage
```

It starts at login (`RunAtLoad`) and restarts on exit (`KeepAlive`). After
rebuilding the `umr` binary, restart only the gateway:

```sh
launchctl kickstart -k gui/$(id -u)/local.umr.gateway
```

Disable it with `launchctl unload -w ~/Library/LaunchAgents/local.umr.gateway.plist`.
Set `auto_start_gateway` to `false` in `~/.config/umr/desktop.json` so the
desktop app does not try to start a second gateway on the same port.

### Linux — systemd (user)

```sh
cp installer/systemd/umr-gateway.service ~/.config/systemd/user/
systemctl --user daemon-reload
systemctl --user enable --now umr-gateway.service
curl -s http://127.0.0.1:8765/v1/usage
```

Restart after rebuilding with
`systemctl --user restart umr-gateway.service`; disable with
`systemctl --user disable --now umr-gateway.service`.

The gateway loads the registry at startup; restart the service after registry
changes (models/deployments/providers) to pick them up.

## Notes

- Both units are **read-only** against the registry (they run `local check`).
- The loop is idempotent: re-discovering an already-registered server produces
  no diff and therefore no write.
- For `--apply` automation, set `RegistrySettings.auto_sync = true` and review
  the removal-confirmation trade-off.

## Release, packaging & signing

Release builds, packaging and platform signing are documented in
[`release.md`](release.md).

- **Build & package:** `installer/scripts/build-release.sh` builds the release
  binary, stages the binary + schema + license/attribution into
  `dist/umr-<version>-<target-triple>/`, creates a `.tar.gz` (`.zip` on Windows
  shells) and writes `SHA256SUMS`. Version comes from the root `Cargo.toml`
  (`[workspace.package] version`) and the target triple from `rustc -vV`; both
  can be overridden with `--version` / `--target`. Run with `--help` for all
  options.
- **Verify:** `installer/scripts/verify-artifact.sh <archive>` checks the
  artifact against `SHA256SUMS` and (with `--sig`) a detached GPG signature,
  printing `PASS`/`FAIL` and exiting non-zero on mismatch.
- **Signing guide:** `release.md` covers macOS codesign/notarytool/stapler,
  Linux tarball + optional GPG, Windows zip + Authenticode, and required CI
  secrets (keys are never committed).
- **CI:** `.github/workflows/release.yml` builds/tests on macOS, Linux and
  Windows for `v*` tags and `workflow_dispatch`, signs when secrets are
  present (gracefully skipped otherwise), uploads artifacts and publishes the
  GitHub Release.

## Backups & retention (`.umr-backups`)

Every write that touches an agent config or the registry snapshots the previous
file first:

- **Agent configs** — backups live beside the config at
  `<config_dir>/.umr-backups/<stem>-<n>/<config-file>`, with deterministic
  monotonic ids (`<stem>-1`, `<stem>-2`, …). List them with
  `umr sync status <agent> <agent_config>`; restore one with
  `umr sync rollback <agent> <agent_config> <backup-id> --yes`.
- **Registry snapshots** — `umr local apply` (when removals are confirmed) and
  `umr profile use` / `umr import apply` snapshot the registry under
  `<registry_dir>/.umr-backups/registry-<nanos>/registry.json`.

On Unix, backup directories are created `0o700` and files `0o600`; the copies
are byte-faithful so rollback restores the exact previous file.

**Retention:** backups are **not** pruned automatically (they are the rollback
safety net). Prune old agent-config backups explicitly, keeping the newest `N`
and requiring confirmation (or `--yes`):

```bash
umr sync prune opencode ~/.config/opencode/opencode.jsonc --keep 5
umr sync prune opencode ~/.config/opencode/opencode.jsonc --keep 5 --yes
```

`sync prune` only removes backup directories belonging to that config; the
config file and the newest `--keep` backups are never touched. Registry
snapshots under `.umr-backups/registry-*` are plain local files and can be
removed manually once no longer needed.
