#!/usr/bin/env bash
# Assemble a local macOS `.app` bundle for the UMR desktop shell (Tauri 2).
#
# Usage:
#   installer/scripts/bundle-macos-app.sh [--release] [--no-build] [--help]
#
# Produces: dist/UMR.app
#   dist/UMR.app/Contents/MacOS/umr-desktop
#   dist/UMR.app/Contents/Info.plist
#   dist/UMR.app/Contents/PkgInfo
#   dist/UMR.app/Contents/Resources/AppIcon.icns  (or AppIcon.png fallback)
#
# The bundle is ad-hoc signed (`codesign --sign -`) so it can be launched
# locally. Real distribution requires a Developer ID certificate and
# notarization (see crates/umr-desktop/README.md).

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT="$(cd "$SCRIPT_DIR/../.." && pwd)"
CRATE_DIR="$ROOT/crates/umr-desktop"
MANIFEST="$CRATE_DIR/Cargo.toml"
SOURCE_ICON="$CRATE_DIR/icons/icon.png"
DIST_DIR="$ROOT/dist"
APP_DIR="$DIST_DIR/UMR.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"

RELEASE=0
NO_BUILD=0

usage() {
  cat <<'EOF'
Usage: installer/scripts/bundle-macos-app.sh [OPTIONS]

Build the UMR desktop binary (Tauri 2) and assemble a local macOS app bundle
at dist/UMR.app.

Options:
  --release     Build the optimized release binary (default: debug).
  --no-build    Reuse an existing binary instead of running cargo build.
  -h, --help    Show this help and exit.

Environment:
  CARGO         Cargo executable to use (default: cargo).

Notes:
  - macOS only (must run on Darwin).
  - The bundle is ad-hoc signed for local use only; distribution requires a
    Developer ID certificate and notarization.
EOF
}

die() {
  echo "error: $*" >&2
  exit 1
}

while [ "$#" -gt 0 ]; do
  case "$1" in
    --release)
      RELEASE=1
      shift
      ;;
    --no-build)
      NO_BUILD=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "error: unknown option: $1" >&2
      echo >&2
      usage >&2
      exit 2
      ;;
  esac
done

if [ "$(uname -s)" != "Darwin" ]; then
  die "this script only builds macOS .app bundles (detected: $(uname -s))."
fi

[ -f "$MANIFEST" ] || die "desktop crate manifest not found: $MANIFEST"
[ -f "$SOURCE_ICON" ] || die "source icon not found: $SOURCE_ICON"

CARGO_BIN="${CARGO:-cargo}"
PROFILE="debug"
if [ "$RELEASE" -eq 1 ]; then
  PROFILE="release"
fi

BIN="$CRATE_DIR/target/$PROFILE/umr-desktop"

if [ "$NO_BUILD" -eq 0 ]; then
  command -v "$CARGO_BIN" >/dev/null 2>&1 || die "cargo not found (set CARGO or install Rust)."
  echo "==> Building umr-desktop ($PROFILE profile)"
  if [ "$RELEASE" -eq 1 ]; then
    "$CARGO_BIN" build --release --manifest-path "$MANIFEST"
  else
    "$CARGO_BIN" build --manifest-path "$MANIFEST"
  fi
else
  echo "==> Skipping build (--no-build)"
fi

[ -x "$BIN" ] || die "built binary not found or not executable: $BIN"
echo "==> Using binary: $BIN"

# Read the crate version from Cargo.toml (first `version = "..."` line).
VERSION="$(awk -F'"' '/^version = "/ { print $2; exit }' "$MANIFEST")"
[ -n "$VERSION" ] || VERSION="0.1.0"

echo "==> Assembling $APP_DIR"
rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"

cp "$BIN" "$MACOS_DIR/umr-desktop"
chmod +x "$MACOS_DIR/umr-desktop"

# PkgInfo: application bundle, no creator code.
printf 'APPL????' > "$CONTENTS_DIR/PkgInfo"

# Info.plist
cat > "$CONTENTS_DIR/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>UMR</string>
    <key>CFBundleDisplayName</key>
    <string>Universal Model Registry</string>
    <key>CFBundleIdentifier</key>
    <string>dev.umr.desktop</string>
    <key>CFBundleExecutable</key>
    <string>umr-desktop</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>$VERSION</string>
    <key>CFBundleVersion</key>
    <string>$VERSION</string>
    <key>LSMinimumSystemVersion</key>
    <string>10.15</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>LSApplicationCategoryType</key>
    <string>public.app-category.developer-tools</string>
    <key>NSPrincipalClass</key>
    <string>NSApplication</string>
    <key>NSAppTransportSecurity</key>
    <dict>
        <key>NSAllowsLocalNetworking</key>
        <true/>
    </dict>
</dict>
</plist>
EOF

# Icon: convert the PNG into a multi-resolution .icns when sips + iconutil
# are available; otherwise fall back to copying the PNG.
ICON_OK=0
if command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  ICONSET_TMP="$(mktemp -d "${TMPDIR:-/tmp}/umr-appicon.XXXXXX")"
  ICONSET="$ICONSET_TMP/AppIcon.iconset"
  mkdir -p "$ICONSET"
  generate_icon() {
    local size="$1" name="$2"
    sips -s format png -z "$size" "$size" "$SOURCE_ICON" --out "$ICONSET/$name" >/dev/null 2>&1
  }
  if generate_icon 16  "icon_16x16.png" \
    && generate_icon 32  "icon_16x16@2x.png" \
    && generate_icon 32  "icon_32x32.png" \
    && generate_icon 64  "icon_32x32@2x.png" \
    && generate_icon 128 "icon_128x128.png" \
    && generate_icon 256 "icon_128x128@2x.png" \
    && generate_icon 256 "icon_256x256.png" \
    && generate_icon 512 "icon_256x256@2x.png" \
    && generate_icon 512 "icon_512x512.png" \
    && generate_icon 1024 "icon_512x512@2x.png" \
    && iconutil -c icns "$ICONSET" -o "$RESOURCES_DIR/AppIcon.icns" >/dev/null 2>&1; then
    ICON_OK=1
  fi
  rm -rf "$ICONSET_TMP"
fi

if [ "$ICON_OK" -eq 1 ]; then
  echo "==> Generated Resources/AppIcon.icns from $SOURCE_ICON"
else
  cp "$SOURCE_ICON" "$RESOURCES_DIR/AppIcon.png"
  echo "warning: sips/iconutil unavailable or failed; copied PNG to Resources/AppIcon.png instead of an .icns" >&2
fi

# Ad-hoc sign so Gatekeeper / local launch accepts the bundle.
if command -v codesign >/dev/null 2>&1; then
  if codesign --force --deep --sign - "$APP_DIR" >/dev/null 2>&1; then
    echo "==> Ad-hoc signed $APP_DIR (local use only)"
  else
    echo "warning: ad-hoc codesign failed; bundle may still run locally with right-click > Open" >&2
  fi
else
  echo "warning: codesign not found; skipping ad-hoc signing" >&2
fi

echo
echo "Bundle ready: $APP_DIR"
echo "Launch with:"
echo "  open dist/UMR.app"
echo "or directly:"
echo "  ./dist/UMR.app/Contents/MacOS/umr-desktop"
