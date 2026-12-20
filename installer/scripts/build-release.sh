#!/usr/bin/env bash
# build-release.sh — build and package a UMR release artifact.
#
# Produces, under dist/ (or --output-dir):
#   umr-<version>-<target-triple>/          staged payload directory
#     umr (or umr.exe)                      release binary
#     registry.schema.json                  JSON Schema for the registry
#     README.md                             installer/README.md
#     LICENSE / LICENSING.md                license + attribution
#   umr-<version>-<target-triple>.tar.gz    archive (.zip on Windows shells)
#   SHA256SUMS                              checksum of the archive
#
# No network access is required and no secrets are embedded. Safe to run from
# any directory; the repository root is resolved from this script's location.
#
# Windows note: run this script under Git Bash / WSL (bash + zip available), or
# use the PowerShell equivalent in .github/workflows/release.yml.

set -euo pipefail

usage() {
  cat <<'EOF'
Usage: installer/scripts/build-release.sh [OPTIONS]

Build the UMR CLI in release mode and stage a versioned, checksummed archive.

Options:
  -h, --help              Show this help and exit.
  -v, --version VER       Override the version (default: [workspace.package]
                          version from the root Cargo.toml).
  -t, --target TRIPLE     Override the Rust target triple (default: host triple
                          reported by `rustc -vV`). Passed to `cargo build`.
  -p, --package PKG       Build with `-p PKG` instead of `--workspace`.
  -b, --bin BIN           Binary name to stage (default: umr).
  -o, --output-dir DIR    Output directory (default: <repo>/dist).
      --no-build          Skip `cargo build`; reuse an existing binary.
      --no-archive        Stage files only; do not create the archive.

Environment overrides:
  UMR_VERSION, UMR_TARGET, UMR_OUT_DIR, CARGO (default: cargo), RUSTC (default: rustc)

Examples:
  installer/scripts/build-release.sh
  installer/scripts/build-release.sh --target aarch64-apple-darwin
  installer/scripts/build-release.sh -p umr-cli -b umr
EOF
}

die() { printf 'error: %s\n' "$*" >&2; exit 1; }
info() { printf '[build-release] %s\n' "$*" >&2; }

VERSION="${UMR_VERSION:-}"
TARGET="${UMR_TARGET:-}"
OUT_DIR="${UMR_OUT_DIR:-}"
PACKAGE=""
BIN_NAME="umr"
NO_BUILD=0
NO_ARCHIVE=0
TARGET_EXPLICIT=0
CARGO="${CARGO:-cargo}"
RUSTC="${RUSTC:-rustc}"

