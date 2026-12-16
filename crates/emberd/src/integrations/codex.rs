//! Inspect saved user approvals for Ember's exact hooks. Codex owns the trust decision.
//! Project, profile and managed policy can affect which hooks run in a particular session.
mod plugin;

use super::{Action, CODEX, MARKER, Registration, Status, env_dir, lock_directory, read_status_file, shared};
use crate::ui_language;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs, io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub const CODEX_WARNING_PREFIX: &str = "[codex-hooks]";

// Read-only reference values from Codex hooks/list for the exact unmodified groups
// matched by shared::configure. Confirmed on 0.173.0-alpha.4.1 and 0.174.0-alpha.17.
// An unfamiliar hash calls for review inside Codex, including on newer versions.
fn reference(event: &str) -> Option<(&'static str, &'static str)> {
    Some(match event {
        "UserPromptSubmit" => (
            "user_prompt_submit",
            "sha256:effc4e4c16d1b7b9b71d44fc69281fd81d4d71ab3e44fadf222de81fd4b84366",
        ),
        "PostToolUse" => (
            "post_tool_use",
            "sha256:5ffb1640dacf8a644f907913d0024aec4b5a3f174b0daba97bf8ec1758ce4026",
        ),
        "Stop" => (
            "stop",
            "sha256:aa6e0aabe4e3f83a9c86bc57539dafc5f2d4b435e1dba4c1229866c569291d3b",
        ),
        "Interrupt" => (
            "interrupt",
            "sha256:377288423dc8d9bfcd676a098d1bf84959d7ce77fdb3be9765ff84e9e9626f4a",
        ),
        "SessionEnd" => (
            "session_end",
            "sha256:a1d8897b3a6eaf14a345f47702085501a3a7c2d7dd39cf2530561237c4a035db",
        ),
        _ => return None,
    })
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct UserConfig {
    features: Features,
    hooks: Hooks,
    plugins: BTreeMap<String, toml::Value>,
    marketplaces: BTreeMap<String, toml::Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Features {
    hooks: Option<bool>,
    codex_hooks: Option<bool>,
    plugins: Option<bool>,
}

#[derive(Default, Deserialize)]
struct Hooks {
    state: Option<BTreeMap<String, toml::Value>>,
}

#[derive(Deserialize)]
struct Approval {
    enabled: Option<bool>,
    trusted_hash: Option<String>,
    trusted_content_hash: Option<String>,
}

impl UserConfig {
    fn plugin_enabled(&self) -> Option<bool> {
        // Codex enables a registered plugin unless the table opts out.
        let plugin = self.plugins.get(plugin::ID)?.as_table()?;
        plugin.get("enabled").map_or(Some(true), toml::Value::as_bool)
    }
}

pub(super) struct Profile {
    root: PathBuf,
    explicit: bool,
}

#[derive(Default)]
struct SharedHooks {
    found: usize,
    positions: Vec<(&'static str, usize)>,
}

// A marker warrants a warning, never permission to edit an unfamiliar command.
fn contains_marker(path: &Path, marker: &str) -> Option<bool> {
    read_status_file(path)
        .ok()
        .map(|file| file.is_some_and(|text| text.contains(marker)))
}

impl Profile {
    pub fn new(home: &Path, codex_home: Option<&Path>) -> Self {
        Self {
            root: codex_home.map_or_else(|| home.join(".codex"), Path::to_owned),
            explicit: codex_home.is_some(),
        }
    }

    // Codex resolves an explicit CODEX_HOME but keeps the default ~/.codex
    // and the original filenames in approval keys, even for linked dotfiles.
    fn source_root(&self) -> PathBuf {
        if self.explicit {
            self.root.canonicalize().unwrap_or_else(|_| self.root.clone())
        } else {
            self.root.clone()
        }
    }

    fn read_config(&self) -> Option<UserConfig> {
        match read_status_file(&self.root.join("config.toml")).ok()? {
            Some(text) => toml::from_str(&text).ok(),
            None => Some(UserConfig::default()),
        }
    }

    pub fn hooks_path(&self) -> PathBuf {
        if self
            .read_config()
            .is_some_and(|cfg| cfg.plugins.contains_key(plugin::ID))
        {
            self.plugin_hooks()
        } else {
            self.root.join("hooks.json")
        }
    }

    fn legacy(&self, action: Action) -> io::Result<SharedHooks> {
        let mut path = self.root.join("hooks.json");
        if action != Action::Status && path.is_symlink() {
            path = path.canonicalize()?;
        }
        let mut hooks = SharedHooks::default();
        hooks.found = shared::configure(&path, "codex", CODEX, action, |event, group| {
            hooks.positions.push((event, group))
        })?;
        Ok(hooks)
    }

    pub(super) fn configure(&self, action: Action) -> Result<Status, String> {
        if action == Action::Status {
            return self.status();
        }
        let describe = |e: io::Error| format!("{}: {e}", self.root.display());
        let Some(_lock) = lock_directory(&self.root, action).map_err(describe)? else {
            return self.status();
        };
        if action == Action::Remove {
            return self.disconnect().map_err(describe);
        }
        self.connect().map_err(describe)?;
        self.status()
    }

    fn connect(&self) -> io::Result<()> {
        let config = self
            .read_config()
            .ok_or_else(|| io::Error::other(config_unreadable()))?;
        if !self.owns_market(&config) {
            return Err(io::Error::other(foreign_market()));
        }
        // Native "plugin add" enables an existing disabled plugin. Never change
        // this preference during a retry or risk losing it during rollback.
        if config.plugins.contains_key(plugin::ID) && config.plugin_enabled() != Some(true) {
            return Err(io::Error::other(plugin_disabled()));
        }
        let shared = self.legacy(Action::Status)?;
        let Some(cli) = plugin::Cli::find(&self.root) else {
            if config.plugins.contains_key(plugin::ID) {
                return Err(plugin_cli_required());
            }
            if shared.found < CODEX.len() {
                self.legacy(Action::Install)?;
            }
            return Ok(());
        };
        if config.features.plugins == Some(false) {
            return Err(io::Error::other(ui_language::text(
                "Enable plugins in Codex config.toml before connecting Ember.",
                "请先在 Codex config.toml 中启用插件，再接入 Ember。",
            )));
        }
        self.install(&cli, &config, shared.found > 0)
    }

    fn remove_shared(&self) -> io::Result<bool> {
        let shared = self
            .legacy(Action::Status)
            .map_err(|_| io::Error::other(hooks_unreadable()))?;
        if shared.found == 0 {
            return Ok(false);
        }
        self.legacy(Action::Remove)?;
        Ok(true)
    }

    fn plugin_may_remain(&self) -> bool {
        if let Some(config) = self.read_config() {
            return config.plugins.contains_key(plugin::ID);
        }
        self.cache().exists()
            || self.market_manifest().exists()
            || contains_marker(&self.root.join("config.toml"), plugin::ID) != Some(false)
    }

    fn disconnect(&self) -> io::Result<Status> {
        // A malformed or foreign source must not block removal of the other.
        let warning = match (self.remove_shared(), self.uninstall()) {
            (Ok(_), Ok(_)) => None,
            (Err(e), Ok(true)) if contains_marker(&self.root.join("hooks.json"), MARKER) == Some(false) => {
                Some(e.to_string())
            }
            (Err(_), Ok(true)) => {
                return Err(io::Error::other(ui_language::text(
                    "Plugin removed. Check hooks.json for remaining Ember commands.",
                    "已移除插件，请检查 hooks.json 中是否还有 Ember 命令。",
                )));
            }
            (Ok(true), Err(e)) if !self.plugin_may_remain() => Some(e.to_string()),
            (Ok(true), Err(e)) => {
                let message = ui_language::text(
                    "Shared hooks removed. Check the Ember plugin in Codex config.toml.",
                    "已移除共享 Hook，请检查 Codex config.toml 中的 Ember 插件。",
                );
                return Err(io::Error::other(format!("{message} {e}")));
            }
            (Err(e), _) | (_, Err(e)) => return Err(e),
        };
        Ok(Status {
            found: 0,
            total: CODEX.len(),
            path: self.root.join("hooks.json"),
            warning,
            registration: Registration::Absent,
        })
    }

    fn status(&self) -> Result<Status, String> {
        let shared = self.legacy(Action::Status);
        let config = self.read_config();
        let conflict = match config.as_ref() {
            None => Some(config_unreadable()),
            Some(cfg) if !self.owns_market(cfg) => Some(foreign_market()),
            Some(cfg) if cfg.plugins.contains_key(plugin::ID) => {
                let duplicate = shared.as_ref().is_ok_and(|h| h.found > 0);
                let mut status = self.plugin_status(cfg, duplicate);
                if shared.is_err() {
                    status.warning = Some(hooks_unreadable().into());
                    status.registration = Registration::RemoveOnly;
                }
                return Ok(status);
            }
            Some(_) => None,
        };
        let shared = shared.map_err(|_| hooks_unreadable().to_owned())?;
        let path = self.root.join("hooks.json");
        let found = shared.found;
        let (registration, warning) = if let Some(problem) = conflict {
            let registration = if found > 0 {
                Registration::RemoveOnly
            } else {
                Registration::Unavailable
            };
            (registration, Some(problem.to_owned()))
        } else if found == 0 {
            (Registration::Absent, None)
        } else {
            let source = self.source_root().join("hooks.json");
            let warning = approval_warning(config.as_ref(), source.to_str(), &shared.positions, None, found);
            (Registration::Legacy, warning)
        };
        Ok(Status {
            found,
            total: CODEX.len(),
            path,
            warning,
            registration,
        })
    }

    fn plugin_status(&self, cfg: &UserConfig, duplicate: bool) -> Status {
        let complete = self.cached_plugin_matches();
        let (registration, warning) =
            if cfg.features.plugins == Some(false) || cfg.plugin_enabled() != Some(true) {
                (Registration::Disabled, Some(plugin_disabled().into()))
            } else if !complete {
                let message = ui_language::text(
                    "The Ember plugin is incomplete. Run ember integrate codex to reinstall it.",
                    "Ember 插件缺失或不完整，请运行 ember integrate codex 重新安装。",
                );
                (Registration::Incomplete, Some(message.into()))
            } else if duplicate {
                let message = ui_language::text(
                    "Ember is registered twice. Run ember integrate codex to finish migration.",
                    "Ember 存在重复接入，请运行 ember integrate codex 完成迁移。",
                );
                (Registration::Duplicate, Some(message.into()))
            } else {
                let positions = CODEX.iter().map(|&event| (event, 0)).collect::<Vec<_>>();
                let warning = approval_warning(
                    Some(cfg),
                    Some(plugin::HOOK_SOURCE),
                    &positions,
                    Some(self),
                    CODEX.len(),
                );
                (Registration::Connected, warning)
            };
        Status {
            found: if complete { CODEX.len() } else { 0 },
            total: CODEX.len(),
            path: self.plugin_hooks(),
            registration,
            warning,
        }
    }
}

fn plugin_disabled() -> &'static str {
    ui_language::text(
        "The Ember plugin is disabled in Codex. Enable it in Plugins.",
        "Codex 已停用 Ember 插件，请在插件设置中启用。",
    )
}

fn plugin_cli_required() -> io::Error {
    io::Error::other(ui_language::text(
        "Install or update the Codex CLI to manage the Ember plugin.",
        "请安装或更新 Codex CLI，以管理 Ember 插件。",
    ))
}

fn foreign_market() -> &'static str {
    ui_language::text(
        "The ember-local marketplace belongs to another source. Check Codex Plugins.",
        "ember-local 已由其他来源注册，请检查 Codex 的插件设置。",
    )
}

fn approval_warning(
    config: Option<&UserConfig>,
    source: Option<&str>,
    positions: &[(&str, usize)],
    plugin: Option<&Profile>,
    found: usize,
) -> Option<String> {
    let mut messages = config
        .zip(source)
        .and_then(|(cfg, key)| approval_messages(cfg, key, positions, plugin))
        .unwrap_or_else(|| vec![config_unreadable().into()]);
    if found < CODEX.len() {
        messages.insert(0, ui_language::message!("Only {found}/{} Ember hooks are configured. Run ember integrate codex to restore missing hooks.", "仅配置了 {found}/{} 个 Ember Hook。运行 ember integrate codex 可补齐缺少的条目。", CODEX.len()));
    }
    (!messages.is_empty()).then(|| messages.join(" "))
}

// The second part of currentHash returned by Codex hooks/list for the exact
// v1 package. Codex alone writes approvals. Unknown values require review.
const CONTENT_HASH: &str = "sha256:ed7ced156ee9d5211f78c33afa105e39ebe51d617abdc2990ec877e7f74d54aa";

fn config_unreadable() -> &'static str {
    ui_language::text(
        "Ember could not read the hook approval settings in Codex config.toml. Check the file and review Ember in /hooks or desktop Settings → Hooks.",
        "Ember 无法读取 Codex config.toml 中的 Hook 授信设置。请检查文件，并在 /hooks 或桌面端设置 → Hooks 中核实 Ember 的状态。",
    )
}

