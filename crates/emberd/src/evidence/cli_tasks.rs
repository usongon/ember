//! Native background shell output for Claude Code, Qoder and WorkBuddy CLI.
//! Only the file's metadata is used. Never follow a path supplied in a message.
use super::history::Rule;
use super::transcript::{Format, ScheduledWait};
use crate::config::FileRule;
use chrono::{DateTime, Utc};
use serde::Deserialize;
use serde_json::value::RawValue;
use std::collections::{HashMap, HashSet};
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

const QODER_NOTIFICATION_PREFIX: &str = concat!(
    "[SYSTEM NOTIFICATION - NOT USER INPUT]\n",
    "This is an automated background-task event, NOT a message from the user.\n",
    "Do NOT interpret this as user acknowledgement, confirmation, or response to any pending question.\n\n"
);

// Native notifications put scalar metadata before the free-form summary/result.
// Read direct envelope elements so a nested or trailing quotation cannot retire work.
struct TerminalNotification<'a> {
    task: Option<&'a str>,
    agent: Option<&'a str>,
    failed: bool,
    monitor_expired: bool,
}

// A Monitor timeout has no status. Only accept the event itself, directly
// after the scalar header and optional summary, never text quoted inside it.
fn monitor_expired(mut fields: &str) -> bool {
    if let Some(summary) = fields.strip_prefix("<summary>") {
        let Some((_, rest)) = summary.split_once("</summary>") else { return false };
        fields = rest.trim_start();
    }
    fields.strip_prefix("<event>[Monitor expired ")
        .and_then(|body| body.split_once("</event>"))
        .is_some_and(|(body, rest)| !body.contains('<') && rest.trim() == "</task-notification>")
}

fn terminal_notification(text: &str, format: Format) -> Option<TerminalNotification<'_>> {
    let text = if format == Format::Qoder {
        text.strip_prefix(QODER_NOTIFICATION_PREFIX).unwrap_or(text)
    } else {
        text
    };
    let mut fields = text.strip_prefix("<task-notification>")?.trim_start();
    let (mut task, mut agent, mut status) = (None, None, None);
    while !fields.is_empty() {
        let (tag, rest) = fields.strip_prefix('<')?.split_once('>')?;
        if matches!(tag, "summary" | "result" | "/task-notification")
            || (format == Format::Qoder && tag == "event")
        {
            break;
        }
        let (value, close) = rest.split_once("</")?;
        if value.contains('<') {
            return None;
        }
        fields = close.strip_prefix(tag)?.strip_prefix('>')?.trim_start();
        let slot = match tag {
            "task-id" => &mut task,
            "agent-id" => &mut agent,
            "status" => &mut status,
            _ => continue,
        };
        if slot.replace(value).is_some() {
            return None;
        }
    }
    let expired = status.is_none() && format == Format::Qoder && monitor_expired(fields);
    let terminal = matches!(status, Some("completed" | "failed" | "stopped" | "killed" | "cancelled"));
    (expired || terminal).then_some(TerminalNotification {
        task, agent, failed: status == Some("failed"), monitor_expired: expired,
    })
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
    #[serde(borrow)]
    pid: Option<&'a RawValue>,
    process_started: Option<bool>,
    #[serde(rename = "task_id", alias = "stopped_task_id")]
    stopped_task_id: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MonitorLaunch<'a> {
    task_id: &'a str,
    timeout_ms: u64,
    #[serde(default)]
    persistent: bool,
}

#[derive(Deserialize)]
#[serde(tag = "status")]
enum AgentLaunch<'a> {
    #[serde(rename = "async_launched", rename_all = "camelCase")]
    Background { is_async: bool, agent_id: &'a str, task_id: Option<&'a str> },
    #[serde(rename = "teammate_spawned")]
    Teammate { agent_id: &'a str, teammate_id: &'a str, team_name: &'a str, tmux_session_name: &'a str },
}

impl<'a> AgentLaunch<'a> {
    fn identity(self) -> Option<(&'a str, Option<&'a str>)> {
        let (agent, task) = match self {
            Self::Background { is_async: true, agent_id, task_id } => (agent_id, task_id),
            Self::Teammate { agent_id, teammate_id, team_name, tmux_session_name: "in-process" }
                if teammate_id == agent_id && !team_name.is_empty() => (agent_id, None),
            _ => return None,
        };
        super::qoder_receipts::valid_agent_id(agent)
            .then_some((agent, task.filter(|id| super::qoder_receipts::agent_task_id(id))))
    }
}

#[derive(Default)]
pub(super) struct CliTasks {
    pub calls: HashMap<String, NativeCall>,
    pub waits: HashMap<String, ScheduledWait>,
    pub qoder_agents: HashMap<String, QoderAgent>,
    pub qoder_recorded_dispatch: bool,
    stopped_qoder_tasks: HashMap<String, HashSet<String>>,
    next_stop_retry: Option<DateTime<Utc>>,
    pub qoder_turn_start: Option<DateTime<Utc>>,
    pub qoder_paths: HashMap<String, QoderShell>,
}