while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help) usage; exit 0 ;;
    -v|--version) [[ $# -ge 2 ]] || die "--version needs a value"; VERSION="$2"; shift 2 ;;
    -t|--target) [[ $# -ge 2 ]] || die "--target needs a value"; TARGET="$2"; TARGET_EXPLICIT=1; shift 2 ;;
    -p|--package) [[ $# -ge 2 ]] || die "--package needs a value"; PACKAGE="$2"; shift 2 ;;
    -b|--bin) [[ $# -ge 2 ]] || die "--bin needs a value"; BIN_NAME="$2"; shift 2 ;;
    -o|--output-dir) [[ $# -ge 2 ]] || die "--output-dir needs a value"; OUT_DIR="$2"; shift 2 ;;
    --no-build) NO_BUILD=1; shift ;;
    --no-archive) NO_ARCHIVE=1; shift ;;
    *) die "unknown option: $1 (try --help)" ;;
  esac
done

# Resolve repository root from this script's location:
#   <repo>/installer/scripts/build-release.sh -> <repo>
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
[[ -f "$REPO_ROOT/Cargo.toml" ]] || die "Cargo.toml not found at repo root: $REPO_ROOT"

# --- Version from root Cargo.toml ([workspace.package] version) -------------
if [[ -z "$VERSION" ]]; then
  VERSION="$(awk '
    /^\[workspace\.package\][[:space:]]*$/ { in_pkg = 1; next }
    /^\[/ { in_pkg = 0 }
    in_pkg && /^[[:space:]]*version[[:space:]]*=/ {
      line = $0
      sub(/^[^=]*=[[:space:]]*/, "", line)
      sub(/[[:space:]]*#.*$/, "", line)
      gsub(/["'\''[:space:]]/, "", line)
      print line
      exit
    }
  ' "$REPO_ROOT/Cargo.toml")"
fi
[[ -n "$VERSION" ]] || die "could not determine version; pass --version"

# --- Target triple from rustc -vV --------------------------------------------
if [[ -z "$TARGET" ]]; then
  TARGET="$("$RUSTC" -vV 2>/dev/null | awk '/^host:/ { print $2; exit }')"
fi
[[ -n "$TARGET" ]] || die "could not determine target triple; pass --target"

# Guard against path-hostile overrides.
case "$VERSION" in *[!A-Za-z0-9._+-]*) die "invalid version string: $VERSION" ;; esac
case "$TARGET"  in *[!A-Za-z0-9._-]*)  die "invalid target triple: $TARGET" ;; esac
case "$BIN_NAME" in *[!A-Za-z0-9._-]*) die "invalid binary name: $BIN_NAME" ;; esac

OUT_DIR="${OUT_DIR:-$REPO_ROOT/dist}"
mkdir -p "$OUT_DIR"
OUT_DIR="$(cd "$OUT_DIR" && pwd)"

PKG_NAME="umr-${VERSION}-${TARGET}"
STAGE_DIR="$OUT_DIR/$PKG_NAME"

# --- Build -------------------------------------------------------------------
if [[ "$NO_BUILD" -eq 0 ]]; then
  BUILD_ARGS=(build --release)
  if [[ -n "$PACKAGE" ]]; then
    BUILD_ARGS+=(-p "$PACKAGE")
  else
    BUILD_ARGS+=(--workspace)
  fi
  if [[ "$TARGET_EXPLICIT" -eq 1 ]]; then
    BUILD_ARGS+=(--target "$TARGET")
  fi
  info "building: $CARGO ${BUILD_ARGS[*]}"
  (cd "$REPO_ROOT" && "$CARGO" "${BUILD_ARGS[@]}")
fi

# Locate the built binary (handle Windows .exe and explicit --target layout).
BIN_REL=""
if [[ "$TARGET_EXPLICIT" -eq 1 ]]; then
  BIN_CANDIDATES=(
    "$REPO_ROOT/target/$TARGET/release/$BIN_NAME"
    "$REPO_ROOT/target/$TARGET/release/$BIN_NAME.exe"
  )
  # Cargo may also place host-target builds in target/release when the trip
  # equals the host; check that as a fallback.
  BIN_CANDIDATES+=(
    "$REPO_ROOT/target/release/$BIN_NAME"
    "$REPO_ROOT/target/release/$BIN_NAME.exe"
  )
else
  BIN_CANDIDATES=(
    "$REPO_ROOT/target/release/$BIN_NAME"
    "$REPO_ROOT/target/release/$BIN_NAME.exe"
    "$REPO_ROOT/target/$TARGET/release/$BIN_NAME"
    "$REPO_ROOT/target/$TARGET/release/$BIN_NAME.exe"
  )
fi
for cand in "${BIN_CANDIDATES[@]}"; do
  if [[ -f "$cand" ]]; then BIN_REL="$cand"; break; fi
done
[[ -n "$BIN_REL" ]] || die "built binary not found (looked for '$BIN_NAME' under target/release and target/$TARGET/release)"

# --- Stage -------------------------------------------------------------------
info "staging into $STAGE_DIR"
rm -rf "$STAGE_DIR"
mkdir -p "$STAGE_DIR"

BIN_BASENAME="$(basename "$BIN_REL")"
cp "$BIN_REL" "$STAGE_DIR/$BIN_BASENAME"
chmod +x "$STAGE_DIR/$BIN_BASENAME" 2>/dev/null || true

if [[ -f "$REPO_ROOT/schemas/registry.schema.json" ]]; then
  cp "$REPO_ROOT/schemas/registry.schema.json" "$STAGE_DIR/registry.schema.json"
else
  die "schemas/registry.schema.json not found"
fi

if [[ -f "$REPO_ROOT/installer/README.md" ]]; then
  cp "$REPO_ROOT/installer/README.md" "$STAGE_DIR/README.md"
fi

# License / attribution payload: prefer a root LICENSE if present, then ship the
# attribution document so third-party provenance travels with the binary.
STAGED_LICENSE=0
if [[ -f "$REPO_ROOT/LICENSE" ]]; then
  cp "$REPO_ROOT/LICENSE" "$STAGE_DIR/LICENSE"
  STAGED_LICENSE=1
fi
if [[ -f "$REPO_ROOT/Markdowns/06-licensing-and-attribution.md" ]]; then
  cp "$REPO_ROOT/Markdowns/06-licensing-and-attribution.md" "$STAGE_DIR/LICENSING.md"
  STAGED_LICENSE=1
fi
[[ "$STAGED_LICENSE" -eq 1 ]] || info "warning: no LICENSE or attribution file found to stage"

if [[ "$NO_ARCHIVE" -eq 1 ]]; then
  info "staged payload: $STAGE_DIR"
  exit 0
fi

# --- Archive -----------------------------------------------------------------
# Use tar.gz on macOS/Linux, zip on Windows shells when available.
OS_NAME="$(uname -s 2>/dev/null || echo unknown)"
case "$OS_NAME" in
  MINGW*|MSYS*|CYGWIN*)
    if command -v zip >/dev/null 2>&1; then
      ARCHIVE_NAME="$PKG_NAME.zip"
      ARCHIVE_PATH="$OUT_DIR/$ARCHIVE_NAME"
      rm -f "$ARCHIVE_PATH"
      (cd "$OUT_DIR" && zip -qr "$ARCHIVE_NAME" "$PKG_NAME")
    else
      ARCHIVE_NAME="$PKG_NAME.tar.gz"
      ARCHIVE_PATH="$OUT_DIR/$ARCHIVE_NAME"
      (cd "$OUT_DIR" && tar -czf "$ARCHIVE_NAME" "$PKG_NAME")
    fi
    ;;
  *)
    ARCHIVE_NAME="$PKG_NAME.tar.gz"
    ARCHIVE_PATH="$OUT_DIR/$ARCHIVE_NAME"
    (cd "$OUT_DIR" && tar -czf "$ARCHIVE_NAME" "$PKG_NAME")
    ;;
esac
info "archive: $ARCHIVE_PATH"

# --- Checksums ---------------------------------------------------------------
sha256_file() {
  local file="$1"
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$file" | awk '{ print $1 }'
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$file" | awk '{ print $1 }'
  elif command -v openssl >/dev/null 2>&1; then
    openssl dgst -sha256 "$file" | awk '{ print $NF }'
  else
    die "no sha256 tool found (need sha256sum, shasum, or openssl)"
  fi
}

HASH="$(sha256_file "$ARCHIVE_PATH")"
SUMS_FILE="$OUT_DIR/SHA256SUMS"
# Rebuild only the line for this archive so repeated builds stay idempotent.
if [[ -f "$SUMS_FILE" ]]; then
  TMP_SUMS="$(mktemp)"
  grep -v "  ${ARCHIVE_NAME}\$" "$SUMS_FILE" > "$TMP_SUMS" 2>/dev/null || true
  mv "$TMP_SUMS" "$SUMS_FILE"
fi
printf '%s  %s\n' "$HASH" "$ARCHIVE_NAME" >> "$SUMS_FILE"
info "checksum: $SUMS_FILE"

# --- Summary -----------------------------------------------------------------
printf '\nArtifacts:\n'
printf '  payload:    %s\n' "$STAGE_DIR"
printf '  archive:    %s\n' "$ARCHIVE_PATH"
printf '  checksums:  %s\n' "$SUMS_FILE"
printf '  version:    %s\n' "$VERSION"
printf '  target:     %s\n' "$TARGET"
printf '  sha256:     %s\n' "$HASH"
