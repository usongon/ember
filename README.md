# Ember — keep your Mac awake while AI coding agents work

[![License: MITNC-1.0](https://img.shields.io/badge/License-MITNC--1.0-red.svg)](LICENSE)

Ember is a macOS menu bar app for long-running Claude Code and OpenAI Codex tasks. Start a job and step away. Ember detects activity from your coding tools, keeps your Mac awake while they work, and releases its hold when the work ends. On a MacBook, you can also let a job continue with the lid closed.

**[Download Ember for Apple silicon](https://github.com/usongon/ember/releases/download/v0.0.5.beta/Ember-0.0.5.beta.dmg)** · macOS 13 or later · [Release notes](https://github.com/usongon/ember/releases/tag/v0.0.5.beta) · [简体中文](README.zh-CN.md)

![Ember’s menu bar panel showing an active Codex session and permission to close the lid](assets/screenshots/menu-en.png)

## Get started

Ember’s menus and settings follow your macOS language preference. To choose English or Simplified Chinese just for Ember, open **System Settings → General → Language & Region → Applications**, add Ember, and reopen the app.

1. Open the DMG, drag **Ember** into **Applications**, and launch it from there.
2. Click the menu bar icon and choose **Enable background service…**. macOS asks for administrator permission to install the helper that manages sleep.
3. Leave **Automatic** selected and start a task. Click the icon to see which tools are active.
4. To show the icon after you sign in, enable **Settings → Open Ember at login**. The background service starts independently.

This beta hasn’t been notarized by Apple. If macOS says it could not verify Ember and you trust the copy you downloaded from this project’s release page, click **Done**, then go to **System Settings → Privacy & Security → Open Anyway**. [Apple’s instructions](https://support.apple.com/en-us/102445)

## Supported coding tools

Ember detects activity from **Claude Code, OpenAI Codex, Qoder, QwenWork, WorkBuddy CLI**, and the **Antigravity** desktop app, CLI, and IDE. Choose which tools to watch in **Settings → Automatically detected tools**.

Ember watches local session logs. In Antigravity, Claude Code, Qoder and WorkBuddy CLI, background commands can keep writing output after the main conversation falls quiet. Ember counts fresh output when it can match the task to the conversation that launched it.

In Qoder, the main conversation can finish a reply while a subagent or a background Bash command keeps working. Ember groups their activity under one conversation. For a silent Bash command, Ember can also verify the process recorded by Qoder. With the lid closed on battery, a silent process gets only the configured progress window.

For Codex, Ember follows conversation and worker logs, including older chats resumed in the desktop app. When an ordinary tool call is waiting for a result without a hook, Ember can keep the Mac awake for up to 10 minutes from the start of the call. On battery with the lid closed, the normal activity limits apply to these calls.

Ember can also recognize a quiet wait with a deadline. This covers Codex `clock.sleep`, one-time Antigravity `schedule` timers, and Qoder `Monitor` tasks with a timeout. A Monitor can continue after Qoder finishes its reply. Recurring schedules and persistent monitors get no extra time.

These waits count as progress even on battery with the lid closed. Ember allows 30 seconds for the result to arrive, with a total limit of one hour per wait. A completion or cancellation ends the extra protection early. Low-battery and thermal protection still apply.

For QwenWork, Ember watches the local SDK log. If a task stays silent, a job you control can send its own heartbeat with `ember lease`, or you can choose **Stay awake for one hour** in the menu.

### Connect task events for Codex, Qoder, or Antigravity

For these three tools, Ember can also receive task start and finish events. In Settings, expand **Notify Ember when tasks start and finish** and click **Connect** beside the tool. This adds Ember’s command to the tool’s user configuration. A session reported by both a hook and a log counts once.

- **Codex** — Review the five Ember commands in **Settings → Hooks** or `/hooks`. If you previously used shared hooks, **Update** moves them to a local plugin. Codex may ask you to approve the new source once. Reordering shared hooks then leaves the plugin’s approvals intact. Older CLIs can still use shared hooks.

  Ember checks saved approvals while the integration settings are open. **Refresh status** only reads the configuration. If the two apps disagree, check that both use the same Codex profile. Codex decides which hooks can run.
- **Qoder** — Restart the IDE to load the changes. In the CLI, run `/hooks` from a trusted working directory to check.
- **Antigravity** — Open **Customizations → Installed** and check that Ember is enabled.

Choose **Disconnect** to remove the integration. If Codex plugin files are missing, you can choose **Repair** or **Disconnect**. If a tool stops sending events, its last event expires after 15 minutes by default. Turning off a tool under **Automatically detected tools** disables its built-in log rules and makes Ember ignore its official task events. Custom rules and leases still work. Run `ember doctor` to see whether a configured integration is being ignored.

## Keep a MacBook running with the lid closed

Right-click the Ember icon, choose **Settings**, enable **Keep running with the lid closed**, and save. Close the lid once the menu shows **Your Mac can run with the lid closed**.

![MacBook settings for closed-lid use, battery power, and the low-battery cutoff](assets/screenshots/settings-en.png)

- **On battery power**, Ember lets the Mac sleep below the configured charge level (20% by default), including in manual modes. Low-battery protection also applies when a dock is connected but the battery continues to discharge. Turn off **Stay awake on battery** to limit protection to times when your Mac is plugged in.
- **With the lid closed on battery**, Automatic looks for session progress or a renewed keep-awake request within the last five minutes, or activity that meets a configured CPU threshold. Once those signals stop, the grace period is at most one minute. For a long, quiet job, choose **Stay awake for one hour** or **Stay awake continuously**.
- **When the last job or manual hold ends**, Ember checks that it has released its closed-lid protection. If the MacBook is still on battery with the lid closed and no external display attached, Ember requests sleep. If macOS reports serious thermal pressure while the lid is closed on battery, Ember releases its hold until you open the lid or plug in.

To allow ten minutes between progress signals on closed-lid battery power, run `ember config set --json '{"closed_battery_stall_secs":600}'`. The default is 300 seconds. Setting it to 0 removes this additional cutoff. Individual log freshness limits, hook and lease expiry, and battery and thermal protection still apply.

## Update or turn off Ember

- To update, right-click the icon, choose **Quit Menu Bar**, then replace Ember in Applications. Launch the new copy and authorize the background service update if prompted. Your preferences carry over.
- To let your Mac sleep, choose **Allow sleep**. Quitting the menu bar app leaves the background service running.
- To remove the background service, open Settings and choose **Background service → Remove background service**. This also turns off **Open Ember at login**.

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

Custom detection rules live in `~/Library/Application Support/ember/config.toml`. To build the [published beta](https://github.com/usongon/ember/tree/v0.0.5.beta) from source, check out its tag and run `./scripts/build-dmg.sh` on a Mac with Rust and Xcode 26 or later. The DMG is written to `dist/`.

## License

This version of the source code is licensed under the [MIT + NO CLAUDE License (MITNC-1.0)](LICENSE). Section 2 excludes Anthropic and the related parties defined there. Independent third parties may use the software, including commercially, subject to the license terms. Third-party components retain their own licenses, and previously released versions remain under their original license terms.

Crafted by usong
