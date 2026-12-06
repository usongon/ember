#!/bin/bash
# 构建 0.0.1-beta 设计版 DMG：Ember.app + Applications 别名 + 引导背景，拖拽安装，无文档 clutter、无终端。
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release --workspace
mkdir -p dist
APP=dist/Ember.app
rm -rf "$APP"; mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/bin"
swiftc -parse-as-library -O shell/EmberApp.swift -o "$APP/Contents/MacOS/Ember" \
  -target arm64-apple-macosx13.0 -framework SwiftUI -framework AppKit
cat > "$APP/Contents/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>Ember</string>
  <key>CFBundleDisplayName</key><string>Ember</string>
  <key>CFBundleIdentifier</key><string>com.usongon.ember</string>
  <key>CFBundleExecutable</key><string>Ember</string>
  <key>CFBundleIconFile</key><string>Ember</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.0.1</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>LSUIElement</key><true/>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
</dict></plist>
PLIST
cp target/release/ember target/release/emberd target/release/ember-helper "$APP/Contents/Resources/bin/"
cp shell/install-helper.sh shell/uninstall-helper.sh "$APP/Contents/Resources/"
chmod +x "$APP/Contents/Resources/install-helper.sh" "$APP/Contents/Resources/uninstall-helper.sh"
cp LICENSE "$APP/Contents/Resources/LICENSE"   # 许可随 app 分发，不露在 DMG 窗口

# 应用图标：用户提供的 assets/ember-icon.png → iconset → icns
ICONSET=dist/Ember.iconset
rm -rf "$ICONSET"; mkdir -p "$ICONSET"
for size in 16 32 128 256 512; do
  sips -z "$size" "$size" assets/ember-icon.png --out "$ICONSET/icon_${size}x${size}.png" >/dev/null
  d=$((size * 2))
  sips -z "$d" "$d" assets/ember-icon.png --out "$ICONSET/icon_${size}x${size}@2x.png" >/dev/null
done
iconutil -c icns "$ICONSET" -o "$APP/Contents/Resources/Ember.icns"

# 引导背景
swiftc -O scripts/make-dmg-background.swift -o dist/mkbg -framework AppKit
./dist/mkbg dist/background.png

# 读写 DMG → 布局 → 压缩只读
RW=dist/ember-rw.dmg
rm -f "$RW" dist/ember-0.0.1-beta.dmg
hdiutil create -size 20m -fs HFS+ -volname "Ember 0.0.1-beta" -ov "$RW" >/dev/null
hdiutil attach "$RW" -nobrowse >/dev/null
MP="/Volumes/Ember 0.0.1-beta"
hdiutil detach "$MP" 2>/dev/null || true
cp -R "$APP" "$MP/"
ln -s /Applications "$MP/Applications"
mkdir -p "$MP/.background"
cp dist/background.png "$MP/.background/background.png"

osascript <<'EOF'
tell application "Finder"
  tell disk "Ember 0.0.1-beta"
    open
    set current view of container window to icon view
    set toolbar visible of container window to false
    set statusbar visible of container window to false
    set bounds of container window to {100, 100, 760, 522}
    set vo to icon view options of container window
    set arrangement of vo to not arranged
    set icon size of vo to 96
    set background picture of vo to file ".background:background.png"
    set position of item "Ember.app" of container window to {160, 210}
    set position of item "Applications" of container window to {500, 210}
    close
  end tell
end tell
EOF
sync
hdiutil detach "$MP" >/dev/null
hdiutil convert "$RW" -format UDZO -o dist/ember-0.0.1-beta.dmg >/dev/null
rm -f "$RW"
echo "DMG 产物: dist/ember-0.0.1-beta.dmg"
ls -lh dist/ember-0.0.1-beta.dmg