pub(super) struct QoderShell {
    pub output: PathBuf,
    pub backgrounded: Option<DateTime<Utc>>,
    pub process: Option<ShellProcess>,
}

pub(super) struct ShellProcess {
    pid: i32,
    invoked: DateTime<Utc>,
    backgrounded: DateTime<Utc>,
    // A PID that exited or was reused cannot later identify this task.
    dead: std::cell::Cell<bool>,
}

impl ShellProcess {
    fn new(pid: Option<u32>, invoked: Option<DateTime<Utc>>, backgrounded: Option<DateTime<Utc>>) -> Option<Self> {
        let pid = i32::try_from(pid?).ok().filter(|pid| *pid > 1)?;
        let invoked = invoked?;
        let backgrounded = backgrounded.filter(|time| *time >= invoked)?;
        Some(Self { pid, invoked, backgrounded, dead: std::cell::Cell::new(false) })
    }

    pub fn candidate(&self) -> bool {
        !self.dead.get()
    }

    pub fn running(&self, now: DateTime<Utc>) -> bool {
        if self.dead.get() || self.backgrounded > now { return false; }
        let Some(start) = owned_process_start(self.pid) else {
            self.dead.set(true);
            return false;
        };
        // Native and transcript clocks use different precision. The invocation
        // can precede automatic backgrounding by minutes.
        let skew = chrono::Duration::milliseconds(2);
        let matches = self.invoked.signed_duration_since(start) <= skew
            && start.signed_duration_since(self.backgrounded) <= skew;
        self.dead.set(!matches);
        matches
    }
}

#[cfg(target_os = "macos")]
fn owned_process_start(pid: i32) -> Option<DateTime<Utc>> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    // proc_pidinfo initializes the BSD record only when the whole record is returned.
    let read = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size) };
    if read != size { return None; }
    let info = unsafe { info.assume_init() };
    if info.pbi_uid != unsafe { libc::getuid() } || info.pbi_pid != pid as u32 || info.pbi_status == libc::SZOMB { return None; }
    DateTime::from_timestamp(info.pbi_start_tvsec.try_into().ok()?, (info.pbi_start_tvusec * 1000).try_into().ok()?)
}

#[cfg(not(target_os = "macos"))]
fn owned_process_start(_: i32) -> Option<DateTime<Utc>> { None }

pub(super) struct QoderAgent {
    pub parent_turn: Option<DateTime<Utc>>,
    pub time: Option<DateTime<Utc>>,
    task_id: Option<String>,
}

pub(super) fn qoder_work_row(kind: &str, content: Option<&RawValue>) -> bool {
    let Some(content) = content else { return false };
    serde_json::from_str::<Vec<Block>>(content.get()).is_ok_and(|blocks| {
        blocks.iter().any(|block| match (kind, block.kind) {
            ("assistant", "text" | "thinking") => true,
            ("assistant", "tool_use") => block.id.is_some() && block.name.is_some(),
            ("user", "tool_result") => block.tool_use_id.is_some(),
            _ => false,
        })
    })
}

#[derive(Clone, Copy, PartialEq)]
pub(super) enum NativeCall {
    Shell(Option<DateTime<Utc>>),
    Agent(Option<DateTime<Utc>>),
    Monitor(Option<DateTime<Utc>>),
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

// Match each native tool invocation to its own result. Other tools can return
// objects with the same fields, so a receipt alone cannot attest ownership.
impl CliTasks {
    pub(super) fn retire_notification(
        &mut self,
        format: Format,
        content: Option<&RawValue>,
        tasks: &mut HashMap<String, bool>,
    ) -> Option<DateTime<Utc>> {
        #[derive(Deserialize)]
        struct Text {
            text: String,
        }
        let mut failed_launch = None;
        let mut retire = |text: &str| {
            if let Some(end) = terminal_notification(text, format) {
                if let Some(task) = end.task {
                    self.waits.remove(task);
                }
                if end.monitor_expired { return; }
                if let Some(task) = end.task {
                    tasks.remove(task);
                    self.qoder_paths.remove(task);
                }
                if format == Format::Qoder {
                    if end.failed {
                        failed_launch = end.agent.and_then(|id| self.qoder_agents.get(id))
                            .and_then(|launch| launch.time);
                    }
                    self.retire_qoder_agent(end.task, end.agent);
                }
            }
        };
        let raw = content?.get();
        if raw.starts_with('"') {
            if let Ok(text) = serde_json::from_str::<String>(raw) {
                retire(&text);
            }
        } else if let Ok(blocks) = serde_json::from_str::<Vec<&RawValue>>(raw) {
            // One Qoder callback carries one envelope. Subsequent blocks may
            // contain arbitrary output, including a copy of another envelope.
            let limit = if format == Format::Qoder {
                1
            } else {
                blocks.len()
            };
            for raw in blocks.into_iter().take(limit) {
                if let Ok(block) = serde_json::from_str::<Text>(raw.get()) {
                    retire(&block.text);
                }
            }
        }
        failed_launch
    }

