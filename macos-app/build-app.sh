#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
cd "$SCRIPT_DIR"

echo "Building native Rust CLI (release)..."
(cd "$REPO_ROOT/rust" && cargo build --release -p videoencode-cli)
RUST_CLI_BIN="$REPO_ROOT/rust/target/release/videoencode"

echo "Building VideoEncodeApp (release)..."
if [[ -z "${DEVELOPER_DIR:-}" && -d "/Applications/Xcode.app/Contents/Developer" ]]; then
  export DEVELOPER_DIR="/Applications/Xcode.app/Contents/Developer"
fi
swift build -c release

APP_DIR="$SCRIPT_DIR/VideoEncode.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"
BIN_PATH="$SCRIPT_DIR/.build/release/VideoEncodeApp"

rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"
cp "$BIN_PATH" "$MACOS_DIR/VideoEncodeApp"
chmod +x "$MACOS_DIR/VideoEncodeApp"
cp "$RUST_CLI_BIN" "$MACOS_DIR/videoencode"
chmod +x "$MACOS_DIR/videoencode"

ICON_SRC="$REPO_ROOT/assets/icons/videoencode.png"
ICON_PLIST_ENTRY=""
if [[ -f "$ICON_SRC" ]] && command -v sips >/dev/null 2>&1 && command -v iconutil >/dev/null 2>&1; then
  ICONSET_DIR="$(mktemp -d)/AppIcon.iconset"
  mkdir -p "$ICONSET_DIR"
  for sz in 16 32 128 256 512; do
    sips -z "$sz" "$sz" "$ICON_SRC" --out "$ICONSET_DIR/icon_${sz}x${sz}.png" >/dev/null
    sz2=$((sz * 2))
    sips -z "$sz2" "$sz2" "$ICON_SRC" --out "$ICONSET_DIR/icon_${sz}x${sz}@2x.png" >/dev/null
  done
  iconutil -c icns "$ICONSET_DIR" -o "$RESOURCES_DIR/AppIcon.icns"
  rm -rf "$(dirname "$ICONSET_DIR")"
  ICON_PLIST_ENTRY="    <key>CFBundleIconFile</key>
    <string>AppIcon</string>"
fi

APP_VERSION="${APP_VERSION:-}"
if [[ -z "$APP_VERSION" && -f "$REPO_ROOT/rust/Cargo.toml" ]]; then
  APP_VERSION="$(grep -m1 '^version[[:space:]]*=' "$REPO_ROOT/rust/Cargo.toml" | sed -E 's/.*"([^"]+)".*/\1/' || true)"
fi
if [[ -z "$APP_VERSION" ]]; then
  APP_VERSION="0.1.0"
fi

cat > "$CONTENTS_DIR/Info.plist" <<EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleDevelopmentRegion</key>
    <string>en</string>
    <key>CFBundleExecutable</key>
    <string>VideoEncodeApp</string>
    <key>CFBundleIdentifier</key>
    <string>com.david.videoencode</string>
    <key>CFBundleInfoDictionaryVersion</key>
    <string>6.0</string>
    <key>CFBundleName</key>
    <string>VideoEncode</string>
    <key>CFBundleDisplayName</key>
    <string>VideoEncode</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
    <key>CFBundleVersion</key>
    <string>1</string>
    <key>LSMinimumSystemVersion</key>
    <string>14.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
${ICON_PLIST_ENTRY}
</dict>
</plist>
EOF

echo "Ad-hoc signing VideoEncode.app..."
codesign --force --deep --sign - "$APP_DIR"

echo "Built app bundle at: $APP_DIR"
echo "Launch with: open \"$APP_DIR\""
