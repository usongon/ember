#!/bin/bash
# ember 验证 runbook：自动检查落报告文件；MacBook 物理项打印清单由人执行。
# 用法: ./scripts/verify.sh   （报告: ~/ember-verify-report.txt）
set -o pipefail
REPORT="$HOME/ember-verify-report.txt"
EMBER="$(command -v ember || echo ./target/release/ember)"
{
echo "ember 验证报告  $(date '+%Y-%m-%d %H:%M:%S')"
echo "主机: $(scutil --get ComputerName 2>/dev/null)  机型: $(sysctl -n hw.model)"
echo "=================================================="

echo "[1] root helper 是否安装"
if [ -x /Library/PrivilegedHelperTools/com.usongon.ember.helper ]; then echo "  已安装 ✓"; else echo "  未安装 ✗（先在 Ember.app 点安装）"; fi

echo "[2] 守护进程是否运行"
pgrep -x emberd >/dev/null && echo "  emberd 运行中 ✓" || echo "  emberd 未运行 ✗"

echo "[3] launchd  job 是否加载"
launchctl list 2>/dev/null | grep -q com.usongon.ember && echo "  用户 LaunchAgent 已加载 ✓" || echo "  用户 LaunchAgent 未加载 ✗"
sudo -n launchctl list 2>/dev/null | grep -q com.usongon.ember.helper && echo "  root LaunchDaemon 已加载 ✓" || echo "  root LaunchDaemon 未加载（或需 sudo）"

echo "[4] 当前状态"
"$EMBER" status --live 2>&1 | sed 's/^/  /'

echo "[5] 诊断"
"$EMBER" doctor 2>&1 | sed 's/^/  /'

echo "[6] 防闲置休眠 assertion（holding 时应有 emberd）"
pmset -g assertions 2>/dev/null | grep -i 'emberd.*PreventUserIdleSystemSleep' | sed 's/^/  /' || echo "  无 emberd assertion（当前非 holding 属正常）"

echo "[7] 合盖开关当前值"
pmset -g 2>/dev/null | grep -iE '^[[:space:]]*SleepDisabled[[:space:]]' | sed 's/^/  /' || echo "  无法读到 SleepDisabled"

echo "[8] 电池"
pmset -g batt 2>/dev/null | sed 's/^/  /'

echo "=================================================="
echo "MacBook 物理检查清单（需人工执行，mini 无盖无电池测不了）:"
echo "  A. 合盖不断活: 让一个 agent 跑长任务 -> 确认 ember status 为 Holding -> 合盖 ->"
echo "     等 1 分钟 -> 开盖 -> 任务应仍在跑、ember 仍 Holding。"
echo "  B. 断电合盖: 拔电源 + 合盖，重复 A，任务应不中断。"
echo "  C. 干完就睡: 结束任务(lease release 或 agent 停止) -> 保持结束后，用 pmset -g log 核对真实 Sleep 记录。"
echo "     重复测试：1 小时到期、结束前开盖、插电、外接显示器；后三种不应触发主动休眠。"
echo "  D. 低电放手: 临时把 config.toml battery_threshold 调到高于当前电量 ->"
echo "     ember 应 Blocked + 通知 + 恢复休眠；调回后恢复。"
echo "  E. 崩溃还原: kill -9 emberd -> 数秒内 pmset disablesleep 应回 0。"
echo "  F. 重启还原: 重启后 pmset -g disablesleep 应为 0/未设置。"
} | tee "$REPORT"
echo ""
echo "报告已存: $REPORT"