    pub(super) fn clear_qoder_agents(&mut self) {
        self.qoder_agents.clear();
        self.stopped_qoder_tasks.clear();
        self.next_stop_retry = None;
    }

    pub(super) fn retire_qoder_agent(&mut self, task: Option<&str>, agent: Option<&str>) {
        if let Some(agent) = agent {
            self.qoder_agents.remove(agent);
            return;
        }
        let Some(task) = task.filter(|id| super::qoder_receipts::agent_task_id(id)) else {
            return;
        };
        if self.qoder_agents.is_empty() {
            return;
        }
        let count = self.qoder_agents.len();
        self.qoder_agents
            .retain(|_, agent| agent.task_id.as_deref() != Some(task));
        if self.qoder_agents.len() == count {
            // A successful stop names a task. Only agents already present at
            // this stop can be retired by a task sidecar that appears later.
            self.stopped_qoder_tasks
                .insert(task.to_owned(), self.qoder_agents.keys().cloned().collect());
            self.next_stop_retry = None;
        }
    }

    pub(super) fn resolve_stopped_tasks(&mut self, path: &Path, now: DateTime<Utc>) {
        if self.stopped_qoder_tasks.is_empty()
            || self.next_stop_retry.is_some_and(|next| now < next)
        {
            return;
        }
        let Some(base) = path.ancestors().find(|p| p.ends_with(".qoder/projects")) else {
            return;
        };
        let root = super::qoder_receipts::sidechain_parent(base, path);
        let parent = root.as_deref().unwrap_or(path);
        self.stopped_qoder_tasks.retain(|task, candidates| {
            candidates.retain(|agent| self.qoder_agents.contains_key(agent));
            if candidates.is_empty() {
                return false;
            }
            if let Some(agent) = super::qoder_receipts::stopped_task_agent(base, parent, task) {
                if candidates.contains(&agent) {
                    self.qoder_agents.remove(&agent);
                }
                return false;
            }
            true
        });
        self.next_stop_retry = Some(now + chrono::Duration::seconds(1));
    }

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
                            Some("Bash") => NativeCall::Shell(time),
                            Some("Agent") if format == Format::Qoder && !id.is_empty() => {
                                NativeCall::Agent(time)
                            }
                            Some("Monitor") if format == Format::Qoder && !id.is_empty() => {
                                NativeCall::Monitor(time)
                            }
                            Some("TaskStop") => NativeCall::Stop,
                            _ => {
                                self.calls.remove(id);
                                continue;
                            }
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
                    let Some(raw) = receipts.get(index) else {
                        continue;
                    };
                    if let NativeCall::Monitor(invoked) = action {
                        if let Some(start) = invoked.or(time)
                            && let Ok(launch) = serde_json::from_str::<MonitorLaunch>(raw.get())
                            && shell_task_id(launch.task_id) && !launch.persistent && launch.timeout_ms > 0
                        {
                            let duration = std::time::Duration::from_millis(launch.timeout_ms);
                            self.waits.insert(launch.task_id.to_owned(), ScheduledWait::new(start.into(), duration));
                        }
                        continue;
                    }
                    if let NativeCall::Agent(_) = action {
                        if let Some((agent_id, task_id)) = serde_json::from_str::<AgentLaunch>(raw.get())
                            .ok().and_then(AgentLaunch::identity)
                        {
                            self.qoder_recorded_dispatch = true;
                            self.qoder_agents.insert(
                                agent_id.to_owned(),
                                QoderAgent {
                                    time,
                                    parent_turn: self.qoder_turn_start,
                                    task_id: task_id.map(str::to_owned),
                                },
                            );
                        }
                        continue;
                    }
                    let Ok(launch) = serde_json::from_str::<Launch>(raw.get()) else {
                        continue;
                    };
                    if action == NativeCall::Stop {
                        if let Some(task) = launch.stopped_task_id {
                            tasks.remove(task);
                            self.qoder_paths.remove(task);
                            self.waits.remove(task);
                            if format == Format::Qoder {
                                #[derive(Deserialize)]
                                struct StopAgent<'a> {
                                    #[serde(rename = "agentId")]
                                    agent: Option<&'a str>,
                                }
                                let agent = serde_json::from_str::<StopAgent>(raw.get())
                                    .ok()
                                    .and_then(|stop| stop.agent);
                                self.retire_qoder_agent(Some(task), agent);
                            }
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
                            let NativeCall::Shell(invoked) = action else { continue };
                            let pid = launch.pid.filter(|_| launch.process_started != Some(false))
                                .and_then(|raw| serde_json::from_str(raw.get()).ok());
                            let process = ShellProcess::new(pid, invoked, time);
                            self.qoder_paths.insert(task.to_owned(), QoderShell {
                                output: path, backgrounded: time, process,
                            });
                        }
                        tasks.insert(task.to_owned(), true);
                    }
                }
            }
            _ => {}
        }
    }
}
