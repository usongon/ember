# ember

Agent 感知的 macOS 防休眠守护。电量不低且有任务（AI agent / 构建 / 下载）在工作时保持唤醒，闲时正常休眠。断电、合盖均适用。

[English](README.en.md) · [下载最新版](https://github.com/usongon/ember/releases/latest)

## 功能

- **三种证据源**（可插拔，OR 聚合）：
  - `lease` — 任务主动声明（最精确）。AI agent 经 hooks/CLI 持有租约，TTL 心跳续租，崩溃自动过期。
  - `file` — transcript/日志新鲜度（mtime 窗口）。零 CPU 的网络等待也能证明在工作。
  - `process` — 进程存在 / 子树 CPU 阈值规则（TOML 配置，通用兜底）。
- **双层防休眠**：闲置休眠用 `caffeinate -i -w`（崩溃即自动释放）；合盖休眠用 root helper 管 `pmset disablesleep`（连接活性看门狗，守护退出即还原）。
- **电池守卫**：电池供电且低于阈值（默认 20%）自动释放一切、恢复休眠并通知；回差防抖，插电永不触发。
- **IDE 守卫**：IDE 内嵌 agent（Qoder/Cursor/Code…）的进程证据是误导证据，配置加载期即拒绝并指路 lease/file。
- **菜单栏壳**（可选）：EmberBar 显示状态/证据/电量，手动 On/Off/Auto。
- **崩溃安全**：租约 TTL、helper 断连即还原、启动置 0、重启粘性防护、原子写孤儿清扫。

## 安装

### 下载即用（推荐）

从 [Releases](https://github.com/usongon/ember/releases) 下载 `ember-0.0.1-beta.dmg`，打开后终端执行：

```bash
cd /Volumes/ember*/
sudo ./install.sh
```

一次 admin 授权安装 root helper（合盖保护必需），用户级守护随登录自启。菜单栏壳：把 `EmberBar.app` 拖入 `/Applications`。

安装包未做开发者签名，首次打开若提示「已损坏」，执行一次：

```bash
xattr -cr /Applications/EmberBar.app
```

### 从源码构建

```bash
git clone https://github.com/usongon/ember.git
cd ember
./scripts/install.sh        # cargo build --release + 安装
```

要求：Rust（2024 edition）、macOS 13+、Xcode Command Line Tools（菜单栏壳）。

## 配置

`~/Library/Application Support/ember/config.toml`（修改后自动热重载）：

```toml
tick_secs = 2                 # 求值周期
grace_secs = 60               # 证据沉默宽限（显式 release 跳过宽限立即休眠）
battery_threshold = 20        # 低电阈值 %
battery_hysteresis = 5        # 回差 %

[[process_rules]]
match = "ffmpeg"              # 进程名（精确 basename）
mode = "presence"             # presence（存在即工作）| cpu

[[process_rules]]
match = "cargo"
mode = "cpu"
threshold_percent = 5.0       # cpu 模式必填，子树 CPU 超阈值才工作

[[file_rules]]
glob = "~/.claude/projects/**/*.jsonl"
freshness_window_secs = 120
```

> IDE 宿主进程（Qoder/Cursor/Code/Antigravity/Windsurf/Trae/Zed）的 process 规则会被加载期拒绝——请用 lease 或 file 源。

## Qoder 接入（hooks → lease）

在 Qoder hooks 配置中，工作开始事件调用续租、结束事件调用释放：

```bash
# 工作开始 / 每次工具调用（幂等续租）
ember lease acquire --tool qoder --id <session-id> --ttl 300 --task "当前任务"
# 工作结束
ember lease release --id <session-id>
```

`acquire` 写租约文件 + 即时门铃，守护短暂不可用也不阻塞 hook。等待用户权限确认期间持续续租即算工作。其他 agent（Claude Code/Codex 等）同理，或用 file 源监听其 transcript。

## CLI

```bash
ember status [--json]                 # 状态（守护不在时回退快照，标 stale）
ember on | off | auto                 # 手动覆盖
ember lease acquire|heartbeat|release|list
ember doctor                          # 诊断：helper/assertions/config/warnings/leases
```

## 工作原理

- 守护 `emberd`（用户级，无 root）每 tick 求值三源 → 纯函数决策 → 管理 caffeinate assertion + 经 socket 通知 root helper 切换 `pmset disablesleep`。
- 单 unix socket 枢纽：CLI 请求/应答即时；helper 作为 root 客户端连入，连接活性互为看门狗。
- 文件仅两处：`leases/`（外部写入边界，TTL 崩溃安全）+ `state.json`（边沿触发快照，空闲零写入）。
- 平台工具替代 FFI：caffeinate(8)/pmset(1)/ps(1)，零 IOKit/sysctl 绑定。

## 已知限制

- 合盖/电池真机行为需在 MacBook 验证（开发机 Mac mini 无盖无电池）。
- `process` 源 `%cpu` 是 ps 的衰减平均（最长 1 分钟），非瞬时；秒级判断请用 lease。
- 守护重启瞬间 caffeinate 有短暂 assertion 空窗（安全方向：趋向休眠）。

## 许可

[FSL-1.1-ALv2](LICENSE) — 个人使用、内部商用、教育与科研免费；竞争性产品或服务需授权。每个版本发布满两年后自动转为 Apache 2.0。

Crafted by usong