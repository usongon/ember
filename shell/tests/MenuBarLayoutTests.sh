#!/bin/bash
# Run in a logged-in macOS session with fixture service state and isolated tool settings.
set -euo pipefail
cd "$(dirname "$0")/../.."
tmp=$(mktemp -d "${TMPDIR:-/tmp}/ember-menu-layout.XXXXXX")
trap 'rm -rf "$tmp"' EXIT
app="$tmp/LayoutTests.app/Contents"
mkdir -p "$app/MacOS" "$app/Resources/bin" "$app/Resources/test-home"
target_dir="${CARGO_TARGET_DIR:-$tmp/target}"
cargo build --locked --target-dir "$target_dir" -p emberd --bin ember
cp "$target_dir/debug/ember" "$app/Resources/bin/fixture-ember"
cp crates/emberd/tests/fixtures/codex "$app/Resources/bin/"
cp crates/emberd/tests/fixtures/codex-approvals.toml "$app/Resources/"
cp -R shell/en.lproj shell/zh-Hans.lproj "$app/Resources/"
cat > "$app/Info.plist" <<'PLIST'
<plist version="1.0"><dict>
<key>CFBundleDevelopmentRegion</key><string>en</string>
<key>CFBundleIdentifier</key><string>local.ember.menu-layout-tests</string>
<key>CFBundleExecutable</key><string>LayoutTests</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>0.0.1</string>
<key>CFBundleVersion</key><string>7</string>
<key>LSUIElement</key><true/>
</dict></plist>
PLIST
cat > "$app/Resources/bin/ember" <<'CLI'
#!/bin/sh
bin=$(dirname "$0")
case "$1" in
    status)
        [ "$*" = "status --live --json" ] || exit 1
        sleep 0.2
        cat "$bin/../status.json" ;;
    config|integrate)
        home=$(cd "$bin/../test-home" && pwd -P)
        legacy=0
        if [ -f "$bin/../legacy" ]; then legacy=1; fi
        exec /usr/bin/env -i EMBER_UI_LANGUAGE="$EMBER_UI_LANGUAGE" EMBER_TEST_LEGACY="$legacy" \
            HOME="$home" PATH="$bin:/usr/bin:/bin:/usr/sbin:/sbin" "$bin/fixture-ember" "$@" ;;
    *) exit 1 ;;
esac
CLI
chmod +x "$app/Resources/bin/ember"
swiftc -parse-as-library -target arm64-apple-macosx13.0 \
  shell/EmberLocalization.swift shell/EmberLoginItem.swift shell/EmberApp.swift shell/EmberMenuBar.swift shell/EmberState.swift shell/tests/MenuBarLayoutTests.swift \
  -o "$app/MacOS/LayoutTests"
for language in en zh-Hans; do
    HOME="$app/Resources/test-home" CFFIXED_USER_HOME="$app/Resources/test-home" \
        "$app/MacOS/LayoutTests" -AppleLanguages "($language)"
done
