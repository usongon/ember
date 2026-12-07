# Ember

Ember is a Mac menu bar app that keeps your computer awake while tools like Codex or Claude Code are working. You can step away from the keyboard and let a job run. When the work finishes, your usual macOS sleep settings take over.

**[Download Ember 0.0.2.beta](https://github.com/usongon/ember/releases/download/v0.0.2.beta/Ember-0.0.2.beta.dmg)** · Apple silicon, macOS 13 or later · [中文](README.md)

![Ember showing one active Codex chat and confirming that the job can continue with the lid closed](assets/screenshots/menu.png)

## Get started

1. Open the DMG, drag Ember into Applications and launch it from there.
2. Click Ember in the menu bar and choose **启用后台服务…** (Enable background service). Enter your administrator password when macOS asks permission to install the helper that manages sleep.
3. Leave Ember on **自动** (Automatic). The next time you start a job, click the icon to see which tools Ember has picked up.

**Seeing “Ember Not Opened” the first time you launch it?** I make Ember available for free, and I can’t afford the Apple Developer Program membership fee right now. That’s why I haven’t submitted this beta to Apple for notarization. The “Apple could not verify” message refers to that missing check. macOS gives a different warning when it detects malware.

If you got the DMG from this project's GitHub releases and trust it, click **Done**. Open **System Settings → Privacy & Security**, scroll down to the entry for Ember and click **Open Anyway**. Confirm when prompted. After that you can open Ember normally. [Apple’s instructions](https://support.apple.com/en-us/102445)

## Which tools does it recognize?

Ember supports Claude Code, Codex, Qoder, QwenWork (千问办公), WorkBuddy CLI, and the Antigravity desktop app, CLI and IDE. You can choose which tools to watch under **自动识别的工具** in Settings.

By default Ember follows local conversation logs. It recognizes Antigravity’s final replies and cancellations, and keeps the Mac awake if a reply arrives while a background command is still running. After three minutes without a log update (the default), Ember can lose track of a job.

## Receive task events directly

Starting with 0.0.2.beta, Antigravity, Codex and Qoder can notify Ember directly. In Ember Settings, expand **任务开始和结束时通知 Ember** and click **接入** next to the tool. This adds Ember’s command to that tool’s user configuration. A conversation seen in both a hook and a log counts once.

- **Codex** — Review and trust Ember’s commands in the CLI’s `/hooks` menu or the desktop Hooks settings.
- **Qoder** — Restart the IDE to load the changes. In the CLI, run `/hooks` from a trusted working directory to check.
- **Antigravity** — Check that Ember is enabled under Customizations → Installed. Antigravity reports whether background tasks are still running after a reply.

Click **移除接入** to remove the integration. If the tool crashes or stops sending events, its last event expires after 15 minutes by default. Ember continues to check conversation logs. On battery with the lid closed, Automatic uses session activity or lease renewals from the last five minutes, or a configured CPU rule that still meets its threshold. The grace period after activity disappears is capped at one minute. For a long, silent job, choose **保持唤醒 1 小时** for one hour or **持续保持唤醒** until you switch back to Automatic.

## Running with the lid closed

On a MacBook, right-click the menu bar icon and choose **设置…** (Settings). Turn on **合盖时继续运行** and save. Once the menu shows **合盖后仍可运行**, you can close the lid.

![MacBook settings for running on battery, keeping jobs going with the lid closed, and choosing a low-battery cutoff](assets/screenshots/settings.png)

If you only want Ember to keep your Mac awake while it’s plugged in, turn off **使用电池时也保持唤醒**. On battery power, Ember lets the Mac sleep when the charge drops below your cutoff (20% by default). This also applies to manual modes. If macOS reports serious thermal pressure while the lid is closed on battery, Ember releases its hold until you open the lid or connect power.

When the last reason to stay awake ends, Ember verifies that its lid protection was released. If the MacBook is still on battery with the lid closed and no external display connected, Ember requests system sleep once.

## Updating and quitting

- To update, right-click the icon, choose **退出菜单栏** and replace Ember in Applications. Open the new copy and authorize the backend update if prompted. Your preferences carry over.
- To pause protection, choose **允许休眠** (Allow sleep). Quitting the menu bar app leaves the background service running.
- To remove the background service, open Settings and choose **后台服务 → 移除后台服务…** at the bottom left.

## From the terminal

```bash
ember status --live   # See which tools are active and whether Ember is keeping the Mac awake
ember on --for 1h     # Stay awake for one hour
ember auto            # Return to Automatic
ember doctor          # Check the background service and power settings
ember integrate status            # See which tools are configured
ember integrate codex              # Set up Codex, qoder or antigravity
ember integrate codex --remove     # Remove the Codex integration
```

Custom detection rules live in `~/Library/Application Support/ember/config.toml`. To build your own DMG, install Rust and Xcode 26 or later and run `./scripts/build-dmg.sh`. The image is written to `dist/`.

## License

Personal and internal business use are permitted. See the [FSL-1.1-ALv2 license](LICENSE) for redistribution and other uses. Each version becomes available under Apache 2.0 two years after publication.

Crafted by usong
