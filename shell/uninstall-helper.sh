#!/bin/bash
# 特权卸载脚本（由 EmberBar.app 经 osascript 管理员授权调用，以 root 运行）。
set -euo pipefail
LABEL="com.usongon.ember.helper"
pmset -a disablesleep 0 || true
launchctl unload "/Library/LaunchDaemons/$LABEL.plist" 2>/dev/null || true
rm -f "/Library/LaunchDaemons/$LABEL.plist" "/Library/PrivilegedHelperTools/$LABEL"
rm -f /usr/local/bin/emberd /usr/local/bin/ember
echo "helper uninstalled"