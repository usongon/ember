//! Native background shell output for Claude Code, Qoder and WorkBuddy CLI.
//! Only the file's metadata is used. Never follow a path supplied in a message.
use super::history::Rule;
use super::transcript::Format;
use crate::config::FileRule;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::HashMap;
use std::{
    env, fs,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

pub(super) fn output_rules(primary: &FileRule) -> Vec<FileRule> {
    let (temp_var, prefix, pattern) = match primary.glob.as_str() {
        "~/.claude/projects/**/*.jsonl" => ("CLAUDE_CODE_TMPDIR", "claude", "*/*/tasks/*.output"),
        "~/.qoder/projects/**/*.jsonl" => ("TMPDIR", "qoder-cli", "*/*/tasks/*.output"),
        "~/.codebuddy/projects/**/*.jsonl" => ("TMPDIR", "codebuddy", "*/*/bg-tasks/*.*.log"),
        _ => return vec![],
    };
    let env_dir = |key| {
        env::var_os(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
    };
    let configured = env_dir(temp_var).or_else(|| {
        (prefix == "codebuddy")
            .then(|| env_dir("TMP").or_else(|| env_dir("TEMP")))
            .flatten()
    });
    let mut roots = std::collections::BTreeSet::new();
    let configured = configured.unwrap_or_else(|| PathBuf::from("/tmp"));
    if !configured.is_absolute() {
        return vec![];
    }
    let Ok(configured) = fs::canonicalize(configured) else {
        return vec![];
    };
    roots.insert(configured.clone());
    // GUI launch agents and login shells can disagree on which standard Darwin
    // temp directory is active. An explicit nonstandard override stays scoped.
    #[cfg(target_os = "macos")]
    if prefix != "claude" {
        use std::{ffi::CStr, os::unix::ffi::OsStrExt};
        let mut path = [0i8; libc::PATH_MAX as usize];
        let len = unsafe {
            libc::confstr(
                libc::_CS_DARWIN_USER_TEMP_DIR,
                path.as_mut_ptr(),
                path.len(),
            )
        };
        if len > 0 && len <= path.len() {
            let user_temp = unsafe { CStr::from_ptr(path.as_ptr()) };
            if let (Ok(user_temp), Ok(shared_temp)) = (
                fs::canonicalize(std::ffi::OsStr::from_bytes(user_temp.to_bytes())),
                fs::canonicalize("/tmp"),
            ) && (configured == user_temp || configured == shared_temp)
            {
                roots.extend([user_temp, shared_temp]);
            }
        }
    }
    roots
        .into_iter()
        .filter_map(|dir| {
            let root = dir.join(format!("{prefix}-{}", unsafe { libc::getuid() }));
            Some(root.to_str()?.to_owned())
        })
        .filter(|root| !root.contains('*'))
        .map(|root| FileRule {
            glob: format!("{root}/{pattern}"),
            freshness_window_secs: primary.freshness_window_secs,
        })
        .collect()
}

pub(super) fn is_session_log(format: Format, path: &Path) -> bool {
    let projects = match format {
        Format::Claude => ".claude/projects",
        Format::WorkBuddy => ".codebuddy/projects",
        _ => return false,
    };
    let Some(dir) = path.parent() else {
        return false;
    };
    if dir.parent().is_some_and(|p| p.ends_with(projects)) {
        return true;
    }
    dir.file_name().is_some_and(|p| p == "subagents")
        && dir
            .ancestors()
            .nth(3)
            .is_some_and(|p| p.ends_with(projects))
        && path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("agent-"))
}

pub(super) fn primary_for<'a>(rule: &Rule, output: &'a Path) -> Option<(PathBuf, &'a str)> {
    let tasks = output.parent()?;
    let task = match (rule.format?, tasks.file_name()?.to_str()?) {
        (Format::Claude | Format::Qoder, "tasks") if output.extension()? == "output" => {
            let id = output.file_stem()?.to_str()?;
            shell_task_id(id).then_some(id)?
        }
        (Format::WorkBuddy, "bg-tasks") => {
            let name = output.file_name()?.to_str()?;
            let id = name
                .strip_suffix(".stdout.log")
                .or_else(|| name.strip_suffix(".stderr.log"))?;
            buddy_task_id(id).then_some(id)?
        }
        _ => return None,
    };
    let session = tasks.parent()?;
    let project = session.parent()?;
    let project_dir = rule.base.join(project.file_name()?);
    let path = project_dir.join(format!("{}.jsonl", session.file_name()?.to_str()?));
    for dir in [&rule.base, &project_dir] {
        let metadata = fs::symlink_metadata(dir).ok()?;
        if !metadata.is_dir() || metadata.uid() != unsafe { libc::getuid() } {
            return None;
        }
    }
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.uid() != unsafe { libc::getuid() } {
        return None;
    }
    Some((path, task))
}

