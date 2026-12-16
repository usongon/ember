//! Codex owns plugin registration, cache updates and hook trust. Ember owns
//! only the local marketplace for this profile and its previous shared groups.
use super::{Profile, UserConfig};
use crate::integrations::{Action, CODEX, handler, plugin::configure_files, read_status_file};
use crate::ui_language;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env, fs, io,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub(super) const ID: &str = "ember@ember-local";
pub(super) const HOOK_SOURCE: &str = "ember@ember-local:hooks/hooks.json";
const MARKET: &str = "ember-local";
const MARKET_MANIFEST: &str = ".agents/plugins/marketplace.json";
const MANIFEST: &str = ".codex-plugin/plugin.json";
const HOOKS: &str = "hooks/hooks.json";
const VERSION: &str = "1.0.0";

fn definitions() -> [(&'static str, Value); 3] {
    let mut hooks = json!({});
    for &event in CODEX {
        hooks[event] = json!([{"hooks":[handler("codex", event)]}]);
    }
    [
        ("plugins/ember/hooks/hooks.json", json!({"hooks":hooks})),
        (
            "plugins/ember/.codex-plugin/plugin.json",
            json!({
                "name":"ember", "version":VERSION,
                "description":"Keep your Mac awake during active local Codex sessions.",
                "hooks":"./hooks/hooks.json", "interface":{"displayName":"Ember"}
            }),
        ),
        (
            MARKET_MANIFEST,
            json!({
                "name":MARKET, "interface":{"displayName":"Ember Local"},
                "plugins":[{"name":"ember", "source":{"source":"local","path":"./plugins/ember"},
                    "policy":{"installation":"AVAILABLE","authentication":"ON_INSTALL"},
                    "category":"Developer Tools"}]
            }),
        ),
    ]
}

// The native content hash covers the entire plugin tree, including extra files.
// Check both the package we will ask Codex to copy and its active cache.
fn matches_package(root: &Path) -> bool {
    for (dir, count) in [
        (root.to_owned(), 2),
        (root.join("hooks"), 1),
        (root.join(".codex-plugin"), 1),
    ] {
        if dir.is_symlink()
            || !fs::read_dir(dir).is_ok_and(|entries| entries.take(count + 1).count() == count)
        {
            return false;
        }
    }
    let [(_, hooks), (_, manifest), _] = definitions();
    [(HOOKS, hooks), (MANIFEST, manifest)]
        .into_iter()
        .all(|(name, expected)| {
            let path = root.join(name);
            !path.is_symlink()
                && read_status_file(&path)
                    .ok()
                    .flatten()
                    .is_some_and(|text| text == serde_json::to_string_pretty(&expected).unwrap() + "\n")
        })
}

fn codex_cli() -> Option<PathBuf> {
    let path = env::var_os("PATH").unwrap_or_default();
    let bundled = [
        "/opt/homebrew/bin/codex",
        "/usr/local/bin/codex",
        "/Applications/Codex.app/Contents/Resources/codex",
        "/Applications/ChatGPT.app/Contents/Resources/codex-cli/CodexCLI.app/Contents/MacOS/codex",
    ];
    env::split_paths(&path)
        .filter(|p| p.is_absolute())
        .map(|p| p.join("codex"))
        .chain(bundled.map(PathBuf::from))
        .find(|p| {
            p.metadata()
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
}

pub(super) struct Cli {
    program: PathBuf,
    root: PathBuf,
}

impl Cli {
    pub fn find(root: &Path) -> Option<Self> {
        let cli = Self {
            program: codex_cli()?,
            root: root.canonicalize().ok()?,
        };
        cli.run(&["--help"]).ok().map(|_| cli)
    }

    fn run(&self, args: &[&str]) -> io::Result<()> {
        // A GUI launch can find a Homebrew codex by absolute path while its
        // /usr/bin/env node interpreter is missing from the inherited PATH.
        let path = env::var_os("PATH").unwrap_or_default();
        let search = env::split_paths(&path).chain(self.program.parent().map(Path::to_owned));
        let ok = Command::new(&self.program)
            .current_dir(&self.root)
            .env("CODEX_HOME", &self.root)
            .env("PATH", env::join_paths(search).unwrap_or(path))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .arg("plugin")
            .args(args)
            .status()?
            .success();
        if !ok {
            let op = args.join(" ");
            return Err(io::Error::other(ui_language::message!(
                "Codex could not run ‘plugin {op}’. Check your Codex configuration and try again.",
                "Codex 无法执行「plugin {op}」。请检查 Codex 配置后重试。"
            )));
        }
        Ok(())
    }
}

impl Profile {
    // Codex keys its legacy plugin baseline by the length-prefixed user config
    // path and plugin ID (codex-rs/hooks/src/engine/plugin_trust.rs).
    pub(super) fn trust_path(&self) -> PathBuf {
        let root = self.source_root();
        let config = root.join("config.toml");
        let mut hash = Sha256::new();
        for part in [config.as_os_str().as_encoded_bytes(), ID.as_bytes()] {
            hash.update((part.len() as u64).to_le_bytes());
            hash.update(part);
        }
        root.join(".hook-trust").join(format!("{:x}", hash.finalize()))
    }

    pub(super) fn market(&self) -> PathBuf {
        self.root.join("ember-marketplace")
    }

    pub(super) fn market_manifest(&self) -> PathBuf {
        self.market().join(MARKET_MANIFEST)
    }

    pub(super) fn cache(&self) -> PathBuf {
        self.root
            .join("plugins/cache")
            .join(MARKET)
            .join("ember")
            .join(VERSION)
    }

    pub(super) fn manifest(&self) -> PathBuf {
        self.cache().join(MANIFEST)
    }

    pub(super) fn plugin_hooks(&self) -> PathBuf {
        self.cache().join(HOOKS)
    }

    // Never take over an identically named marketplace belonging to another source.
    pub(super) fn owns_market(&self, config: &UserConfig) -> bool {
        let Some(entry) = config.marketplaces.get(MARKET) else {
            // Codex allows removing a marketplace independently of its plugin.
            return !config.plugins.contains_key(ID)
                || (self.market_manifest().is_file() && self.cached_plugin_matches());
        };
        entry.get("source_type").and_then(|v| v.as_str()) == Some("local")
            && entry
                .get("source")
                .and_then(|v| v.as_str())
                .is_some_and(|source| {
                    Path::new(source) == self.market()
                        || self.market().canonicalize().is_ok_and(|p| p == Path::new(source))
                })
    }

    pub(super) fn cached_plugin_matches(&self) -> bool {
        matches_package(&self.cache())
    }

    pub(super) fn uninstall(&self) -> io::Result<bool> {
        let config = self
            .read_config()
            .ok_or_else(|| io::Error::other(super::config_unreadable()))?;
        if !self.owns_market(&config) {
            return Err(io::Error::other(super::foreign_market()));
        }
        let plugin = config.plugins.contains_key(ID);
        let market = config.marketplaces.contains_key(MARKET);
        if !plugin && !market && !self.market_manifest().is_file() {
            return Ok(false);
        }
        let files = definitions();
        configure_files(&self.market(), Action::Status, &files)?;
        if plugin || market {
            let cli = Cli::find(&self.root).ok_or_else(super::plugin_cli_required)?;
            if plugin {
                cli.run(&["remove", ID])?;
            }
            if market {
                cli.run(&["marketplace", "remove", MARKET])?;
            }
        }
        configure_files(&self.market(), Action::Remove, &files)?;
        Ok(true)
    }

    pub(super) fn install(&self, cli: &Cli, before: &UserConfig, migrate: bool) -> io::Result<()> {
        let market = self.market();
        let files = definitions();
        let new_source = !market.exists();
        configure_files(&market, Action::Install, &files)?;
        let install = || {
            if !matches_package(&market.join("plugins/ember")) {
                return Err(io::Error::other(ui_language::text(
                    "The local Ember plugin contains unexpected files or edits. Check its contents before installing.",
                    "本地 Ember 插件中存在额外文件或改动，请检查后再安装。",
                )));
            }
            let absolute = market.canonicalize()?;
            let path = absolute
                .to_str()
                .ok_or_else(|| io::Error::other("Invalid marketplace path"))?;
            cli.run(&["marketplace", "add", path])?;
            cli.run(&["add", ID])?;
            let cfg = self.read_config();
            if !cfg.is_some_and(|c| self.owns_market(&c) && c.plugin_enabled() == Some(true))
                || !self.cached_plugin_matches()
            {
                return Err(io::Error::other(ui_language::text(
                    "Codex did not install the expected Ember plugin. Check Plugins in Codex.",
                    "Codex 未安装预期的 Ember 插件，请检查 Codex 的插件设置。",
                )));
            }
            if migrate {
                self.legacy(Action::Remove)?;
            }
            Ok(())
        };
        if let Err(error) = install() {
            // Only undo registrations created by this attempt. The original
            // shared hooks remain intact until the new installation is verified.
            if let Some(after) = self.read_config().filter(|c| self.owns_market(c)) {
                if !before.plugins.contains_key(ID) && after.plugins.contains_key(ID) {
                    cli.run(&["remove", ID])?;
                }
                if !before.marketplaces.contains_key(MARKET) && after.marketplaces.contains_key(MARKET) {
                    cli.run(&["marketplace", "remove", MARKET])?;
                }
                if new_source {
                    configure_files(&market, Action::Remove, &files)?;
                }
            }
            return Err(error);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::integrations::CodexWarning;
    use std::{
        fs,
        time::{Duration, Instant},
    };

    #[test]
    fn plugin_only_warnings_follow_approval_and_cache_revisions() {
        let home = env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let profile = Profile::new(&home, None);
        let cache = profile.cache();
        fs::create_dir_all(cache.parent().unwrap()).unwrap();
        let [(.., hooks), (.., manifest), _] = definitions();
        configure_files(&cache, Action::Install, &[(HOOKS, hooks), (MANIFEST, manifest)]).unwrap();
        let path = profile.root.join("config.toml");
        let mut text = format!(
            "[marketplaces.ember-local]\nsource_type='local'\nsource='{}'\n[plugins.'ember@ember-local']\nenabled=true\n",
            profile.market().display()
        );
        fs::write(&path, &text).unwrap();
        let now = Instant::now();
        let mut cache = CodexWarning::default();
        let mut check = |sec| cache.refresh_at(&home, None, now + Duration::from_secs(sec));
        assert!(check(0).unwrap().starts_with("[codex-hooks]"));
        let content = "sha256:ed7ced156ee9d5211f78c33afa105e39ebe51d617abdc2990ec877e7f74d54aa";
        text.push_str(include_str!("../../../tests/fixtures/codex-approvals.toml"));
        fs::write(&path, &text).unwrap();
        assert!(
            check(2).is_none(),
            "a new approval must clear the menu warning on the next tick"
        );
        let legacy = text.replace(&format!("trusted_content_hash = \"{content}\""), "");
        let baseline = profile.trust_path();
        fs::write(&path, &legacy).unwrap();
        assert!(check(4).is_some());
        assert!(!baseline.exists(), "only Codex may create a trust baseline");
        fs::create_dir_all(baseline.parent().unwrap()).unwrap();
        fs::write(&baseline, content).unwrap();
        assert!(
            check(6).is_none(),
            "Codex accepts a matching legacy content baseline"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), legacy);
        fs::write(&baseline, "sha256:changed").unwrap();
        assert!(check(8).is_some());
        fs::write(&path, &text).unwrap();
        assert!(
            check(10).is_none(),
            "explicit approvals take precedence over the old baseline"
        );
        fs::write(&baseline, content).unwrap();
        let hooks = profile.root.join("hooks.json");
        fs::write(
            &hooks,
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"true"}]}]}}"#,
        )
        .unwrap();
        assert!(check(120).is_none());
        fs::remove_file(hooks).unwrap();
        fs::write(&path, text.replacen(content, "sha256:different", 1)).unwrap();
        assert!(check(180).unwrap().contains("PostToolUse"));
        fs::write(&path, &text).unwrap();
        assert!(check(240).is_none());
        let cached = profile.plugin_hooks();
        let original = fs::read(&cached).unwrap();
        fs::write(&cached, "{}").unwrap();
        assert!(check(300).is_some());
        fs::write(&cached, original).unwrap();
        assert!(check(360).is_none());
        let extra = profile.cache().join("notes");
        fs::write(&extra, "unexpected content").unwrap();
        assert!(check(420).is_some());
        fs::remove_file(&extra).unwrap();
        assert!(check(480).is_none());
        let extra = profile.cache().join("hooks/notes");
        fs::write(&extra, "also changes plugin trust").unwrap();
        assert!(check(540).is_some());
        assert_eq!(fs::read_to_string(path).unwrap(), text);
        // Codex can unregister Ember without deleting its local marketplace.
        // A broken, unrelated global hooks file must not revive its warning.
        fs::create_dir_all(profile.market_manifest().parent().unwrap()).unwrap();
        fs::write(profile.market_manifest(), "{}").unwrap();
        fs::write(profile.root.join("config.toml"), "").unwrap();
        fs::write(profile.root.join("hooks.json"), "{broken").unwrap();
        assert!(check(600).is_none());
        assert_eq!(profile.hooks_path(), profile.root.join("hooks.json"));
        fs::remove_dir_all(&home).unwrap();
    }
}
