# UMR release, packaging & signing guide

This guide covers building, packaging, signing and verifying UMR release
artifacts for macOS, Linux and Windows. It complements the background-sync
units documented in `installer/README.md` and the CI workflow at
`.github/workflows/release.yml`.

**Never commit signing material.** Certificates, private keys, notarization
credentials and API keys live only in CI secrets (GitHub Actions encrypted
secrets) or a developer's local keychain, never in the repository or build
artifacts.

---

## 1. Versioning

- The workspace version lives in the root `Cargo.toml` under
  `[workspace.package] version` (currently `0.1.0`). Bump it there — it is the
  single source of truth; `crates/*/Cargo.toml` inherit via
  `version.workspace = true`.
- Tag the release commit with an annotated tag `vX.Y.Z`:

  ```sh
  git tag -a v0.1.0 -m "UMR 0.1.0"
  git push origin v0.1.0
  ```

- Artifacts are named `umr-<version>-<target-triple>` (e.g.
  `umr-0.1.0-aarch64-apple-darwin.tar.gz`). Both are derived automatically by
  `installer/scripts/build-release.sh` (version from `Cargo.toml`, triple from
  `rustc -vV`); nothing is hardcoded.
- Pushing a `v*` tag triggers `.github/workflows/release.yml`, which builds and
  (when secrets are present) signs the artifacts and attaches them to a GitHub
  Release. The workflow can also be run manually via `workflow_dispatch`.

---

## 2. Build and checksum (all platforms)

```sh
# From anywhere inside the repo; resolves repo root from the script path.
installer/scripts/build-release.sh

# Optional overrides
installer/scripts/build-release.sh --version 0.1.0 --target x86_64-unknown-linux-gnu
installer/scripts/build-release.sh --package umr-cli --bin umr
installer/scripts/build-release.sh --help
```

Outputs under `dist/`:

```
dist/umr-<version>-<target-triple>/        staged payload (binary, schema, README, license)
dist/umr-<version>-<target-triple>.tar.gz  archive (.zip on Windows shells)
dist/SHA256SUMS                            SHA-256 checksum of the archive
```

Verify any artifact against its checksum (and optional signature):

```sh
installer/scripts/verify-artifact.sh dist/umr-0.1.0-aarch64-apple-darwin.tar.gz
installer/scripts/verify-artifact.sh dist/umr-0.1.0-x86_64-unknown-linux-gnu.tar.gz \
    --sig dist/umr-0.1.0-x86_64-unknown-linux-gnu.tar.gz.asc
```

The verifier prints `PASS:`/`FAIL:` lines and exits non-zero on mismatch. It
auto-detects `sha256sum`, `shasum -a 256` or `openssl dgst -sha256`.

Windows: run `build-release.sh` under Git Bash/WSL (bash + zip), or use the
PowerShell packaging step embedded in `.github/workflows/release.yml`, which
produces the same `umr-<version>-<target-triple>.zip` + `SHA256SUMS` layout.

---

## 3. macOS — codesign, pkg, notarization

Run on a macOS host with Xcode Command Line Tools. Required secrets (CI only):
- `APPLE_CERT_P12` — base64 of the Developer ID Application `.p12`
- `APPLE_CERT_PASSWORD` — password for the `.p12`
- `APPLE_NOTARY_APPLE_ID`, `APPLE_NOTARY_TEAM_ID`, `APPLE_NOTARY_PASSWORD`
  (or an App Store Connect API key: `APPLE_NOTARY_API_KEY_ID`,
  `APPLE_NOTARY_API_ISSUER_ID`, `APPLE_NOTARY_API_KEY_P8`)

Steps:

1. Import the Developer ID Application certificate into a temporary keychain in
   CI, then sign the `umr` binary with hardened runtime and a secure timestamp:

   ```sh
   codesign --force --options runtime \
     --sign "Developer ID Application: <Your Name> (TEAMID)" \
     --timestamp \
     dist/umr-0.1.0-aarch64-apple-darwin/umr
   ```

