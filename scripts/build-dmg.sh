#!/bin/bash
# 构建和校验用于拖拽安装的 macOS 镜像。
set -euo pipefail
cd "$(dirname "$0")/.."
# Match the Swift app architecture even when the checkout configures another
# default Cargo target. Package only the directory selected for this build.
target_dir="${CARGO_TARGET_DIR:-$PWD/target}"
target=aarch64-apple-darwin
cargo build --locked --release --workspace --target-dir "$target_dir" --target "$target"
VERSION=$(awk '/^\[workspace.package\]/{found=1; next} found && /^version = /{gsub(/"/,"",$3); print $3; exit}' Cargo.toml)
[[ "$VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]]
BACKEND_BUILD=$(cat crates/ember-proto/BACKEND_BUILD)
[[ "$BACKEND_BUILD" =~ ^[1-9][0-9]*$ ]]
RELEASE="$VERSION.beta"
mkdir -p dist
STAGE=$(mktemp -d "$PWD/dist/.ember-build.XXXXXX")
APP="$STAGE/Ember.app"
MP=""
RW="$STAGE/staging.dmg"
OUTPUT="${1:-$PWD/dist/Ember-$RELEASE.dmg}"
MOUNTED=false
cleanup() {
  if $MOUNTED; then
    hdiutil detach "$MP" >/dev/null || hdiutil detach -force "$MP" >/dev/null || {
      echo "无法卸载构建卷，已保留 $STAGE" >&2
      return 1
    }
  fi
  rm -rf "$STAGE"
}
trap cleanup EXIT
trap 'exit 1' INT TERM HUP
mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources/bin"
cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleName</key><string>Ember</string>
  <key>CFBundleDisplayName</key><string>Ember</string>
  <key>CFBundleIdentifier</key><string>com.usongon.ember</string>
  <key>CFBundleExecutable</key><string>Ember</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$VERSION</string>
  <key>CFBundleVersion</key><string>$BACKEND_BUILD</string>
  <key>EmberReleaseName</key><string>$RELEASE</string>
  <key>LSUIElement</key><true/>
  <key>LSMinimumSystemVersion</key><string>13.0</string>
</dict></plist>
PLIST
BIN="$target_dir/$target/release"
cp "$BIN/ember" "$BIN/emberd" "$BIN/ember-helper" "$APP/Contents/Resources/bin/"
daemon="$APP/Contents/Resources/bin/emberd"
codesign --force --sign - --options runtime "$daemon"
codesign --verify --strict "$daemon"
daemon_cdhash=$(codesign -d --verbose=4 "$daemon" 2>&1 | awk -F= '$1 == "CDHash" {print $2}')
[[ "$daemon_cdhash" =~ ^[0-9a-f]{40}$ ]]
cp -R shell/en.lproj shell/zh-Hans.lproj "$APP/Contents/Resources/"
cp shell/install-helper.sh shell/uninstall-helper.sh "$APP/Contents/Resources/"
chmod +x "$APP/Contents/Resources/install-helper.sh" "$APP/Contents/Resources/uninstall-helper.sh"
cp LICENSE "$APP/Contents/Resources/LICENSE"   # 许可随 app 分发，不露在 DMG 窗口

# Xcode 同时生成新版 macOS 的图标资源和旧系统使用的 ICNS。
xcrun actool assets/Ember.icon --app-icon Ember --platform macosx --target-device mac \
  --minimum-deployment-target 13.0 --compile "$APP/Contents/Resources" \
  --output-partial-info-plist "$STAGE/icon-info.plist" --output-format human-readable-text
test -s "$APP/Contents/Resources/Assets.car"
test -s "$APP/Contents/Resources/Ember.icns"
(cd "$STAGE" && /usr/libexec/PlistBuddy -c 'Merge icon-info.plist' "$APP/Contents/Info.plist")

# Pin the exact bytes authorized for installation. These files are also sealed by the bundle signature.
{
  echo 'enum EmberPayload { static let sha256: [String: String] = ['
  for file in "$APP/Contents/Resources/"*.sh "$APP/Contents/Resources/bin/"*; do
    digest=$(shasum -a 256 "$file" | cut -d' ' -f1)
    printf '    "%s": "%s",\n' "$(basename "$file")" "$digest"
  done
  echo ']'
  printf 'static let daemonCDHash = "%s"\n}\n' "$daemon_cdhash"
} > "$STAGE/EmberPayload.swift"
swiftc -parse-as-library -O shell/*.swift "$STAGE/EmberPayload.swift" \
  -o "$APP/Contents/MacOS/Ember" -target arm64-apple-macosx13.0 -framework SwiftUI -framework AppKit -framework ServiceManagement
strip -x "$APP/Contents/MacOS/Ember"
codesign --force --sign - "$APP"
codesign --verify --deep --strict "$APP"

# 引导背景
swiftc -O scripts/make-dmg-background.swift -o "$STAGE/mkbg" -framework AppKit
"$STAGE/mkbg" "$STAGE/background.png"

# Finder resolves disk aliases under /Volumes. hdiutil chooses an unused mountpoint.
hdiutil create -size 20m -fs HFS+ -volname "Ember $RELEASE" "$RW" >/dev/null
MP=$(hdiutil attach "$RW" -nobrowse | awk -F'\t' '$NF ~ /^\/Volumes\// { print $NF }')
[[ "$MP" == /Volumes/* && -d "$MP" ]]
MOUNTED=true
cp -R "$APP" "$MP/"
ln -s /Applications "$MP/Applications"
mkdir -p "$MP/.background"
cp "$STAGE/background.png" "$MP/.background/background.png"

osascript - "$MP" <<'EOF'
on run argv
  set mountAlias to (POSIX file (item 1 of argv)) as alias
  set mountPath to POSIX path of mountAlias
  set volumeName to name of (info for mountAlias)
  tell application "Finder"
    set buildDisk to disk volumeName
    if (POSIX path of (buildDisk as alias)) is not mountPath then
      repeat with candidate in (get every disk)
        if (POSIX path of ((contents of candidate) as alias)) is mountPath then
          set buildDisk to contents of candidate
          exit repeat
        end if
      end repeat
      if (POSIX path of (buildDisk as alias)) is not mountPath then error "无法确认构建卷"
    end if
    tell buildDisk
      open
      set current view of container window to icon view
      set toolbar visible of container window to false
      set statusbar visible of container window to false
      set bounds of container window to {100, 100, 760, 522}
      set vo to icon view options of container window
      set arrangement of vo to not arranged
      set icon size of vo to 96
      set background picture of vo to file ".background:background.png"
      set position of item "Ember.app" of container window to {160, 150}
      set position of item "Applications" of container window to {500, 150}
      close
    end tell
  end tell
end run
EOF
sync
hdiutil detach "$MP" >/dev/null
MOUNTED=false
hdiutil convert "$RW" -format UDZO -o "$STAGE/final.dmg" >/dev/null
hdiutil verify "$STAGE/final.dmg" >/dev/null
mv -f "$STAGE/final.dmg" "$OUTPUT"
ls -lh "$OUTPUT"
