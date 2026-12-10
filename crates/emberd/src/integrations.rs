//! Opt-in registrations for locally installed agent tools.
mod codex;
mod plugin;
mod shared;
#[cfg(test)]
mod tests;

use crate::ui_language;
pub use codex::{CODEX_WARNING_PREFIX, CodexWarning};
use serde_json::{Value, json};
use std::{
    env,
    fs::{self, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

const CODEX: &[&str] = &[
    "UserPromptSubmit",
    "PostToolUse",
    "Stop",
    "Interrupt",
    "SessionEnd",
];
const QODER: &[&str] = &[
    "UserPromptSubmit",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "StopFailure",
    "SessionEnd",
];
const ANTIGRAVITY: &[&str] = &["PreInvocation", "PostInvocation", "PostToolUse", "Stop"];
const MARKER: &str = "ember-lifecycle-v1";

/// The caller can display these steps alongside the on-disk configuration status.
pub fn guidance(tool: &str) -> &'static str {
    match tool {
        "codex" => ui_language::text("Review Ember’s commands in Codex CLI /hooks or desktop Settings → Hooks.", "在 Codex CLI 输入 /hooks，或打开桌面端的设置 → Hooks，审阅 Ember 的命令。"),
        "qoder" => {
            ui_language::text("Restart Qoder IDE or its JetBrains plugin. In Qoder CLI, check /hooks in a trusted working directory.", "使用 Qoder IDE 或 JetBrains 插件时，请重启编辑器。使用 Qoder CLI 时，请在受信任的工作目录输入 /hooks 查看。")
        }
        "antigravity" => {
            ui_language::text("Check that Ember is enabled in Antigravity under Customizations → Installed, or enter /hooks in the CLI.", "在 Antigravity 的 Customizations → Installed 确认 Ember 已启用，或在 CLI 输入 /hooks 检查。")
        }
        _ => "",
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    Status,
    Install,
    Remove,
}

fn parse_action(action: &str) -> Result<Action, String> {
    match action {
        "install" => Ok(Action::Install),
        "remove" => Ok(Action::Remove),
        "status" => Ok(Action::Status),
        _ => Err(ui_language::message!("Unknown integration action {action}", "未知集成操作 {action}")),
    }
}

pub struct Status {
    pub found: usize,
    total: usize,
    path: PathBuf,
    pub warning: Option<String>,
}

impl Status {
    pub fn installed(&self) -> bool {
        self.found == self.total
    }

    pub fn message(&self, tool: &str) -> String {
        let state = if self.installed() {
            ui_language::text("configured", "已配置")
        } else if self.found == 0 {
            ui_language::text("not configured", "未配置")
        } else {
            ui_language::text("partially configured", "部分配置")
        };
        ui_language::message!(
            "{tool} {state} ({}/{}, {})", "{tool} {state} ({}/{}，{})",
            self.found,
            self.total,
            self.path.display()
        )
    }
}

fn env_dir(key: &str) -> Option<PathBuf> {
    env::var_os(key).filter(|p| !p.is_empty()).map(PathBuf::from)
}

pub fn codex_hooks_path() -> Option<String> {
    let root = env_dir("CODEX_HOME").or_else(|| env_dir("HOME").map(|home| home.join(".codex")))?;
    std::path::absolute(root.join("hooks.json")).ok()?.into_os_string().into_string().ok()
}

fn from_env(tool: &str, action: Action) -> Result<Status, String> {
    let home = env_dir("HOME").ok_or(ui_language::text("Could not determine the user's home directory", "无法确定用户主目录"))?;
    run(
        tool,
        action,
        &home,
        env_dir("CODEX_HOME").as_deref(),
        env_dir("QODER_CONFIG_DIR").as_deref(),
    )
}

pub fn installed(tool: &str) -> Result<bool, String> {
    Ok(status(tool)?.installed())
}

pub fn status(tool: &str) -> Result<Status, String> {
    from_env(tool, Action::Status)
}

pub fn configure(tool: &str, action: &str) -> Result<String, String> {
    Ok(configure_status(tool, action)?.message(tool))
}

pub fn configure_status(tool: &str, action: &str) -> Result<Status, String> {
    from_env(tool, parse_action(action)?)
}

/// Explicit roots keep fixture runs independent of the process environment.
#[cfg(test)]
fn configure_at(
    tool: &str,
    action: &str,
    home: &Path,
    codex_home: Option<&Path>,
    qoder_dir: Option<&Path>,
) -> Result<String, String> {
    Ok(run(tool, parse_action(action)?, home, codex_home, qoder_dir)?.message(tool))
}

fn run(
    tool: &str,
    action: Action,
    home: &Path,
    codex_home: Option<&Path>,
    qoder_dir: Option<&Path>,
) -> Result<Status, String> {
    let (source, total) = match tool {
        "codex" => (
            codex_home
                .map_or_else(|| home.join(".codex"), Path::to_owned)
                .join("hooks.json"),
            CODEX.len(),
        ),
        "qoder" => (
            qoder_dir
                .map_or_else(|| home.join(".qoder"), Path::to_owned)
                .join("settings.json"),
            QODER.len(),
        ),
        "antigravity" => (home.join(".gemini/config/plugins/ember"), 2),
        _ => return Err(ui_language::message!("Unknown tool {tool}", "未知工具 {tool}")),
    };
    let passive_codex = tool == "codex" && action == Action::Status;
    let path = if !passive_codex && tool != "antigravity" && source.is_symlink() {
        source
            .canonicalize()
            .map_err(|e| ui_language::message!("{}: {e}", "{}：{e}", source.display()))?
    } else {
        source.clone()
    };
    let parent = path.parent().ok_or(ui_language::text("Invalid configuration directory", "配置目录无效"))?;
    let mut positions = Vec::new();
    let mut update = || -> io::Result<usize> {
        if action == Action::Install {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        // The directory inode stays stable across atomic replacement of the settings file.
        // The daemon's Codex reader observes a single atomically published hooks.json.
        let _lock = if passive_codex {
            None
        } else {
            let dir = match File::open(parent) {
                Ok(dir) => dir,
                Err(e) if e.kind() == io::ErrorKind::NotFound && action != Action::Install => return Ok(0),
                Err(e) => return Err(e),
            };
            if action == Action::Status { dir.lock_shared()?; } else { dir.lock()?; }
            Some(dir)
        };
        match tool {
            "codex" => shared::configure(&path, tool, CODEX, action, |event, group| positions.push((event, group))),
            "qoder" => shared::configure(&path, tool, QODER, action, |_, _| {}),
            _ => plugin::configure(&path, action),
        }
    };
    let found = update().map_err(|e| {
        if passive_codex {
            codex::hooks_unreadable().to_owned()
        } else {
            ui_language::message!("{}: {e}", "{}：{e}", path.display())
        }
    })?;
    let warning = if positions.is_empty() {
        None
    } else {
        codex::warning(&source, codex_home, &positions, found)
    };
    Ok(Status { found, total, path, warning })
}

fn handler(tool: &str, event: &str) -> Value {
    let output = if tool == "antigravity" && event == "Stop" {
        r#"{"decision":""}"#
    } else {
        "{}"
    };
    // Only known, static values are interpolated. Hook stdin goes directly to Ember.
    // The host always receives a neutral response, including with an absent/older binary.
    let command = format!(
        r#"/bin/sh -c 'if [ -x /usr/local/bin/ember ]; then /usr/local/bin/ember hook {tool} >/dev/null 2>&1; else /bin/cat >/dev/null; fi; printf "%s\n" "$1"' {MARKER} '{output}'"#
    );
    json!({"type":"command", "command": command, "timeout": if event == "Interrupt" { 1 } else { 2 }})
}

fn read_file(path: &Path) -> io::Result<Option<String>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => fs::read_to_string(path).map(Some),
        Ok(_) => Err(io::Error::other(ui_language::message!("{} is not a regular file", "{} 不是普通文件", path.display()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

/// Diagnostic reads may follow a dotfile symlink. Check the opened descriptor
/// before reading and cap growth, including a file replaced by a FIFO mid-check.
fn read_status_file(path: &Path) -> io::Result<Option<String>> {
    const LIMIT: u64 = 4 * 1024 * 1024;
    let file = match OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > LIMIT {
        return Err(io::Error::other("expected a regular configuration file of at most 4 MiB"));
    }
    let mut text = String::new();
    file.take(LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > LIMIT {
        return Err(io::Error::other("configuration file grew during read"));
    }
    Ok(Some(text))
}

fn write_atomic(path: &Path, before: Option<&str>, text: &str) -> io::Result<()> {
    let temp = path.with_added_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    let result = (|| {
        file.write_all(text.as_bytes())?;
        if before.is_some() {
            file.set_permissions(fs::metadata(path)?.permissions())?;
        }
        file.sync_all()?;
        if read_file(path)?.as_deref() != before {
            return Err(io::Error::other(ui_language::text("The configuration changed while being saved. Try again.", "配置已在保存期间更改，请重试")));
        }
        if before.is_some() {
            fs::rename(&temp, path)
        } else {
            // Publish without replacing a file just created by a non-cooperating editor.
            fs::hard_link(&temp, path)?;
            fs::remove_file(&temp)
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}