2. Package the signed binary. Either archive the signed payload directly with
   `ditto` (preserves metadata/signatures and is preferred for a CLI tarball),
   or build a signed `.pkg` with `pkgbuild`/`productbuild`:

   ```sh
   # Archive (keeps checksum distribution model)
   ditto -c -k --keepParent \
     dist/umr-0.1.0-aarch64-apple-darwin \
     dist/umr-0.1.0-aarch64-apple-darwin.zip

   # Or installer package
   pkgbuild --root dist/umr-0.1.0-aarch64-apple-darwin \
            --identifier dev.umr.cli --version 0.1.0 \
            dist/umr-0.1.0-aarch64-apple-darwin.pkg
   productbuild --sign "Developer ID Installer: <Your Name> (TEAMID)" \
                --package dist/umr-0.1.0-aarch64-apple-darwin.pkg \
                dist/umr-0.1.0-aarch64-apple-darwin.pkg.signed
   ```

3. Notarize and staple:

   ```sh
   xcrun notarytool submit dist/umr-0.1.0-aarch64-apple-darwin.zip \
     --apple-id "$APPLE_NOTARY_APPLE_ID" \
     --team-id "$APPLE_NOTARY_TEAM_ID" \
     --password "$APPLE_NOTARY_PASSWORD" \
     --wait
   xcrun stapler staple dist/umr-0.1.0-aarch64-apple-darwin/umr   # if stapling a binary/pkg
   ```

4. Verify:

   ```sh
   codesign -dv --verbose=4 dist/umr-0.1.0-aarch64-apple-darwin/umr
   spctl -a -vv dist/umr-0.1.0-aarch64-apple-darwin/umr
   xcrun stapler validate dist/umr-0.1.0-aarch64-apple-darwin/umr
   ```

If the signing secrets are absent, the workflow skips these steps and still
uploads checksummed, unsigned artifacts (clearly labelled as unsigned).

---

## 4. Linux — tarball, checksums, optional GPG

- The default `build-release.sh` output (`.tar.gz` + `SHA256SUMS`) is the
  Linux deliverable.
- Optional detached GPG signature (key provided via CI secret
  `GPG_PRIVATE_KEY`, imported into an ephemeral `GNUPGHOME`):

  ```sh
  gpg --batch --yes --pinentry-mode loopback --passphrase "$GPG_PASSPHRASE" \
    --detach-sign --armor \
    --output dist/umr-0.1.0-x86_64-unknown-linux-gnu.tar.gz.asc \
    dist/umr-0.1.0-x86_64-unknown-linux-gnu.tar.gz

  gpg --verify dist/umr-0.1.0-x86_64-unknown-linux-gnu.tar.gz.asc \
               dist/umr-0.1.0-x86_64-unknown-linux-gnu.tar.gz
  ```

- Optional `.deb` packaging (future work): `cargo-deb` (`cargo install cargo-deb`
  + `[package.metadata.deb]` in `crates/umr-cli/Cargo.toml`) or a manual
  `dpkg-deb --build` tree. Not wired into the current workflow; keep the
  tarball + checksums as the primary path until a maintainer adds it.

---

## 5. Windows — zip, checksums, Authenticode

- On Windows the payload is archived as `umr-<version>-<target-triple>.zip`
  (the workflow's PowerShell step writes `SHA256SUMS` with
  `Get-FileHash -Algorithm SHA256`).
