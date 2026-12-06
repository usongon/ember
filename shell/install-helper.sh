#!/bin/bash
# 特权安装脚本（由 EmberBar.app 经 osascript 管理员授权调用，以 root 运行）。
# $1 = 当前用户主目录。二进制在脚本同级 bin/。只做需要 root 的部分。
set -euo pipefail
HOME_DIR="$1"
RES="$(cd "$(dirname "$0")" && pwd)"
SOCK="$HOME_DIR/Library/Application Support/ember/ember.sock"
LABEL="com.usongon.ember.helper"

mkdir -p /Library/PrivilegedHelperTools /usr/local/bin
install -m 755 "$RES/bin/ember-helper" "/Library/PrivilegedHelperTools/$LABEL"

cat > "/Library/LaunchDaemons/$LABEL.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>$LABEL</string>
  <key>ProgramArguments</key><array>
    <string>/Library/PrivilegedHelperTools/$LABEL</string>
    <string>$SOCK</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
</dict></plist>
PLIST

launchctl unload "/Library/LaunchDaemons/$LABEL.plist" 2>/dev/null || true
launchctl load "/Library/LaunchDaemons/$LABEL.plist"

install -m 755 "$RES/bin/emberd" /usr/local/bin/emberd
install -m 755 "$RES/bin/ember" /usr/local/bin/ember
echo "helper installed"