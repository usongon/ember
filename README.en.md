# ember

Agent-aware macOS sleep-prevention daemon. Stays awake while battery is sufficient and work (AI agents / builds / downloads) is running; sleeps normally when idle. Works on battery and with the lid closed.

[中文](README.md) · [Latest release](https://github.com/usongon/ember/releases/latest)

## Features

- **Three pluggable evidence sources** (OR aggregation):
  - `lease` — explicit claim by the task (most precise). Agents hold a lease via hooks/CLI, heartbeat to renew, auto-expire on crash (TTL).
  - `file` — transcript/log freshness (mtime window). Proves work even through zero-CPU network waits.
  - `process` — presence / subtree-CPU threshold rules (TOML, general fallback).
- **Two-layer sleep prevention**: idle sleep via `caffeinate -i -w` (auto-released on crash); lid-close sleep via a root helper managing `pmset disablesleep` (connection-liveness watchdog, reverts when the daemon exits).
- **Battery guard**: on battery below threshold (default 20%) releases everything, restores sleep and notifies; hysteresis, never triggers on AC.
- **IDE guard**: process evidence for IDE-embedded agents (Qoder/Cursor/Code…) is misleading; rejected at config load with guidance to lease/file.
- **Menu bar shell** (optional): EmberBar shows status/evidence/battery, manual On/Off/Auto.
- **Crash safety**: lease TTL, helper revert-on-disconnect, startup zero, reboot-stickiness protection, atomic-write orphan sweep.

## Install

### Download and run (recommended)

Download `ember-0.0.1-beta.dmg` from [Releases](https://github.com/usongon/ember/releases), open it, then:

```bash
cd /Volumes/ember*/
sudo ./install.sh
```

One admin authorization installs the root helper (required for lid-close protection); the user-level daemon auto-starts at login. Menu bar shell: drag `EmberBar.app` to `/Applications`.

The package is unsigned; if macOS reports "damaged" on first open, run once:

```bash
xattr -cr /Applications/EmberBar.app
```

### Build from source

```bash
git clone https://github.com/usongon/ember.git
cd ember
./scripts/install.sh
```

Requires Rust (2024 edition), macOS 13+, Xcode Command Line Tools (menu bar shell).

## Configuration

`~/Library/Application Support/ember/config.toml` (hot-reloaded on change):

```toml
tick_secs = 2
grace_secs = 60               # silence grace; explicit release skips grace
battery_threshold = 20
battery_hysteresis = 5

[[process_rules]]
match = "ffmpeg"
mode = "presence"             # presence | cpu

[[process_rules]]
match = "cargo"
mode = "cpu"
threshold_percent = 5.0

[[file_rules]]
glob = "~/.claude/projects/**/*.jsonl"
freshness_window_secs = 120
```

> Process rules for IDE hosts (Qoder/Cursor/Code/Antigravity/Windsurf/Trae/Zed) are rejected at load — use lease or file sources.

## Qoder integration (hooks → lease)

```bash
# work start / each tool call (idempotent renew)
ember lease acquire --tool qoder --id <session-id> --ttl 300 --task "current task"
# work end
ember lease release --id <session-id>
```

`acquire` writes the lease file + rings an immediate doorbell; a momentarily unavailable daemon never blocks the hook. Other agents (Claude Code/Codex) work the same way, or use a file source on their transcripts.

## CLI

```bash
ember status [--json]
ember on | off | auto
ember lease acquire|heartbeat|release|list
ember doctor
```

## How it works

- `emberd` (user-level, no root) evaluates the three sources each tick → pure-function decision → manages the caffeinate assertion + tells the root helper over a socket to toggle `pmset disablesleep`.
- Single unix socket hub: instant CLI request/response; the helper connects as a root client, connection liveness is the mutual watchdog.
- Files only at two boundaries: `leases/` (foreign-writer, TTL crash safety) + `state.json` (edge-triggered snapshot, zero writes when idle).
- Platform tools instead of FFI: caffeinate(8)/pmset(1)/ps(1); zero IOKit/sysctl bindings.

## Known limitations

- Lid-close/battery behavior needs verification on a MacBook (dev machine is a Mac mini, no lid/battery).
- `process` source `%cpu` is ps's decaying average (up to 1 minute), not instantaneous; use lease for second-level decisions.
- Brief caffeinate assertion gap during daemon restart (safe direction: toward sleep).

## License

[FSL-1.1-ALv2](LICENSE) — free for personal use, internal commercial use, education and research; competing products/services require authorization. Each version converts to Apache 2.0 two years after release.

Crafted by usong