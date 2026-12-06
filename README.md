# ember

让 Mac 在 AI agent 干活时不休眠——合盖、断电都不打断；任务一停，立刻恢复正常休眠省电。**内置主流 agent，装好即用，零配置。**

[English](README.en.md) · [下载最新版](https://github.com/usongon/ember/releases/latest)

## 功能

- **开箱即用** — 内置 Claude Code、Codex、Qoder、Antigravity、千问办公、WorkBuddy 等主流 agent 的检测，装好就生效，不用填任何路径。
- **合盖断电不打断** — 笔记本合上盖子、拔掉电源，agent 继续跑。长任务过夜不中断。
- **闲时正常休眠** — 任务一结束立即放手，Mac 该睡就睡，不空耗电池。
- **低电自动放手** — 电量低于阈值（默认 20%）自动恢复休眠并通知你，绝不把电池跑干。
- **菜单栏一眼掌握** — EmberBar 显示当前状态、哪个 agent 在干活、电量；手动保持/释放一键切换。
- **轻量节能** — 基于 macOS 原生能力，常驻内存几 MB，空闲几乎零 CPU。
- **可拓展** — 自定义 agent 加一条规则即可；支持 lease/hooks 精确声明，内置预设可单独关闭。

## 内置支持的 Agent

| Agent | 形态 | 检测方式 |
|---|---|---|
| Claude Code | CLI | 会话记录新鲜度 |
| Codex | CLI | 会话记录新鲜度 |
| Qoder | 桌面 + CLI | 会话记录新鲜度 |
| Antigravity | 桌面 + CLI | 会话记录新鲜度 |
| 千问办公 QwenWork | 桌面 | 运行日志新鲜度 |
| WorkBuddy（腾讯 CodeBuddy） | 桌面 + CLI | 会话记录新鲜度 |

> 检测原理：agent 工作时持续写会话记录，ember 监听这些文件的新鲜度——即使在零 CPU 的网络等待中也能确认它在工作。更多 agent 用自定义规则或 lease 接入，见下。

## 安装

从 [Releases](https://github.com/usongon/ember/releases) 下载 `ember-0.0.1-beta.dmg`，打开后终端执行：

```bash
cd /Volumes/ember*/
sudo ./install.sh
```

一次管理员授权（合盖保护需要），守护随登录自启。菜单栏壳：把 `EmberBar.app` 拖入 `/Applications`。

安装包未做开发者签名，首次打开若提示「已损坏」，执行一次即可：

```bash
xattr -cr /Applications/EmberBar.app
```

## 配置

**默认零配置**——内置预设已覆盖主流 agent。需要调整时编辑 `~/Library/Application Support/ember/config.toml`（改完自动生效）：

```toml
grace_secs = 60               # 任务停止后的宽限，显式结束则立即休眠
battery_threshold = 20        # 低电放手阈值 %
disabled_presets = ["workbuddy"]   # 关闭个别内置预设

# 自定义 agent：加一条会话记录规则
[[file_rules]]
glob = "~/.myagent/sessions/**/*.jsonl"
freshness_window_secs = 180

# 或进程规则（构建/下载等「存在即工作」的工具）
[[process_rules]]
match = "ffmpeg"
mode = "presence"
```

**精确接入（lease/hooks）**：让 agent 主动声明工作状态，比文件监听更准。以 Qoder 为例，在 hooks 里：

```bash
ember lease acquire --tool qoder --id <会话id> --ttl 300   # 开始/续租
ember lease release --id <会话id>                          # 结束
```

## CLI

```bash
ember status            # 当前状态、哪个 agent 在干活、电量
ember presets           # 查看内置预设及开关
ember on | off | auto   # 手动保持 / 释放 / 自动
ember doctor            # 诊断
```

## 从源码构建

```bash
git clone https://github.com/usongon/ember.git
cd ember
./scripts/install.sh        # 需要 Rust（2024 edition）+ Xcode Command Line Tools
```

## 许可

[FSL-1.1-ALv2](LICENSE) — 个人使用、内部商用、教育与科研免费；竞争性产品或服务需授权。每个版本发布满两年后自动转为 Apache 2.0。

Crafted by usong