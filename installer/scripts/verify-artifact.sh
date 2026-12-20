#!/usr/bin/env bash
# verify-artifact.sh — verify a UMR release artifact against SHA256SUMS and an
# optional detached signature.
#
# Usage:
#   installer/scripts/verify-artifact.sh <artifact> [options]
#
# Options:
#   -s, --sums FILE        SHA256SUMS file (default: SHA256SUMS next to artifact)
#   -g, --sig FILE         Detached signature to check with `gpg --verify`
#   -h, --help             Show help and exit.
#
# Exit status: 0 on PASS, non-zero on any FAIL (missing file, checksum
# mismatch, or signature failure).

set -euo pipefail

usage() {
  cat <<'EOF'
Usage: installer/scripts/verify-artifact.sh <artifact> [options]

Verify the SHA-256 checksum of a UMR release artifact and, if provided, a
detached GPG signature. Prints PASS/FAIL and exits non-zero on failure.

Options:
  -s, --sums FILE   Path to SHA256SUMS (default: SHA256SUMS beside the artifact)
  -g, --sig FILE    Detached signature (.asc/.sig) verified with gpg --verify
  -h, --help        Show this help and exit.

Examples:
  installer/scripts/verify-artifact.sh dist/umr-0.1.0-aarch64-apple-darwin.tar.gz
  installer/scripts/verify-artifact.sh dist/umr-0.1.0-x86_64-unknown-linux-gnu.tar.gz \
      --sig dist/umr-0.1.0-x86_64-unknown-linux-gnu.tar.gz.asc
EOF
}

die() { printf 'FAIL: %s\n' "$*" >&2; exit 1; }

ARTIFACT=""
SUMS=""
SIG=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    -h|--help) usage; exit 0 ;;
    -s|--sums) [[ $# -ge 2 ]] || die "--sums needs a value"; SUMS="$2"; shift 2 ;;
    -g|--sig) [[ $# -ge 2 ]] || die "--sig needs a value"; SIG="$2"; shift 2 ;;
    -*) die "unknown option: $1 (try --help)" ;;
    *)
      [[ -z "$ARTIFACT" ]] || die "unexpected extra argument: $1"
      ARTIFACT="$1"; shift ;;
  esac
done

[[ -n "$ARTIFACT" ]] || { usage >&2; exit 2; }
[[ -f "$ARTIFACT" ]] || die "artifact not found: $ARTIFACT"

ARTIFACT_DIR="$(cd "$(dirname "$ARTIFACT")" && pwd)"
ARTIFACT_BASE="$(basename "$ARTIFACT")"
ARTIFACT_PATH="$ARTIFACT_DIR/$ARTIFACT_BASE"

if [[ -z "$SUMS" ]]; then
  SUMS="$ARTIFACT_DIR/SHA256SUMS"
fi
[[ -f "$SUMS" ]] || die "checksum file not found: $SUMS"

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

# Extract the expected hash for our artifact from SHA256SUMS. Accept both
# "hash  name" and "hash *name" formats, and paths with or without ./ prefix.
EXPECTED="$(awk -v target="$ARTIFACT_BASE" '
  /^[[:space:]]*$/ { next }
  /^[[:space:]]*#/ { next }
  {
    hash = $1
    name = substr($0, index($0, $2))
    sub(/^[[:space:]]*\*?/, "", name)
    sub(/^\.\//, "", name)
    n = split(name, parts, "/")
    if (parts[n] == target && length(hash) == 64) {
      print tolower(hash)
      exit
    }
  }
' "$SUMS")"
[[ -n "$EXPECTED" ]] || die "no checksum entry for '$ARTIFACT_BASE' in $SUMS"

ACTUAL="$(sha256_file "$ARTIFACT_PATH" | tr 'A-F' 'a-f')"

if [[ "$EXPECTED" != "$ACTUAL" ]]; then
  printf 'FAIL: checksum mismatch for %s\n' "$ARTIFACT_BASE" >&2
  printf '  expected: %s\n' "$EXPECTED" >&2
  printf '  actual:   %s\n' "$ACTUAL" >&2
  exit 1
fi
printf 'PASS: checksum matches (%s)\n' "$ACTUAL"

# Optional detached signature.
if [[ -n "$SIG" ]]; then
  [[ -f "$SIG" ]] || die "signature file not found: $SIG"
  command -v gpg >/dev/null 2>&1 || die "gpg not found; cannot verify signature $SIG"
  if gpg --verify "$SIG" "$ARTIFACT_PATH"; then
    printf 'PASS: signature verified (%s)\n' "$SIG"
  else
    die "gpg signature verification failed for $SIG"
  fi
else
  printf 'NOTE: no detached signature supplied; signature not verified\n'
fi

printf 'PASS: %s\n' "$ARTIFACT_BASE"
