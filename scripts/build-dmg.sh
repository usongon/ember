#!/bin/bash
# 构建 0.0.1-beta DMG：EmberBar.app 自带二进制+图形安装器，拖进应用程序打开点安装即可，无需终端。
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release --workspace
mkdir -p dist
APP=dist/EmberBar.app
rm -rf "$APP"; mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/bin"
swiftc -parse-as-library -O shell/EmberBarApp.swift -o "$APP/Contents/MacOS/EmberBar" \
  -target arm64-apple-macosx13.0 -framework SwiftUI -framework AppKit
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>EmberBar</string>
  <key>CFBundleDisplayName</key><string>EmberBar</string>
  <key>CFBundleIdentifier</key><string>com.usongon.emberbar</string>
  <key>CFBundleExecutable</key><string>EmberBar</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.0.1</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSUIElement</key><true/>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
</dict></plist>
PLIST
# 二进制 + 安装脚本打进 app 包内
cp target/release/ember target/release/emberd target/release/ember-helper "$APP/Contents/Resources/bin/"
cp shell/install-helper.sh shell/uninstall-helper.sh "$APP/Contents/Resources/"
chmod +x "$APP/Contents/Resources/install-helper.sh" "$APP/Contents/Resources/uninstall-helper.sh"
# DMG 只放 app + 文档（图形安装，无终端脚本）
DMG=dist/dmg
rm -rf "$DMG"; mkdir -p "$DMG"
cp -R "$APP" "$DMG/"
cp README.md README.en.md LICENSE "$DMG/"
hdiutil create -volname "ember 0.0.1-beta" -srcfolder "$DMG" -ov -format UDZO dist/ember-0.0.1-beta.dmg
echo "DMG 产物: dist/ember-0.0.1-beta.dmg"
ls -lh dist/ember-0.0.1-beta.dmg