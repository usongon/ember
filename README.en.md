# ember

Keep your Mac awake while AI agents work — lid closed, on battery, no interruptions. The moment a task finishes, normal sleep resumes to save power. **Built-in support for mainstream agents, zero config.**

[中文](README.md) · [Latest release](https://github.com/usongon/ember/releases/latest)

## Features

- **Works out of the box** — built-in detection for Claude Code, Codex, Qoder, Antigravity, QwenWork, WorkBuddy and more. Install and it just works, no paths to fill in.
- **Lid closed, unplugged, uninterrupted** — close the lid or pull the power, agents keep running. Overnight tasks don't break.
- **Sleeps when idle** — releases the moment work ends, so your Mac sleeps normally and doesn't drain battery.
- **Low-battery auto-release** — below threshold (default 20%) it restores sleep and notifies you, protecting the battery from running dry.
- **Menu bar at a glance** — EmberBar shows status, which agent is working, and battery; manual hold/release in one click.
- **Light and efficient** — built on native macOS capabilities, a few MB resident, very low day-to-day overhead.
- **Extensible** — add a custom agent with one rule; lease/hooks for precise claims; built-in presets can be disabled individually.

## Built-in agents

| Agent | Form | Detection |
|---|---|---|
| Claude Code | CLI | transcript freshness |
| Codex | CLI | transcript freshness |
| Qoder | desktop + CLI | transcript freshness |
| Antigravity | desktop + CLI (experimental) | transcript freshness |
| QwenWork | desktop | activity-log freshness |
| WorkBuddy (Tencent CodeBuddy) | CLI | transcript freshness |

> How it works: agents continuously write session transcripts while working; ember watches their freshness — confirming work even through zero-CPU network waits. Add more agents via custom rules or leases below.

## Install

Download `ember-0.0.1-beta.dmg` from [Releases](https://github.com/usongon/ember/releases), open it, then:

```bash
cd /Volumes/ember*/
sudo ./install.sh
```

One admin authorization (required for lid-close protection); the daemon auto-starts at login. Menu bar shell: drag `EmberBar.app` to `/Applications`.

The package is unsigned; if macOS reports "damaged" on first open, run once:

```bash
xattr -cr /Applications/EmberBar.app
```

## Configuration

**Zero config by default** — built-in presets cover mainstream agents. To adjust, edit `~/Library/Application Support/ember/config.toml` (applies automatically):

```toml
grace_secs = 60               # grace after work stops; explicit end sleeps immediately
battery_threshold = 20        # low-battery release threshold %
disabled_presets = ["workbuddy"]   # disable individual built-in presets

# Custom agent: add a transcript rule
[[file_rules]]
glob = "~/.myagent/sessions/**/*.jsonl"
freshness_window_secs = 180

# Or a process rule (builds/downloads — "running means working")
[[process_rules]]
match = "ffmpeg"
mode = "presence"
```

**Precise integration (lease/hooks)**: let the agent claim its state explicitly, more accurate than file watching. For Qoder, in hooks:

```bash
ember lease acquire --tool qoder --id <session-id> --ttl 300   # start/renew
ember lease release --id <session-id>                          # end
```

## CLI

```bash
ember status            # status, which agent is working, battery
ember presets           # built-in presets and toggles
ember on | off | auto   # manual hold / release / auto
ember doctor            # diagnostics
```

## Build from source

```bash
git clone https://github.com/usongon/ember.git
cd ember
./scripts/install.sh        # requires Rust (2024 edition) + Xcode Command Line Tools
```

## License

[FSL-1.1-ALv2](LICENSE) — free for personal use, internal commercial use, education and research; competing products/services require authorization. Each version converts to Apache 2.0 two years after release.

Crafted by usong