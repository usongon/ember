# Ember

Ember 是个 Mac 菜单栏小工具。你让 Codex 或 Claude Code 跑长任务时，只要 Ember 检测到它还在工作，就会让 Mac 保持唤醒。你可以离开键盘，让任务接着跑。等任务结束，Mac 什么时候休眠，照常由系统决定。

**[下载 Ember 0.0.2.beta](https://github.com/usongon/ember/releases/download/v0.0.2.beta/Ember-0.0.2.beta.dmg)** · 适用于 Apple 芯片、macOS 13 或更高版本 · [English](README.md)

![Ember 菜单栏面板，显示 Codex 正在运行一个会话，合盖后仍可运行](assets/screenshots/menu.png)

## 第一次用

菜单和设置会跟随 macOS 的首选语言。如果想单独为 Ember 选择简体中文或英文，可以在「系统设置 → 通用 → 语言与地区 → 应用程序」里添加 Ember 并选择语言，然后重新打开应用。

1. 打开下载的 DMG，把 Ember 拖进「应用程序」，再从「应用程序」打开它。
2. 点屏幕右上角的 Ember 图标，选「启用后台服务…」。macOS 会请你输入管理员密码，允许 Ember 安装管理休眠的后台程序。
3. 保持默认的「自动」模式就好。下次你让 AI 跑任务时，点一下图标，就能看到 Ember 识别到了哪些工具。

**第一次打开时，Mac 弹出「未打开“Ember”」怎么办？** Ember 是我免费做的小工具，目前还没有预算付 Apple 开发者会员的年费，所以这一版没做公证。弹窗里的「Apple 无法验证」说的就是缺少这份公证。macOS 如果检测到恶意软件，会发出另一种明确的警告。

如果安装包来自本项目的 GitHub 发布页，而且你信任它，先点「完成」，再进「系统设置 → 隐私与安全性」，向下滚动，在 Ember 旁点「仍要打开」，按提示确认。以后就能直接打开了。[Apple 的说明](https://support.apple.com/zh-cn/102445)

## 哪些任务能自动识别？

目前支持 Claude Code、Codex、Qoder、千问办公、WorkBuddy CLI，以及 Antigravity 的桌面端、CLI 和 IDE。你可以在设置里的「自动识别的工具」勾选自己常用的几款。

默认情况下，Ember 根据本机会话日志判断工具是否还在工作。它能识别 Antigravity 的最终回复和取消操作。同一对话启动的后台命令仍在跑时，收到回复也会继续保持唤醒。任务如果连续三分钟没写日志（默认设置），仍可能漏掉。

## 让工具直接告诉 Ember 任务状态

从 0.0.2.beta 开始，Antigravity、Codex 和 Qoder 可以直接通知 Ember。打开 Ember 设置，展开「任务开始和结束时通知 Ember」，点想用的工具旁边的「接入」。这一步会把 Ember 的命令加入该工具的个人配置。同一个会话只算一次。

- **Codex**：在 CLI 输入 `/hooks`，或到桌面端的 Hooks 设置中审阅并信任 Ember 的命令。
- **Qoder**：重启 IDE 让设置生效。使用 CLI 时，可以在受信任的工作目录输入 `/hooks` 检查。
- **Antigravity**：在 Customizations → Installed 中确认 Ember 插件已启用。它会区分「已经回复」和「后台还有任务」。

想撤销时，在同一位置点「移除接入」。如果工具崩溃或长时间没有发来新事件，Ember 会让保活到期（默认 15 分钟），并继续参考会话日志。在电池供电且合盖时，自动模式只采信最近 5 分钟的会话进展、续租或达到阈值的进程 CPU 活动，失去信号后的宽限最多 1 分钟。跑很长时间又几乎没有输出的任务，可以在菜单里点「保持唤醒 1 小时」，或选「持续保持唤醒」并在完成后切回「自动」。

## 合上盖子还能继续跑吗？

在 MacBook 上，右键点 Ember 图标，选「设置…」，开启「合盖时继续运行」并保存。等菜单里出现「合盖后仍可运行」，再合上盖子。

![MacBook 上的 Ember 设置，可以选择合盖或使用电池时是否保持唤醒，以及低电量保护的百分比](assets/screenshots/settings.png)

如果你只想在插电时保持唤醒，关掉「使用电池时也保持唤醒」。用电池时，电量低于设定值（默认 20%），Ember 会允许 Mac 正常休眠，手动模式也一样。电池供电且合盖时，如果 macOS 报告严重过热，Ember 会解除保持，直到开盖或接上电源。

当最后一个保活理由结束，Ember 会确认合盖保护已释放。如果 MacBook 仍在使用电池、盖子关闭且没有外接显示器，它会向 macOS 请求一次系统休眠。

## 更新和退出

- **更新 Ember 时**，先右键点图标，选「退出菜单栏」，再用新版替换「应用程序」里的 Ember。打开新版后，如果后台也需要更新，按提示授权即可，原来的设置会保留。
- **想让 Mac 照常休眠**，在菜单里选「允许休眠」就行。如果只点「退出菜单栏」，图标会消失，后台还在运行。
- **要移除后台服务**，在设置左下角点「后台服务」，选「移除后台服务…」。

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

自定义识别规则放在 `~/Library/Application Support/ember/config.toml`。要从源码构建[本页的发布版本](https://github.com/usongon/ember/tree/v0.0.2.beta)，请先检出对应标签，在装好 Rust 和 Xcode 26 或更高版本的 Mac 上运行 `./scripts/build-dmg.sh`，生成的 DMG 在 `dist/`。

## 许可

你可以自己用，也可以在公司内部用。商业分发等用途请参阅 [FSL-1.1-ALv2 许可](LICENSE)。每个版本发布满两年后转为 Apache 2.0。

Crafted by usong
