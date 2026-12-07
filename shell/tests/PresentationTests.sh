#!/bin/bash
# Run the same presentation code in a real bundle under different macOS language preferences.
set -euo pipefail
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d "${TMPDIR:-/tmp}/ember-presentation.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
app="$tmp/PresentationTests.app/Contents"
mkdir -p "$app/MacOS" "$app/Resources"
cp -R shell/en.lproj shell/zh-Hans.lproj "$app/Resources/"
cat > "$app/Info.plist" <<'PLIST'
<plist version="1.0"><dict>
<key>CFBundleIdentifier</key><string>local.ember.presentation-tests</string>
<key>CFBundleExecutable</key><string>PresentationTests</string>
<key>CFBundleDevelopmentRegion</key><string>en</string>
<key>CFBundlePackageType</key><string>APPL</string>
</dict></plist>
PLIST
swiftc -parse-as-library -target arm64-apple-macosx13.0 \
    shell/EmberLocalization.swift shell/EmberState.swift shell/tests/PresentationTests.swift \
    -o "$app/MacOS/PresentationTests"
check() {
    EMBER_EXPECTED_LANGUAGE="$1" "$app/MacOS/PresentationTests" -AppleLanguages "$2"
}
check en '(en-GB)'
check zh-Hans '(zh-Hans-CN, en)'
check zh-Hans '(fr, zh-Hans)'
check en '(fr)'