pub(super) fn buddy_task_id(id: &str) -> bool {
    id.len() == 6 && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

// Only called on envelopes marked by the harness as task notifications. Read
// the leading fields, never search a quoted summary or a command's output.
pub(super) fn retire_notification(content: Option<&RawValue>, tasks: &mut HashMap<String, bool>) {
    #[derive(Deserialize)]
    struct Text<'a> {
        #[serde(borrow)]
        text: &'a RawValue,
    }
    fn terminal(text: &str) -> Option<&str> {
        let header = text
            .strip_prefix("\"<task-notification>")?
            .split("<summary>")
            .next()?;
        let element = |open: &str, close: &str| {
            header
                .split_once(open)
                .and_then(|(_, after)| after.split_once(close).map(|(value, _)| value))
        };
        match element("<status>", "</status>")? {
            "completed" | "failed" | "stopped" | "killed" | "cancelled" => {
                element("<task-id>", "</task-id>")
            }
            _ => None,
        }
    }
    let Some(raw) = content.map(RawValue::get) else {
        return;
    };
    if raw.starts_with('"') {
        if let Some(id) = terminal(raw) {
            tasks.remove(id);
        }
    } else if let Ok(blocks) = serde_json::from_str::<Vec<Text>>(raw) {
        for block in blocks {
            if let Some(id) = terminal(block.text.get()) {
                tasks.remove(id);
            }
        }
    }
}
pub(super) fn shell_task_id(id: &str) -> bool {
    id.len() == 9
        && id.starts_with('b')
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || b.is_ascii_lowercase())
}

#[derive(Deserialize)]
struct Block<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    id: Option<&'a str>,
    name: Option<&'a str>,
    tool_use_id: Option<&'a str>,
    #[serde(default)]
    is_error: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Launch<'a> {
    background_task_id: Option<&'a str>,
    kind: Option<&'a str>,
    task_id: Option<&'a str>,
    output_file: Option<&'a str>,
    #[serde(rename = "task_id")]
    stopped_task_id: Option<&'a str>,
}