pub(super) fn hooks_unreadable() -> &'static str {
    ui_language::text(
        "Ember could not verify its commands in Codex hooks.json. Check the file and review the commands in /hooks or desktop Settings → Hooks.",
        "Ember 无法核实 Codex hooks.json 中的命令。请检查文件，并在 /hooks 或桌面端设置 → Hooks 中审阅命令。",
    )
}

fn approval_messages(
    config: &UserConfig,
    source: &str,
    positions: &[(&str, usize)],
    plugin: Option<&Profile>,
) -> Option<Vec<String>> {
    if config.features.hooks.or(config.features.codex_hooks) == Some(false) {
        return Some(vec![ui_language::text("Hooks are disabled in Codex config.toml. To receive Ember events, enable hooks under [features], then review Ember in /hooks or desktop Settings → Hooks.", "Codex config.toml 已关闭 Hooks。如需接收 Ember 事件，请在 [features] 中启用 hooks，再到 /hooks 或桌面端设置 → Hooks 审阅 Ember 的命令。").into()]);
    }

    let Some(records) = &config.hooks.state else {
        return Some(vec![ui_language::text("No saved Codex hook approvals found. If your version requires approval, review and trust Ember’s commands in /hooks or desktop Settings → Hooks.", "未找到 Codex 的 Hook 授信记录。如果当前版本要求授信，请在 /hooks 或桌面端设置 → Hooks 中审阅并信任 Ember 的命令。").into()]);
    };
    let mut missing = Vec::new();
    let mut disabled = Vec::new();
    let mut different = Vec::new();
    // Only older approvals without a per-hook content hash can use Codex's
    // existing baseline. Never create one or override an explicit mismatch.
    let baseline =
        std::cell::LazyCell::new(|| plugin.and_then(|p| read_status_file(&p.trust_path()).ok().flatten()));
    for &(event, group) in positions {
        let (native_event, hash) = reference(event)?;
        let key = format!("{source}:{native_event}:{group}:0");
        let Some(record) = records.get(&key) else {
            missing.push(event);
            continue;
        };
        let approval: Approval = record.clone().try_into().ok()?;
        if approval.enabled == Some(false) {
            disabled.push(event);
        } else if approval.trusted_hash.as_deref().is_none_or(str::is_empty) {
            missing.push(event);
        } else if approval.trusted_hash.as_deref() != Some(hash) {
            different.push(event);
        } else if plugin.is_some() {
            let content = approval
                .trusted_content_hash
                .as_deref()
                .or_else(|| baseline.as_deref());
            if content != Some(CONTENT_HASH) {
                different.push(event);
            }
        }
    }
    // Shared registration walks the event roster in order. Report each event only once
    // per issue even if another editor duplicated its matching groups.
    missing.dedup();
    disabled.dedup();
    different.dedup();
    let mut messages = Vec::new();
    if !disabled.is_empty() {
        messages.push(ui_language::message!(
            "Disabled Ember hooks in Codex: {}.",
            "Codex 已停用 Ember Hook：{}。",
            disabled.join(", ")
        ));
    }
    if !missing.is_empty() {
        messages.push(ui_language::message!(
            "No saved approval for these Ember hooks: {}.",
            "以下 Ember Hook 尚无对应的授信记录：{}。",
            missing.join(", ")
        ));
    }
    if !different.is_empty() {
        messages.push(ui_language::message!(
            "Ember could not verify the saved Codex approval for {}.",
            "Ember 无法核实以下 Hook 的 Codex 授信记录：{}。",
            different.join(", ")
        ));
    }
    if !different.is_empty() && missing.is_empty() && disabled.is_empty() {
        messages.push(ui_language::text(
            "Check Ember in /hooks or Settings → Hooks. If Codex shows it as trusted, no further action is needed.",
            "请在 /hooks 或设置 → Hooks 中核对。若 Codex 已显示信任，无需重复授权。",
        ).into());
    } else if !messages.is_empty() {
        messages.push(super::guidance("codex").into());
    }
    Some(messages)
}