- Authenticode signing with a `.pfx` certificate (CI secrets
  `WINDOWS_CERT_PFX` base64-encoded, `WINDOWS_CERT_PASSWORD`):

  ```powershell
  # Decode secret to a temp file, then sign
  [IO.File]::WriteAllBytes("$env:RUNNER_TEMP\\umr-cert.pfx",
    [Convert]::FromBase64String($env:WINDOWS_CERT_PFX))

  signtool sign /fd sha256 /tr http://timestamp.digicert.com /td sha256 `
    /f "$env:RUNNER_TEMP\\umr-cert.pfx" /p $env:WINDOWS_CERT_PASSWORD `
    "dist\\umr-0.1.0-x86_64-pc-windows-msvc\\umr.exe"

  signtool verify /pa "dist\\umr-0.1.0-x86_64-pc-windows-msvc\\umr.exe"
  ```

- Future desktop builds will additionally require the WebView2 runtime
  (bundled or bootstrapped by the Tauri 2 installer) and a desktop installer
  (`tauri build` / MSI/NSIS). The CLI release artifacts above do not depend on
  the desktop shell.

---

## 5b. Desktop packaging per OS

The Tauri 2 desktop shell (`crates/umr-desktop`) is a standalone Cargo
workspace and is **not** part of the CLI release archives above. Its packaging
status per OS:

- **macOS** — done: `installer/scripts/bundle-macos-app.sh` builds the crate and
  assembles `dist/UMR.app` (ad-hoc signed for local use; Developer ID signing +
  notarization for distribution). See `crates/umr-desktop/README.md`.
- **Linux** — follow-up: Tauri bundler (`cargo tauri build` with
  `.deb`/AppImage targets) or a dedicated script. Build deps:
  `libwebkit2gtk-4.1-dev libgtk-3-dev libayatana-appindicator3-dev librsvg2-dev
  patchelf`; runtime needs WebKitGTK 4.1.
- **Windows** — follow-up: Tauri bundler (MSI/NSIS) or a dedicated script;
  requires the WebView2 runtime (preinstalled on Windows 10/11).

The CLI release matrix in section 6 already covers `tar.gz` (macOS/Linux) and
`zip` (Windows) for the `umr` CLI. The browser UI served by `umr-api` remains
the OS-agnostic fallback on all three platforms.

Cross-platform desktop compile coverage lives in
`.github/workflows/desktop.yml` (`desktop-check` job: `cargo check
--manifest-path crates/umr-desktop/Cargo.toml` on `macos-14`, `ubuntu-latest`
with the Tauri 2 apt deps, and `windows-latest`; triggered on
`push`/`pull_request` for `crates/umr-desktop/**`, `crates/umr-api/**` and
`workflow_dispatch`).

---

## 6. CI workflow (`.github/workflows/release.yml`)

Triggered by `v*` tag pushes and `workflow_dispatch`. Jobs:

| Job | Purpose |
|-----|---------|
| `build` (matrix: `macos-14`, `ubuntu-latest`, `windows-latest`) | Checkout, Rust stable toolchain, `cargo test --workspace`, build + stage + archive via `scripts/build-release.sh` (PowerShell equivalent on Windows), generate `SHA256SUMS`, optional signing (macOS codesign/notarize, Linux GPG, Windows signtool) gated on secret presence, upload artifacts. |
| `release` (tags only, `permissions: contents: write`) | Download all build artifacts, aggregate checksums, create the GitHub Release with `gh release create` and attach archives + `SHA256SUMS` (+ signatures if any). |

Required repository secrets (optional — each platform step is skipped
gracefully when its secrets are empty, producing unsigned but checksummed
artifacts):

- `APPLE_CERT_P12`, `APPLE_CERT_PASSWORD`
- `APPLE_NOTARY_APPLE_ID`, `APPLE_NOTARY_TEAM_ID`, `APPLE_NOTARY_PASSWORD`
- `GPG_PRIVATE_KEY`, `GPG_PASSPHRASE` (optional)
- `WINDOWS_CERT_PFX`, `WINDOWS_CERT_PASSWORD`

Secrets are only referenced via `secrets.*` and exposed through environment
variables gated with `if: env.X != ''`; they are never echoed or written into
artifacts.

---

## 7. Release verification checklist