#[derive(Default)]
pub(super) struct CliTasks {
    pub calls: HashMap<String, ShellCall>,
    pub qoder_paths: HashMap<String, (PathBuf, Option<DateTime<Utc>>)>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum ShellCall {
    Launch,
    Stop,
}

// Compare the claimed path only to a file indexed under an approved CLI root.
// In particular, never resolve a symlink or stat a path taken from a receipt.
fn native_qoder_path(raw: &str, task: &str) -> Option<PathBuf> {
    if raw.len() > libc::PATH_MAX as usize {
        return None;
    }
    let path = Path::new(raw);
    if !path.is_absolute() || raw.split('/').any(|part| matches!(part, "." | "..")) {
        return None;
    }
    let tasks = path.parent()?;
    let tool_root = tasks.ancestors().nth(3)?;
    if tool_root.file_name()?.to_str()? != format!("qoder-cli-{}", unsafe { libc::getuid() })
        || tasks.file_name()? != "tasks"
        || path.extension()? != "output"
        || path.file_stem()?.to_str()? != task
    {
        return None;
    }
    #[cfg(target_os = "macos")]
    if path.starts_with("/tmp") || path.starts_with("/var") {
        return Some(Path::new("/private").join(path.strip_prefix("/").ok()?));
    }
    Some(path.to_owned())
}

fn qoder_launch(launch: &Launch<'_>) -> Option<PathBuf> {
    let task = launch.task_id.filter(|task| shell_task_id(task))?;
    if launch.kind != Some("backgrounded") {
        return None;
    }
    native_qoder_path(launch.output_file?, task)
}

// The history index uses these paths only to find candidate transcripts.
// The turn parser subsequently verifies the Bash tool call, result, and end.
pub(super) fn qoder_output_hints(line: &[u8]) -> Vec<PathBuf> {
    #[derive(Deserialize)]
    struct Hint<'a> {
        #[serde(rename = "type")]
        kind: &'a str,
        #[serde(rename = "toolUseResult", borrow)]
        receipt: Option<&'a RawValue>,
    }
    let Ok(Hint {
        kind: "user",
        receipt: Some(raw),
    }) = serde_json::from_slice::<Hint>(line)
    else {
        return vec![];
    };
    if raw.get().starts_with('[') {
        let receipts = serde_json::from_str::<Vec<&RawValue>>(raw.get()).unwrap_or_default();
        receipts
            .into_iter()
            .filter_map(|r| serde_json::from_str::<Launch>(r.get()).ok())
            .filter_map(|launch| qoder_launch(&launch))
            .collect()
    } else {
        serde_json::from_str::<Launch>(raw.get())
            .ok()
            .and_then(|launch| qoder_launch(&launch))
            .into_iter()
            .collect()
    }
}

// Match a native shell invocation and its result. An arbitrary tool can return
// an object with the same keys, so the result alone cannot attest ownership.
impl CliTasks {
    pub(super) fn observe_call(
        &mut self,
        format: Format,
        kind: &str,
        content: Option<&RawValue>,
        receipt: Option<&RawValue>,
        tasks: &mut HashMap<String, bool>,
        time: Option<DateTime<Utc>>,
    ) {
        if kind == "user" && self.calls.is_empty() {
            return;
        }
        let Some(content) = content.filter(|content| content.get().starts_with('[')) else {
            return;
        };
        let Ok(blocks) = serde_json::from_str::<Vec<Block>>(content.get()) else {
            return;
        };
        let results = blocks.iter().filter(|block| block.kind == "tool_result");
        let multiple = results.clone().nth(1).is_some();
        let receipts: Vec<&RawValue> = if multiple {
            receipt
                .and_then(|raw| serde_json::from_str(raw.get()).ok())
                .unwrap_or_default()
        } else {
            receipt.into_iter().collect()
        };
        match kind {
            "assistant" => {
                for block in blocks {
                    if block.kind == "tool_use"
                        && let Some(id) = block.id
                    {
                        let action = match block.name {
                            Some("Bash") => ShellCall::Launch,
                            Some("TaskStop") => ShellCall::Stop,
                            _ => continue,
                        };
                        self.calls.insert(id.to_owned(), action);
                    }
                }
            }
            "user" => {
                for (index, block) in results.enumerate() {
                    let Some(action) = block.tool_use_id.and_then(|id| self.calls.remove(id))
                    else {
                        continue;
                    };
                    if block.is_error {
                        continue;
                    }
                    let Some(launch) = receipts
                        .get(index)
                        .and_then(|raw| serde_json::from_str::<Launch>(raw.get()).ok())
                    else {
                        continue;
                    };
                    if action == ShellCall::Stop {
                        if let Some(task) = launch.stopped_task_id {
                            tasks.remove(task);
                            self.qoder_paths.remove(task);
                        }
                        continue;
                    }
                    let task = match format {
                        Format::Claude => launch.background_task_id,
                        Format::Qoder if launch.kind == Some("backgrounded") => launch.task_id,
                        _ => None,
                    };
                    if let Some(task) = task.filter(|id| shell_task_id(id)) {
                        if format == Format::Qoder {
                            let Some(path) = qoder_launch(&launch) else {
                                continue;
                            };
                            self.qoder_paths.insert(task.to_owned(), (path, time));
                        }
                        tasks.insert(task.to_owned(), true);
                    }
                }
            }
            _ => {}
        }
    }
}
