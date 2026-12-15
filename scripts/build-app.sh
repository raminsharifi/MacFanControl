#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
APP_DIR="$ROOT/target/release/MacFan.app"
MACOS_DIR="$APP_DIR/Contents/MacOS"
RES_DIR="$APP_DIR/Contents/Resources"

cd "$ROOT"
cargo build --locked --release --offline

rm -rf "$APP_DIR"
mkdir -p "$MACOS_DIR" "$RES_DIR"

cp "$ROOT/target/release/macfan-menubar" "$MACOS_DIR/macfan-menubar"
cp "$ROOT/target/release/macfan" "$MACOS_DIR/macfan"
chmod +x "$MACOS_DIR/macfan-menubar" "$MACOS_DIR/macfan"

cat > "$APP_DIR/Contents/Info.plist" << 'EOF'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>MacFan</string>
    <key>CFBundleDisplayName</key>
    <string>MacFan</string>
    <key>CFBundleIdentifier</key>
    <string>local.macfan.menubar</string>
    <key>CFBundleVersion</key>
    <string>0.4.1</string>
    <key>CFBundleShortVersionString</key>
    <string>0.4.1</string>
    <key>CFBundleExecutable</key>
    <string>macfan-menubar</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>LSMinimumSystemVersion</key>
    <string>12.0</string>
    <key>LSUIElement</key>
    <true/>
</dict>
</plist>
EOF

echo "Built: $APP_DIR"
echo "Install to /Applications with:"
echo "  cp -R \"$APP_DIR\" /Applications/"
echo "  open /Applications/MacFan.app"
