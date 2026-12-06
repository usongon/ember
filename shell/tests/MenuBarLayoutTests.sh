#!/bin/bash
# Run in a logged-in macOS session. Only the backend is replaced with fixtures.
set -euo pipefail
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d "${TMPDIR:-/tmp}/ember-menu-layout.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
app="$tmp/LayoutTests.app/Contents"
mkdir -p "$app/MacOS" "$app/Resources/bin"
cat > "$app/Info.plist" <<'PLIST'
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>local.ember.menu-layout-tests</string>
<key>CFBundleExecutable</key><string>LayoutTests</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.0.1</string>
<key>LSUIElement</key><true/>
</dict></plist>
PLIST
cat > "$app/Resources/bin/ember" <<'CLI'
#!/bin/sh
[ "$*" = "status --live --json" ] || exit 1
sleep 0.2
cat "$(dirname "$0")/../status.json"
CLI
chmod +x "$app/Resources/bin/ember"
swiftc -parse-as-library -target arm64-apple-macosx13.0 \
  shell/EmberApp.swift shell/EmberMenuBar.swift shell/EmberState.swift shell/tests/MenuBarLayoutTests.swift \
  -o "$app/MacOS/LayoutTests"
"$app/MacOS/LayoutTests"
