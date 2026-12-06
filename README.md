# ember

**agent 通宵干活，Mac 该醒醒、该睡睡。**

让 AI 跑个长任务，合上盖子去忙别的——回头一看 Mac 睡了，任务断在半路。这事儿 ember 管：agent 还在干，合盖、拔电源都不休眠；活一干完，立马放手让 Mac 正常睡，不白耗电。

[English](README.en.md) · [下载最新版](https://github.com/usongon/ember/releases/latest)

## 装上就用

不用配置。Claude Code、Codex、Qoder、千问办公、Antigravity、WorkBuddy 这些主流 agent，ember 装好就认得，自动盯着它们干没干活。

- **合盖断电不断活** — 盖上盖子、拔掉电源，任务接着跑，通宵的活儿放心交出去。
- **干完就睡** — 任务一停马上恢复休眠，不让 Mac 傻醒着费电。
- **快没电自动收手** — 低于 20% 就放手让 Mac 睡，顺便提醒你一声，不会把电池跑干。
- **菜单栏瞄一眼** — 谁在干活、电量多少、要不要手动接管，清清楚楚。

## 安装

下载 [ember-0.0.1-beta.dmg](https://github.com/usongon/ember/releases)，打开，终端跑一句：

```bash
cd /Volumes/ember*/ && sudo ./install.sh
```

输一次密码就好（合盖保护要用），之后开机自启。想要菜单栏小图标，把 EmberBar.app 拖进「应用程序」。

> 安装包没签名，第一次打开若提示「已损坏」，跑一下 `xattr -cr /Applications/EmberBar.app` 即可。

## 想调就调

不调也完全能用。配置文件在 `~/Library/Application Support/ember/config.toml`，改完自动生效——闲多久才算停、电量低到多少放手、不想盯哪个 agent、自己加个没内置的工具，都在里头。

命令行随手可用：`ember status` 看状态，`ember on` / `ember off` 手动接管，`ember presets` 看内置了哪些。

想自己编译：`git clone` 后跑 `./scripts/install.sh`（要 Rust 和 Xcode 命令行工具）。

## 许可

[FSL-1.1-ALv2](LICENSE)：个人、公司内部、教学科研随便用；拿去做竞品要授权。每个版本发布两年后自动转 Apache 2.0。

Crafted by usong