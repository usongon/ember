# Ember

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)

Ember 是个 Mac 菜单栏小工具。你让 Codex 或 Claude Code 跑长任务时，只要 Ember 检测到它还在工作，就会让 Mac 保持唤醒。你可以离开键盘，让任务接着跑。等任务结束，Mac 什么时候休眠，照常由系统决定。

**[下载 Ember 0.0.5.beta](https://github.com/usongon/ember/releases/download/v0.0.5.beta/Ember-0.0.5.beta.dmg)** · 适用于 Apple 芯片、macOS 13 或更高版本 · [English](README.md)

![Ember 菜单栏面板，显示 Codex 正在运行一个会话，合盖后仍可运行](assets/screenshots/menu.png)

## 第一次用

菜单和设置会跟随 macOS 的首选语言。如果想单独为 Ember 选择简体中文或英文，可以在「系统设置 → 通用 → 语言与地区 → 应用程序」里添加 Ember 并选择语言，然后重新打开应用。

1. 打开下载的 DMG，把 Ember 拖进「应用程序」，再从「应用程序」打开它。
2. 点屏幕右上角的 Ember 图标，选「启用后台服务…」。macOS 会请你输入管理员密码，允许 Ember 安装管理休眠的后台程序。
3. 保持默认的「自动」模式就好。下次你让 AI 跑任务时，点一下图标，就能看到 Ember 识别到了哪些工具。
4. 想在登录后自动显示菜单栏图标，可以在「设置」里开启「登录时打开 Ember」。后台服务会独立自动启动。

**第一次打开时，Mac 弹出「未打开“Ember”」怎么办？** Ember 是我免费做的小工具，目前还没有预算付 Apple 开发者会员的年费，所以这一版没做公证。弹窗里的「Apple 无法验证」说的就是缺少这份公证。macOS 如果检测到恶意软件，会发出另一种明确的警告。

如果安装包来自本项目的 GitHub 发布页，而且你信任它，先点「完成」，再进「系统设置 → 隐私与安全性」，向下滚动，在 Ember 旁点「仍要打开」，按提示确认。以后就能直接打开了。[Apple 的说明](https://support.apple.com/zh-cn/102445)

## 哪些任务能自动识别？

目前支持 Claude Code、Codex、Qoder、千问办公、WorkBuddy CLI，以及 Antigravity 的桌面端、CLI 和 IDE。你可以在设置里的「自动识别的工具」勾选自己常用的几款。

Ember 根据本机会话日志判断工具是否还在工作。Antigravity、Claude Code、Qoder 和 WorkBuddy CLI 的主对话安静下来后，后台命令可能还在写输出。能把新输出对应到启动它的会话和任务时，Ember 就会继续保持唤醒。

Qoder 的主对话回复完以后，子代理和后台 Bash 命令仍可以继续保活，在菜单中合算为一个会话。对于一直没有输出的 Bash 命令，Ember 还会核对 Qoder 记录的进程。合盖使用电池时，静默进程只在设定的进展窗口内保活。

对于 Codex，Ember 会跟踪主会话和子任务的日志，也能识别桌面端恢复的旧对话。收不到 Hook 时，仍在等结果的普通工具调用最多可保活 10 分钟。合盖使用电池时，普通调用仍受进展时限约束。

Ember 也能识别有明确时限的等待，包括 Codex 的 `clock.sleep`、Antigravity 的一次性 `schedule` 定时器，以及 Qoder 设置了超时的 `Monitor`。Qoder 主对话结束回复后，监听仍可继续。周期任务和常驻监听不会获得额外保活时间。

即使合盖使用电池，这些等待也算作任务进展。Ember 会在计划时长之外留出 30 秒接收结果，单次合计最多 1 小时。收到完成或取消信号后，这段额外保护会提前结束。低电量和过热保护始终有效。

对于千问办公，Ember 观察本机 SDK 日志。如果任务长时间完全静默，可以让自己控制的任务通过 `ember lease` 定期续租，或在菜单里选「保持唤醒 1 小时」。

## 让工具直接告诉 Ember 任务状态

从 0.0.2.beta 开始，Antigravity、Codex 和 Qoder 可以直接通知 Ember。打开 Ember 设置，展开「任务开始和结束时通知 Ember」，点想用的工具旁边的「接入」。这一步会把 Ember 的命令加入该工具的个人配置。同一个会话只算一次。

- **Codex** 在「设置 → Hooks」或 `/hooks` 中审阅 Ember 的五条命令。旧版用户点「更新」会将共享 Hook 迁移到本地插件，Codex 可能要求为新来源授权一次。此后其他工具调整共享 Hook 的顺序，不会影响插件授权。旧版 CLI 仍可使用共享 Hook。

  展开接入设置后，Ember 会自动核对已保存的授信记录。「刷新状态」只读取配置。如果两边显示不一致，请确认 Ember 和 Codex 使用同一份配置。具体哪些 Hook 可以运行，由 Codex 决定。
- **Qoder**：重启 IDE 让设置生效。使用 CLI 时，可以在受信任的工作目录输入 `/hooks` 检查。
- **Antigravity**：在 Customizations → Installed 中确认 Ember 插件已启用。它会区分「已经回复」和「后台还有任务」。

想撤销时，在同一位置点「断开」。如果 Codex 插件文件缺失，可以选择「修复」或「断开」。如果工具停止发送事件，最后一次事件默认在 15 分钟后过期。在「自动识别的工具」里取消勾选，会同时停用该工具的内置日志规则并忽略它的官方任务事件。自定义规则和租约仍然生效。`ember doctor` 会提示哪些已接入工具的事件被忽略。

## 合上盖子还能继续跑吗？

在 MacBook 上，右键点 Ember 图标，选「设置…」，开启「合盖时继续运行」并保存。等菜单里出现「合盖后仍可运行」，再合上盖子。

![MacBook 上的 Ember 设置，可以选择合盖或使用电池时是否保持唤醒，以及低电量保护的百分比](assets/screenshots/settings.png)

如果你只想在插电时保持唤醒，关掉「使用电池时也保持唤醒」。用电池时，电量低于设定值（默认 20%），Ember 会允许 Mac 正常休眠，手动模式也一样。连接扩展坞时，如果电池仍在持续放电，低电量保护也会生效。电池供电且合盖时，如果 macOS 报告严重过热，Ember 会解除保持，直到开盖或接上电源。

电池供电且合盖时，自动模式默认采信最近 5 分钟的会话进展、续租或达到阈值的进程 CPU 活动，失去信号后的宽限最多 1 分钟。若要把进展窗口调到 10 分钟，可运行 `ember config set --json '{"closed_battery_stall_secs":600}'`。设为 0 可关闭这层额外限制。日志新鲜度、Hook 和租约有效期、低电量及过热保护仍然生效。

当最后一个保活理由结束，Ember 会确认合盖保护已释放。如果 MacBook 仍在使用电池、盖子关闭且没有外接显示器，它会向 macOS 请求一次系统休眠。

## 更新和退出

- **更新 Ember 时**，先右键点图标，选「退出菜单栏」，再用新版替换「应用程序」里的 Ember。打开新版后，如果后台也需要更新，按提示授权即可，原来的设置会保留。
- **想让 Mac 照常休眠**，在菜单里选「允许休眠」就行。如果只点「退出菜单栏」，图标会消失，后台还在运行。
- **要移除后台服务**，在设置左下角点「后台服务」，选「移除后台服务…」。这也会关闭「登录时打开 Ember」。

## 给习惯用终端的人

```bash
ember status --live   # 看现在有哪些任务、Mac 是否在保持唤醒
ember on --for 1h     # 保持唤醒一小时
ember auto            # 切回自动模式
ember doctor          # 检查后台服务和电源状态
ember integrate status            # 查看各工具的接入状态
ember integrate codex              # 接入 Codex，也可以换成 qoder 或 antigravity
ember integrate codex --remove     # 移除 Codex 的接入
```

自定义识别规则放在 `~/Library/Application Support/ember/config.toml`。要从源码构建[本页的发布版本](https://github.com/usongon/ember/tree/v0.0.5.beta)，请先检出对应标签，在装好 Rust 和 Xcode 26 或更高版本的 Mac 上运行 `./scripts/build-dmg.sh`，生成的 DMG 在 `dist/`。

## 许可

当前源码版本采用 [MIT + NO CLAUDE License（MITNC-1.0）](LICENSE)。第 2 条将 Anthropic 及该条款界定的相关方排除在授权范围之外。独立第三方可依许可条款使用本软件，包括商业用途。第三方组件保留各自的许可，先前发布的版本继续适用各自原有的许可条款。

Crafted by usong
