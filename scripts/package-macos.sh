#!/usr/bin/env bash
set -euo pipefail

SKIP_BUILD=0
VERSION=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --skip-build)
      SKIP_BUILD=1
      shift
      ;;
    --version)
      VERSION="${2:?missing version value}"
      shift 2
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

if [[ -z "$VERSION" ]]; then
  VERSION="$(awk -F'"' '/^version[[:space:]]*=[[:space:]]*"/ { print $2; exit }' "$REPO_ROOT/Cargo.toml")"
  if [[ -z "$VERSION" ]]; then
    echo "Failed to detect workspace version from $REPO_ROOT/Cargo.toml" >&2
    exit 1
  fi
fi

if [[ "$SKIP_BUILD" -eq 0 ]]; then
  echo "Building OxidePlay release binary for macOS..."
  cargo build --release
fi

BIN_PATH="$REPO_ROOT/target/release/oxideplay"
if [[ ! -f "$BIN_PATH" ]]; then
  echo "Release binary not found at $BIN_PATH" >&2
  exit 1
fi

ARCH="$(uname -m)"
case "$ARCH" in
  arm64|aarch64) ARCH_LABEL="arm64" ;;
  x86_64) ARCH_LABEL="x86_64" ;;
  *) ARCH_LABEL="$ARCH" ;;
esac

PKG_NAME="oxideplay-v${VERSION}-macos-${ARCH_LABEL}"
DIST_ROOT="$REPO_ROOT/dist"
STAGE_DIR="$DIST_ROOT/$PKG_NAME"
APP_DIR="$STAGE_DIR/OxidePlay.app"
ZIP_PATH="$DIST_ROOT/${PKG_NAME}.zip"
SHA_PATH="$DIST_ROOT/${PKG_NAME}.sha256"

rm -rf "$STAGE_DIR" "$ZIP_PATH" "$SHA_PATH"
mkdir -p "$APP_DIR/Contents/MacOS"

cp "$BIN_PATH" "$APP_DIR/Contents/MacOS/oxideplay"
chmod +x "$APP_DIR/Contents/MacOS/oxideplay"

cat > "$APP_DIR/Contents/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key>
  <string>ru</string>
  <key>CFBundleExecutable</key>
  <string>oxideplay</string>
  <key>CFBundleIdentifier</key>
  <string>io.github.avgustushka.oxideplay</string>
  <key>CFBundleInfoDictionaryVersion</key>
  <string>6.0</string>
  <key>CFBundleName</key>
  <string>OxidePlay</string>
  <key>CFBundleDisplayName</key>
  <string>OxidePlay</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>LSMinimumSystemVersion</key>
  <string>12.3</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSScreenCaptureUsageDescription</key>
  <string>OxidePlay требуется доступ к записи экрана для трансляции в режиме Хост.</string>
  <key>NSMicrophoneUsageDescription</key>
  <string>OxidePlay требуется доступ к аудиовходу (например, BlackHole) для передачи звука с Mac-хоста.</string>
</dict>
</plist>
EOF

cat > "$STAGE_DIR/Start-OxidePlay-LowPower.command" <<'EOF'
#!/usr/bin/env bash
cd "$(dirname "$0")"
exec ./OxidePlay.app/Contents/MacOS/oxideplay gui --low-power
EOF
chmod +x "$STAGE_DIR/Start-OxidePlay-LowPower.command"

if command -v codesign >/dev/null 2>&1; then
  codesign --force --deep --sign - "$APP_DIR"
fi

(
  cd "$STAGE_DIR"
  ditto -c -k --sequesterRsrc --keepParent OxidePlay.app "$ZIP_PATH"
  zip -g "$ZIP_PATH" Start-OxidePlay-LowPower.command >/dev/null
)

HASH="$(shasum -a 256 "$ZIP_PATH" | awk '{print $1}')"
printf "%s  %s.zip\n" "$HASH" "$PKG_NAME" > "$SHA_PATH"

echo "Packaged: $ZIP_PATH ($(wc -c < "$ZIP_PATH") bytes)"
echo "SHA-256 : $HASH"
