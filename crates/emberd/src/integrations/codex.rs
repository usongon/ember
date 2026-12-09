//! Inspect saved user approvals for Ember's exact hooks. Codex owns the trust decision.
//! Project, profile and managed policy can affect which hooks run in a particular session.
use super::{Action, CODEX, MARKER, env_dir, read_status_file, run};
use crate::ui_language;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fs,
    os::unix::fs::MetadataExt,
    path::Path,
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
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Features {
    hooks: Option<bool>,
    codex_hooks: Option<bool>,
}

#[derive(Default, Deserialize)]
struct Hooks {
    state: Option<BTreeMap<String, toml::Value>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approval {
    enabled: Option<bool>,
    trusted_hash: Option<String>,
}

fn read_config(path: &Path) -> Option<UserConfig> {
    match read_status_file(path).ok()? {
        Some(text) => toml::from_str(&text).ok(),
        None => Some(UserConfig::default()),
    }
}

pub(super) fn hooks_unreadable() -> &'static str {
    ui_language::text(
        "Ember could not verify its commands in Codex hooks.json. Check the file and review the commands in /hooks or desktop Settings → Hooks.",
        "Ember 无法核实 Codex hooks.json 中的命令。请检查文件，并在 /hooks 或桌面端设置 → Hooks 中审阅命令。",
    )
}

fn approval_messages(
    source: &Path,
    explicit_home: Option<&Path>,
    positions: &[(&str, usize)],
) -> Option<Vec<String>> {
    let config = read_config(&source.with_file_name("config.toml"))?;
    if config.features.hooks.or(config.features.codex_hooks) == Some(false) {
        return Some(vec![ui_language::text("Hooks are disabled in Codex config.toml. To receive Ember events, enable hooks under [features], then review Ember in /hooks or desktop Settings → Hooks.", "Codex config.toml 已关闭 Hooks。如需接收 Ember 事件，请在 [features] 中启用 hooks，再到 /hooks 或桌面端设置 → Hooks 审阅 Ember 的命令。").into()]);
    }

    let Some(records) = config.hooks.state else {
        return Some(vec![ui_language::text("No saved Codex hook approvals found. If your version requires approval, review and trust Ember’s commands in /hooks or desktop Settings → Hooks.", "未找到 Codex 的 Hook 授信记录。如果当前版本要求授信，请在 /hooks 或桌面端设置 → Hooks 中审阅并信任 Ember 的命令。").into()]);
    };
    // Codex resolves an explicit CODEX_HOME, but keeps the default ~/.codex
    // and the hooks.json filename in its source key, even when they are symlinks.
    let source = match explicit_home {
        Some(home) => home.canonicalize().ok()?.join("hooks.json"),
        None => source.to_owned(),
    };
    let source = source.to_str()?;
    let mut missing = Vec::new();
    let mut disabled = Vec::new();
    let mut different = Vec::new();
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
        } else {
            match approval.trusted_hash.as_deref() {
                None | Some("") => missing.push(event),
                Some(saved) if saved != hash => different.push(event),
                _ => {}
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
    if !messages.is_empty() {
        messages.push(ui_language::text("In Codex CLI /hooks or desktop Settings → Hooks, review Ember’s commands and enable and trust the ones you want to run.", "请在 Codex CLI 的 /hooks 或桌面端设置 → Hooks 中审阅 Ember 的命令，启用并信任需要运行的 Hook。").into());
    }
    Some(messages)
}

pub(super) fn warning(
    source: &Path,
    explicit_home: Option<&Path>,
    positions: &[(&str, usize)],
    found: usize,
) -> Option<String> {
    let mut messages = approval_messages(source, explicit_home, positions).unwrap_or_else(|| vec![
        ui_language::text("Ember could not read the hook approval settings in Codex config.toml. Check the file and review Ember in /hooks or desktop Settings → Hooks.", "Ember 无法读取 Codex config.toml 中的 Hook 授信设置。请检查文件，并在 /hooks 或桌面端设置 → Hooks 中核实 Ember 的状态。").into(),
    ]);
    if found < CODEX.len() {
        messages.insert(0, ui_language::message!("Only {found}/{} Ember hooks are configured. Run ember integrate codex to restore missing hooks.", "仅配置了 {found}/{} 个 Ember Hook。运行 ember integrate codex 可补齐缺少的条目。", CODEX.len()));
    }
    (!messages.is_empty()).then(|| messages.join(" "))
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

/// The daemon reads settings after a metadata change, checking at most once a minute.
#[derive(Default)]
pub struct CodexWarning {
    last_check: Option<Instant>,
    files: Option<[Option<Revision>; 2]>,
    registered: bool,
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
            .is_some_and(|at| now.duration_since(at) < Duration::from_secs(60))
        {
            return self.warning.clone();
        }
        self.last_check = Some(now);
        let root = codex_home.map_or_else(|| home.join(".codex"), Path::to_owned);
        let hooks = root.join("hooks.json");
        let files = [revision(&hooks), revision(&root.join("config.toml"))];
        if self.files.as_ref() != Some(&files) {
            let warning = if files[0].is_none() {
                self.registered = false;
                None
            } else {
                match run("codex", Action::Status, home, codex_home, None) {
                    Ok(s) => {
                        self.registered = s.found > 0;
                        s.warning
                    }
                    Err(_) => {
                        // A malformed foreign hooks file alone is not evidence of an Ember install.
                        self.registered |= read_status_file(&hooks)
                            .ok()
                            .flatten()
                            .is_some_and(|text| text.contains(MARKER));
                        self.registered.then(|| hooks_unreadable().to_owned())
                    }
                }
            };
            self.warning = warning.map(|w| format!("{CODEX_WARNING_PREFIX} {w}"));
            self.files = Some(files);
        }
        self.warning.clone()
    }
}