#[derive(PartialEq, Eq)]
struct Revision {
    device: u64,
    inode: u64,
    changed: i64,
    nanos: i64,
}

fn revision(path: &Path) -> Option<Revision> {
    let meta = fs::metadata(path).ok()?;
    Some(Revision {
        device: meta.dev(),
        inode: meta.ino(),
        changed: meta.ctime(),
        nanos: meta.ctime_nsec(),
    })
}

/// Check metadata on the normal two-second tick, coalescing bursts of file events.
#[derive(Default)]
pub struct CodexWarning {
    last_check: Option<Instant>,
    files: Option<[Option<Revision>; 9]>,
    shared_registered: bool,
    warning: Option<String>,
}

impl CodexWarning {
    pub fn refresh(&mut self) -> Option<String> {
        let home = env_dir("HOME")?;
        self.refresh_at(&home, env_dir("CODEX_HOME").as_deref(), Instant::now())
    }

    pub(super) fn refresh_at(
        &mut self,
        home: &Path,
        codex_home: Option<&Path>,
        now: Instant,
    ) -> Option<String> {
        if self
            .last_check
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(1))
        {
            return self.warning.clone();
        }
        self.last_check = Some(now);
        let profile = Profile::new(home, codex_home);
        let hooks = profile.root.join("hooks.json");
        let cache = profile.cache();
        let files = [
            hooks.clone(),
            profile.root.join("config.toml"),
            profile.trust_path(),
            profile.market_manifest(),
            profile.manifest(),
            profile.plugin_hooks(),
            cache.join("hooks"),
            cache.join(".codex-plugin"),
            cache,
        ]
        .map(|path| revision(&path));
        if self.files.as_ref() != Some(&files) {
            let warning = match profile.status() {
                Ok(s) => {
                    self.shared_registered =
                        (s.path == hooks && s.found > 0) || matches!(s.registration, Registration::Duplicate);
                    // Show configuration errors in Settings, but don't alert
                    // the menu for an unrelated, unconnected profile.
                    if matches!(s.registration, Registration::Unavailable) && !profile.manifest().exists() {
                        None
                    } else {
                        s.warning
                    }
                }
                Err(_) => {
                    // A malformed foreign hooks file alone is not evidence of an Ember install.
                    self.shared_registered |= contains_marker(&hooks, MARKER).unwrap_or(false);
                    self.shared_registered.then(|| hooks_unreadable().to_owned())
                }
            };
            self.warning = warning.map(|w| format!("{CODEX_WARNING_PREFIX} {w}"));
            self.files = Some(files);
        }
        self.warning.clone()
    }
}
