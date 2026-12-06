# ember

Keep your Mac awake while AI agents work, and let it sleep normally once tasks finish. Closing the lid or unplugging won't interrupt a running task. Mainstream agents are recognized automatically after install — no configuration needed.

[中文](README.md) · [Latest release](https://github.com/usongon/ember/releases/latest)

## Features

- **Built-in recognition, zero setup** — supports Claude Code, Codex, Qoder, QwenWork, Antigravity, WorkBuddy and other mainstream agents. Works right after install, no paths to fill in.
- **Uninterrupted with lid closed or unplugged** — close the lid or pull the power and running tasks keep going. Ideal for overnight jobs.
- **Sleeps when finished** — restores system sleep once work stops, avoiding idle battery drain.
- **Low-battery protection** — releases automatically and notifies you below the threshold (default 20%), preventing battery depletion.
- **Menu bar status** — EmberBar shows live status, the active agent, and battery level, with manual hold / release.
- **Extensible** — add custom tools via the config file, or disable individual built-in entries.

## Install

Download `ember-0.0.1-beta.dmg` from [Releases](https://github.com/usongon/ember/releases), open it, and **drag EmberBar.app into Applications**.

Open EmberBar, click **"Install ember…"** in the menu, and enter your admin password once (required for lid-close protection). It installs, auto-starts from then on, and lives in the menu bar. No terminal needed.

> The package is unsigned. If macOS says "damaged" or "unverified developer" on first open: right-click EmberBar → Open, then confirm. If that still fails, run `xattr -cr /Applications/EmberBar.app` once in Terminal.

## Configuration

No configuration is required by default. To adjust, edit `~/Library/Application Support/ember/config.toml` — changes apply on save. Idle timeout, low-battery threshold, built-in toggles, and custom tool rules are all there.

Common commands:

```bash
ember status     # view status
ember on | off   # manual hold / release
ember presets    # list built-in agents
ember doctor     # diagnostics
```

Build from source: `git clone`, then `./scripts/install.sh` (requires Rust and Xcode command line tools).

## License

[FSL-1.1-ALv2](LICENSE) — free for personal use, internal commercial use, education and research; competing products or services require a license. Each version converts to Apache 2.0 two years after release.

Crafted by usong