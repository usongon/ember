# Ember — keep your Mac awake while AI coding agents work

Ember is a macOS menu bar app for long-running Claude Code and OpenAI Codex tasks. Start a job and step away. Ember detects activity from your coding tools, keeps your Mac awake while they work, and releases its hold when the work ends. On a MacBook, you can also let a job continue with the lid closed.

**[Download Ember for Apple silicon](https://github.com/usongon/ember/releases/download/v0.0.2.beta/Ember-0.0.2.beta.dmg)** · macOS 13 or later · [Release notes](https://github.com/usongon/ember/releases/tag/v0.0.2.beta) · [简体中文](README.zh-CN.md)

![Ember’s menu bar panel showing an active Codex session and permission to close the lid](assets/screenshots/menu.png)

## Get started

The current beta uses Simplified Chinese for its menus. The labels below match what you’ll see on screen.

1. Open the DMG, drag **Ember** into **Applications**, and launch it from there.
2. Click the menu bar icon and choose **Enable background service** (启用后台服务…). macOS asks for administrator permission to install the helper that manages sleep.
3. Leave **Automatic** (自动) selected and start a task. Click the icon to see which tools are active.

This beta hasn’t been notarized by Apple. If macOS says it could not verify Ember and you trust the copy you downloaded from this project’s release page, click **Done**, then go to **System Settings → Privacy & Security → Open Anyway**. [Apple’s instructions](https://support.apple.com/en-us/102445)

## Supported coding tools

Ember detects activity from **Claude Code, OpenAI Codex, Qoder, QwenWork (千问办公), WorkBuddy CLI**, and the **Antigravity** desktop app, CLI, and IDE. Choose which tools to watch in **Settings → Automatically detected tools** (设置… → 自动识别的工具).

By default, Ember watches local session logs. A job can look idle after three minutes without a log update. For Antigravity, Ember also recognizes final replies and cancellations, and keeps the Mac awake if a background command is still running after a reply.

### Connect task events for Codex, Qoder, or Antigravity

For these three tools, Ember can also receive task start and finish events. In Settings, expand **Notify Ember when tasks start and finish** (任务开始和结束时通知 Ember) and click **Connect** (接入) beside the tool. This adds Ember’s command to the tool’s user configuration. A session reported by both a hook and a log counts once.

- **Codex** — Review and trust Ember’s command in the CLI’s `/hooks` menu or the desktop app’s Hooks settings.
- **Qoder** — Restart the IDE to load the changes. In the CLI, run `/hooks` from a trusted working directory to check.
- **Antigravity** — Open **Customizations → Installed** and check that Ember is enabled.

Choose **Disconnect** (移除接入) to remove the integration. If a tool stops sending events, its last event expires after 15 minutes by default. Ember continues to check session logs.

## Keep a MacBook running with the lid closed

Right-click the Ember icon, choose **Settings** (设置…), enable **Keep running with the lid closed** (合盖时继续运行), and save. Close the lid once the menu shows **Can run with the lid closed** (合盖后仍可运行).

![MacBook settings for closed-lid use, battery power, and the low-battery cutoff](assets/screenshots/settings.png)

- **On battery power**, Ember lets the Mac sleep below the configured charge level (20% by default), including in manual modes. Turn off **Stay awake on battery** (使用电池时也保持唤醒) to limit protection to times when your Mac is plugged in.
- **With the lid closed on battery**, Automatic looks for session progress or a renewed keep-awake request within the last five minutes, or activity that meets a configured CPU threshold. Once those signals stop, the grace period is at most one minute. For a long, quiet job, choose **Stay awake for one hour** (保持唤醒 1 小时) or **Stay awake continuously** (持续保持唤醒).
- **When the last job or manual hold ends**, Ember checks that it has released its closed-lid protection. If the MacBook is still on battery with the lid closed and no external display attached, Ember requests sleep. If macOS reports serious thermal pressure while the lid is closed on battery, Ember releases its hold until you open the lid or plug in.

## Update or turn off Ember

- To update, right-click the icon, choose **Quit menu bar** (退出菜单栏), then replace Ember in Applications. Launch the new copy and authorize the background service update if prompted. Your preferences carry over.
- To let your Mac sleep, choose **Allow sleep** (允许休眠). Quitting the menu bar app leaves the background service running.
- To remove the background service, open Settings and choose **Background service → Remove background service** (后台服务 → 移除后台服务…).

## Command line

```bash
ember status --live            # Show active tools and what is keeping the Mac awake
ember on --for 1h              # Keep the Mac awake for one hour
ember auto                     # Return to Automatic
ember doctor                   # Check the background service and power settings
ember integrate status         # List configured task integrations
ember integrate codex          # Connect Codex (also accepts qoder or antigravity)
ember integrate codex --remove # Disconnect Codex
```

Custom detection rules live in `~/Library/Application Support/ember/config.toml`. To build the [published beta](https://github.com/usongon/ember/tree/v0.0.2.beta) from source, check out its tag and run `./scripts/build-dmg.sh` on a Mac with Rust and Xcode 26 or later. The DMG is written to `dist/`.

## License

Personal and internal business use are permitted. Each version becomes available under Apache 2.0 two years after publication. [FSL-1.1-ALv2 license](LICENSE)

Crafted by usong
