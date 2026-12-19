#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT_DIR"

SKIP_BUILD=0
SKIP_MANIFEST=0
ALLOW_PRERELEASE=0
EXPECTED_VERSION=""
SEQUENCE=""
KEY_ENV=""
KEY_FILE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    --skip-manifest)
      SKIP_MANIFEST=1
      shift
      ;;
    --allow-prerelease)
      ALLOW_PRERELEASE=1
      shift
      ;;
    --version)
      EXPECTED_VERSION="${2:?missing value for --version}"
      shift 2
      ;;
    --sequence)
      SEQUENCE="${2:?missing value for --sequence}"
      shift 2
      ;;
    --key-env)
      KEY_ENV="${2:?missing value for --key-env}"
      shift 2
      ;;
    --key-file)
      KEY_FILE="${2:?missing value for --key-file}"
      shift 2
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

VERSION="$(cargo metadata --no-deps --format-version 1 | python3 -c '
import json, sys
meta = json.load(sys.stdin)
for pkg in meta["packages"]:
    if pkg["name"] == "slex-ui":
        print(pkg["version"])
        sys.exit(0)
raise SystemExit("slex-ui package not found in cargo metadata")
')"

if [[ -n "$EXPECTED_VERSION" && "$EXPECTED_VERSION" != "$VERSION" ]]; then
  echo "error: expected version '$EXPECTED_VERSION' does not match slex-ui Cargo version '$VERSION'" >&2
  exit 1
fi

if [[ "$ALLOW_PRERELEASE" -eq 0 && "$VERSION" == *-* ]]; then
  echo "error: prerelease version '$VERSION' is not allowed on stable channel (pass --allow-prerelease to override)" >&2
  exit 1
fi

TARGET="x86_64-pc-windows-gnu"
EXE_PATH="$ROOT_DIR/target/$TARGET/release/slex-ui.exe"
DIST_DIR="$ROOT_DIR/dist"
ARCHIVE_NAME="Slex-${VERSION}-windows-x64.tar.zst"
SETUP_NAME="Slex-${VERSION}-windows-x64-setup.exe"
ARCHIVE_PATH="$DIST_DIR/$ARCHIVE_NAME"
SETUP_PATH="$DIST_DIR/$SETUP_NAME"
MANIFEST_PATH="$DIST_DIR/latest.json"
DOWNLOAD_BASE="https://github.com/TnZzZHlp/Slex/releases/download/v${VERSION}"

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  echo "[1/4] Building slex-ui for $TARGET (release, --locked)..."
  cargo build --locked --release --target "$TARGET" -p slex-ui
fi

if [[ ! -f "$EXE_PATH" ]]; then
  echo "error: expected binary not found at $EXE_PATH" >&2
  exit 1
fi

mkdir -p "$DIST_DIR"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT
cp "$EXE_PATH" "$STAGE_DIR/slex-ui.exe"

echo "[2/4] Packing rune-update payload ($ARCHIVE_NAME) and NSIS payload zip..."
tar --zstd -C "$STAGE_DIR" -cf "$ARCHIVE_PATH" slex-ui.exe

PAYLOAD_ZIP="$STAGE_DIR/slex-payload.zip"
python3 - "$STAGE_DIR/slex-ui.exe" "$PAYLOAD_ZIP" <<'PY'
import sys, zipfile
exe_path, zip_path = sys.argv[1], sys.argv[2]
with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_STORED) as zf:
    zf.write(exe_path, arcname="slex-ui.exe")
PY

echo "[3/4] Building NSIS installer: $SETUP_NAME"
makensis \
  -DVERSION="$VERSION" \
  -DEXE_PATH="$EXE_PATH" \
  -DPAYLOAD_ZIP_PATH="$PAYLOAD_ZIP" \
  -DICON_PATH="$ROOT_DIR/assets/icons/slex.ico" \
  -DOUT_FILE="$SETUP_PATH" \
  "$ROOT_DIR/installer/windows/slex.nsi"

if [[ "$SKIP_MANIFEST" -eq 0 ]]; then
  echo "[4/4] Signing rune-update manifest: latest.json"
  if [[ -z "$SEQUENCE" ]]; then
    if [[ -n "${GITHUB_RUN_NUMBER:-}" ]]; then
      SEQUENCE="$GITHUB_RUN_NUMBER"
    else
      SEQUENCE="$(date +%s)"
    fi
  fi

  KEY_ARGS=()
  if [[ -n "$KEY_ENV" ]]; then
    KEY_ARGS=(--key-env "$KEY_ENV")
  elif [[ -n "$KEY_FILE" ]]; then
    KEY_ARGS=(--key-file "$KEY_FILE")
  elif [[ -n "${SLEX_UPDATE_SIGNING_KEY:-}" ]]; then
    KEY_ARGS=(--key-env SLEX_UPDATE_SIGNING_KEY)
  elif [[ -f "$ROOT_DIR/secrets/slex-update.key" ]]; then
    KEY_ARGS=(--key-file "$ROOT_DIR/secrets/slex-update.key")
  else
    echo "error: no Ed25519 signing key provided (set SLEX_UPDATE_SIGNING_KEY, --key-file, or place secrets/slex-update.key)" >&2
    exit 1
  fi

  RUNE_UPDATE_MANIFEST="$(cargo metadata --format-version 1 | python3 -c '
import json, sys
meta = json.load(sys.stdin)
for pkg in meta["packages"]:
    if pkg["name"] == "rune-update":
        print(pkg["manifest_path"])
        sys.exit(0)
raise SystemExit("rune-update package not found in cargo metadata")
')"

  cargo run --manifest-path "$RUNE_UPDATE_MANIFEST" \
    --bin rune-update-sign \
    --features manifest-sign -- \
    manifest \
    --app slex \
    --artifact slex \
    --channel stable \
    --version "$VERSION" \
    --sequence "$SEQUENCE" \
    --target "windows-x64-zst=${ARCHIVE_PATH}@${DOWNLOAD_BASE}/${ARCHIVE_NAME}" \
    --target "windows-x64-setup=${SETUP_PATH}@${DOWNLOAD_BASE}/${SETUP_NAME}" \
    "${KEY_ARGS[@]}" \
    -o "$MANIFEST_PATH"
fi

echo "Done! Artifacts in $DIST_DIR:"
ls -lh "$DIST_DIR"