- [ ] Root `Cargo.toml` version bumped; tag `vX.Y.Z` matches.
- [ ] `cargo build --release --workspace` / `cargo test --workspace` green on
      all three platforms.
- [ ] `installer/scripts/build-release.sh` produces `dist/umr-<ver>-<triple>.*`
      and `SHA256SUMS`.
- [ ] `installer/scripts/verify-artifact.sh <archive>` prints `PASS`.
- [ ] macOS: `codesign -dv --verbose=4`, `spctl -a -vv`,
      `xcrun stapler validate` succeed (when signed/notarized).
- [ ] Linux: `gpg --verify` succeeds for `.asc` (when signed).
- [ ] Windows: `signtool verify /pa` succeeds (when signed).
- [ ] Smoke test the extracted binary: `umr --version` and
      `umr validate` (or `umr config validate`) on an example registry.
- [ ] Desktop note: the Tauri desktop shell is a separate deliverable; CLI
      artifacts do not include it. The desktop crate is compile-checked on all
      three OSes by `.github/workflows/desktop.yml`; `.app` bundling covers
      macOS, while Linux/Windows desktop packaging is still a follow-up. (See
      `Markdowns/10-desktop-ui-kanban.md` and `crates/umr-desktop/README.md`.)
- [ ] Existing background-sync units install cleanly: systemd user timer
      (`installer/systemd/`) on Linux, launchd agent (`installer/launchd/`) on
      macOS — see `installer/README.md`.

---

## 8. Background-sync installer units

Release artifacts stay focused on the `umr` CLI; scheduling remains the
external scheduler's job. Installation pointers (full details in
`installer/README.md`):

- Linux: copy `installer/systemd/umr-sync-check.{service,timer}` to
  `~/.config/systemd/user/`, then `systemctl --user daemon-reload` and
  `systemctl --user enable --now umr-sync-check.timer`.
- macOS: copy `installer/launchd/local.umr.sync.plist` to
  `~/Library/LaunchAgents/` and `launchctl load` it.

## 9. Update mechanism & migration compatibility

**Update mechanism (manual / package-manager based; no self-updater binary yet):**
- *Source / cargo install:* build or `cargo install --path crates/umr-cli --bin umr` at the
  desired git tag; the binary is stateless apart from the registry file and SQLite
  operational DB (both under `~/.config/umr/`).
- *Packaged artifacts:* download the new `umr-<version>-<target>` archive, verify it
  with `installer/scripts/verify-artifact.sh` (+ `--sig` for GPG), replace the old
  binary, and run `umr --registry <path> validate`. The gateway (`umr serve`) and
  local API (`umr-api`) are separate binaries that can be updated independently;
  restart them to pick up the new build.
- *Desktop:* rebuild/relaunch `crates/umr-desktop` (or install the future signed
  package); it embeds the current `umr-api` assets and starts them in-process.
- **Not yet implemented:** an in-binary self-update check/downloader. Version
  reporting is available via `umr --version` / `umr-api --version` /
  `umr-desktop --version`; `umr-api` exposes `/api/v1/summary` for a UI to display
  the running version (planned alongside signed packages).

**Migration compatibility:**
- The registry file carries `"version": 1` and is validated against the versioned
  JSON Schema at `schemas/registry.schema.json`; unknown fields are preserved
  (JSONC comments are preserved on save since the comment-preserving writer).
- Schema changes must bump the schema version and ship a loader migration
  (`crates/umr-config`); older registries continue to load because new fields are
  `#[serde(default)]` / tri-state `unknown` until set.
- The SQLite operational store is derived data only (health, sync/import history);
  if its schema changes, deleting/recreating the DB loses only cache/history — the
  JSONC registry remains the source of truth. Back up the registry before
  upgrades (`<registry_dir>/.umr-backups/`), and keep backups of agent configs
  (`.umr-backups/`) for rollback via `umr sync rollback`.
