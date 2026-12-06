# ember

让 Mac 在 AI agent 工作时保持唤醒，任务结束后正常休眠。合盖、断电都不中断任务；内置主流 agent，安装后自动识别，无需配置。

[English](README.en.md) · [下载最新版](https://github.com/usongon/ember/releases/latest)

## 功能

- **内置识别，开箱即用** — 支持 Claude Code、Codex、Qoder、千问办公、Antigravity、WorkBuddy 等主流 agent，安装即生效，无需填写路径。
- **合盖断电不中断** — 合上盖子或拔掉电源，正在运行的任务继续执行，适合过夜长任务。
- **结束自动休眠** — 工作停止后恢复系统休眠，避免空闲耗电。
- **低电量保护** — 电量低于阈值（默认 20%）时自动释放并发送通知，防止电池耗尽。
- **菜单栏状态** — EmberBar 实时显示运行状态、当前工作的 agent 与电量，支持手动保持 / 释放。
- **可扩展** — 通过配置文件添加自定义工具，或单独关闭某个内置项。

## 安装

从 [Releases](https://github.com/usongon/ember/releases) 下载 `ember-0.0.1-beta.dmg`，打开，把 **EmberBar.app 拖进「应用程序」**。

打开 EmberBar，点菜单里的 **「安装 ember…」**，输入一次管理员密码（合盖保护所需），即装好并开机自启，菜单栏常驻。全程无需终端。

> 安装包未签名。首次打开若提示「已损坏」或「无法验证开发者」：右键点 EmberBar →「打开」，再确认一次。仍不行则在终端执行一次 `xattr -cr /Applications/EmberBar.app`。

## 配置

默认无需配置。如需调整，编辑 `~/Library/Application Support/ember/config.toml`，保存后自动生效：空闲判定时长、低电量阈值、内置项开关、自定义工具规则均在其中。

常用命令：

```bash
ember status     # 查看状态
ember on | off   # 手动保持 / 释放
ember presets    # 查看内置 agent
ember doctor     # 诊断
```

从源码构建：`git clone` 后执行 `./scripts/install.sh`（需 Rust 与 Xcode 命令行工具）。

## 许可

[FSL-1.1-ALv2](LICENSE) — 个人使用、内部商用、教育与科研免费；用于竞争性产品或服务需授权。每个版本发布满两年后自动转为 Apache 2.0。

Crafted by usong