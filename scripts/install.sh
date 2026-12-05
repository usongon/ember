#!/bin/bash
# ember 安装：一次 admin 授权装 root helper，用户级 daemon 走 LaunchAgent。
# 源码仓库（scripts/install.sh）自动 cargo build；DMG（根 install.sh + bin/）用预构建 binaries。
set -euo pipefail
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
if [ -d "$SCRIPT_DIR/../crates" ]; then ROOT="$SCRIPT_DIR/.."; else ROOT="$SCRIPT_DIR"; fi
cd "$ROOT"

LABEL_DAEMON="com.usongon.ember"
LABEL_HELPER="com.usongon.ember.helper"
REAL_USER="${SUDO_USER:-$USER}"
USER_HOME="$(eval echo ~"$REAL_USER")"
RUNTIME="$USER_HOME/Library/Application Support/ember"
SOCK="$RUNTIME/ember.sock"

uninstall() {
  echo "卸载 ember（先还原 disablesleep）..."
  sudo pmset -a disablesleep 0 || true
  launchctl unload "$USER_HOME/Library/LaunchAgents/$LABEL_DAEMON.plist" 2>/dev/null || true
  sudo launchctl unload "/Library/LaunchDaemons/$LABEL_HELPER.plist" 2>/dev/null || true
  rm -f "$USER_HOME/Library/LaunchAgents/$LABEL_DAEMON.plist"
  sudo rm -f "/Library/LaunchDaemons/$LABEL_HELPER.plist" "/Library/PrivilegedHelperTools/$LABEL_HELPER"
  sudo rm -f /usr/local/bin/ember /usr/local/bin/emberd
  echo "已卸载。运行目录 $RUNTIME 保留（含配置/快照），可手动删除。"
  exit 0
}
[ "${1:-}" = "--uninstall" ] && uninstall

if [ -x "./bin/ember" ] && [ ! -x "target/release/ember" ]; then
  BIN_DIR="./bin"; echo "用预构建 binaries: $BIN_DIR"
else
  echo "构建 release..."; cargo build --release --workspace; BIN_DIR="target/release"
fi

echo "安装 CLI + daemon 到 /usr/local/bin（需 admin）..."
sudo install -m 755 "$BIN_DIR/ember" /usr/local/bin/ember
sudo install -m 755 "$BIN_DIR/emberd" /usr/local/bin/emberd

echo "安装 root helper..."
sudo mkdir -p /Library/PrivilegedHelperTools
sudo install -m 755 "$BIN_DIR/ember-helper" "/Library/PrivilegedHelperTools/$LABEL_HELPER"
sudo tee "/Library/LaunchDaemons/$LABEL_HELPER.plist" >/dev/null <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$LABEL_HELPER</string>
  <key>ProgramArguments</key><array>
    <string>/Library/PrivilegedHelperTools/$LABEL_HELPER</string>
    <string>$SOCK</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict></plist>
PLIST
sudo launchctl unload "/Library/LaunchDaemons/$LABEL_HELPER.plist" 2>/dev/null || true
sudo launchctl load "/Library/LaunchDaemons/$LABEL_HELPER.plist"

echo "安装用户级 daemon LaunchAgent..."
mkdir -p "$USER_HOME/Library/LaunchAgents" "$RUNTIME/leases"
cat > "$USER_HOME/Library/LaunchAgents/$LABEL_DAEMON.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$LABEL_DAEMON</string>
  <key>ProgramArguments</key><array><string>/usr/local/bin/emberd</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>$RUNTIME/emberd.log</string>
</dict></plist>
PLIST
launchctl unload "$USER_HOME/Library/LaunchAgents/$LABEL_DAEMON.plist" 2>/dev/null || true
launchctl load "$USER_HOME/Library/LaunchAgents/$LABEL_DAEMON.plist"

echo "完成。ember status 查看状态；ember doctor 诊断。"
echo "菜单栏壳（可选）：把 EmberBar.app 拖入 /Applications。"