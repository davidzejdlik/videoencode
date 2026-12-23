#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"

"$SCRIPT_DIR/build-app.sh"

APP_DIR="$SCRIPT_DIR/VideoEncode.app"
if [[ ! -d "$APP_DIR" ]]; then
  echo "Error: VideoEncode.app not found at $APP_DIR" >&2
  exit 1
fi

if find "$APP_DIR" -type f \( -name "ffmpeg*" -o -name "ffprobe*" -o -name "yt-dlp*" -o -name "*.pth" -o -name "*.jit" -o -name "*.onnx" -o -name "*.safetensors" \) -o -type d \( -name "venv" -o -name "torch" \) | grep -q .; then
  echo "Error: forbidden external binary, runtime, or neural weight found inside VideoEncode.app" >&2
  find "$APP_DIR" -type f \( -name "ffmpeg*" -o -name "ffprobe*" -o -name "yt-dlp*" -o -name "*.pth" -o -name "*.jit" -o -name "*.onnx" -o -name "*.safetensors" \) -o -type d \( -name "venv" -o -name "torch" \) >&2
  exit 1
fi

echo "Smoke-testing bundled native CLI..."
"$APP_DIR/Contents/MacOS/videoencode" --version
"$APP_DIR/Contents/MacOS/videoencode" capacity --preset stego-stealth --json >/dev/null

ARCH="$(uname -m)"
DIST_DIR="$REPO_ROOT/dist"
mkdir -p "$DIST_DIR"
DMG_PATH="$DIST_DIR/videoencode-macos-${ARCH}.dmg"

STAGE_DIR="$(mktemp -d)"
cleanup() {
  rm -rf "$STAGE_DIR"
}
trap cleanup EXIT

cp -R "$APP_DIR" "$STAGE_DIR/VideoEncode.app"
ln -s /Applications "$STAGE_DIR/Applications"
if [[ -f "$REPO_ROOT/README.md" ]]; then
  cp "$REPO_ROOT/README.md" "$STAGE_DIR/README.md"
fi

rm -f "$DMG_PATH"
echo "Creating compressed DMG at: $DMG_PATH"
hdiutil create \
  -volname "VideoEncode" \
  -srcfolder "$STAGE_DIR" \
  -ov \
  -format UDZO \
  "$DMG_PATH"

echo "Built DMG package: $DMG_PATH"
ls -lh "$DMG_PATH"
