# ember

**Agents work overnight. Your Mac wakes and sleeps when it should.**

You kick off a long AI task, close the lid, go do something else — and come back to a sleeping Mac with the task dead halfway. ember fixes that: while an agent is working, closing the lid or pulling the power won't put it to sleep. The moment the work ends, it lets go so your Mac sleeps normally instead of draining battery.

[中文](README.md) · [Latest release](https://github.com/usongon/ember/releases/latest)

## Install and go

No setup. Claude Code, Codex, Qoder, QwenWork, Antigravity, WorkBuddy — ember recognizes these mainstream agents out of the box and watches whether they're working.

- **Lid closed, unplugged, still running** — close the lid, pull the power, the task keeps going. Hand off overnight work and forget about it.
- **Sleeps when done** — releases the moment work stops, so your Mac isn't awake for no reason burning battery.
- **Backs off when battery runs low** — below 20% it lets the Mac sleep and gives you a heads-up, never runs the battery dry.
- **One glance at the menu bar** — who's working, how much battery is left, whether to take over manually. All right there.

## Install

Download [ember-0.0.1-beta.dmg](https://github.com/usongon/ember/releases), open it, run one line:

```bash
cd /Volumes/ember*/ && sudo ./install.sh
```

Type your password once (needed for lid-close protection), and it auto-starts from then on. Want the menu bar icon? Drag EmberBar.app into Applications.

> The package is unsigned. If macOS says "damaged" on first open, just run `xattr -cr /Applications/EmberBar.app`.

## Tweak if you want

It works fine without touching anything. The config lives at `~/Library/Application Support/ember/config.toml` and applies as soon as you save — how long idle counts as stopped, how low battery gets before it backs off, which agents to ignore, adding a tool that isn't built in. It's all in there.

The CLI is handy too: `ember status` to see what's going on, `ember on` / `ember off` to take over, `ember presets` to see what's built in.

Build it yourself: `git clone`, then `./scripts/install.sh` (needs Rust and Xcode command line tools).

## License

[FSL-1.1-ALv2](LICENSE): free for personal, internal company, teaching and research use; building a competing product needs a license. Every version turns into Apache 2.0 two years after release.

Crafted by usong