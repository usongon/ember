//! Read turn boundaries and chat identities without retaining messages or tool output.
use crate::hooks::HookState;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, de};
use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Claude,
    WorkBuddy,
    Codex,
    Qoder,
    Antigravity,
}

impl Format {
    pub fn for_directory(path: &Path) -> Option<Self> {
        path.ancestors().find_map(|dir| {
            if dir.ends_with(".claude/projects") {
                Some(Self::Claude)
            } else if dir.ends_with(".codebuddy/projects") {
                Some(Self::WorkBuddy)
            } else if dir.ends_with(".codex/sessions") {
                Some(Self::Codex)
            } else if dir.ends_with(".qoder/projects") {
                Some(Self::Qoder)
            } else if antigravity_brain(dir) {
                Some(Self::Antigravity)
            } else {
                None
            }
        })
    }
}

pub(super) fn antigravity_brain(dir: &Path) -> bool {
    dir.ends_with(".gemini/antigravity/brain")
        || dir.ends_with(".gemini/antigravity-cli/brain")
        || dir.ends_with(".gemini/antigravity-ide/brain")
}

#[derive(Deserialize)]
struct Record<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(rename = "sessionId")]
    session: Option<&'a str>,
    #[serde(rename = "isMeta", default)]
    meta: bool,
    #[serde(rename = "isSidechain", default)]
    sidechain: bool,
    subtype: Option<&'a str>,
    task_id: Option<&'a str>,
    status: Option<&'a str>,
    #[serde(borrow)]
    origin: Option<Origin<'a>>,
    #[serde(borrow)]
    attachment: Option<&'a serde_json::value::RawValue>,
    #[serde(rename = "toolUseResult", borrow)]
    tool_result: Option<&'a serde_json::value::RawValue>,
    timestamp: Option<serde_json::Value>,
    #[serde(borrow)]
    message: Option<Message<'a>>,
}

#[derive(Deserialize)]
struct Origin<'a> {
    kind: Option<&'a str>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct QueuedNotification<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    command_mode: Option<&'a str>,
    #[serde(borrow)]
    prompt: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow)]
    origin: Option<Origin<'a>>,
}

#[derive(Deserialize)]
struct CodexRecord<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    ordinal: Option<u64>,
    timestamp: Option<serde_json::Value>,
    #[serde(borrow)]
    payload: Option<CodexPayload<'a>>,
}

#[derive(Deserialize)]
struct CodexPayload<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
    id: Option<&'a str>,
    turn_id: Option<&'a str>,
    parent_thread_id: Option<&'a str>,
    subagent_history_start_ordinal: Option<u64>,
    source: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Message<'a> {
    stop_reason: Option<&'a str>,
    #[serde(borrow)]
    content: Option<&'a serde_json::value::RawValue>,
}

// WorkBuddy stores its native model items in projects/<project>/<id>.jsonl.
// Project only lifecycle fields from the shell result's provider metadata.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuddyRow<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    session_id: Option<&'a str>,
    role: Option<&'a str>,
    name: Option<&'a str>,
    call_id: Option<&'a str>,
    status: Option<&'a str>,
    source: Option<&'a str>,
    stop_reason: Option<&'a str>,
    #[serde(borrow)]
    content: Option<&'a serde_json::value::RawValue>,
    #[serde(borrow)]
    provider_data: Option<BuddyProvider<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuddyProvider<'a> {
    #[serde(borrow)]
    tool_result: Option<&'a serde_json::value::RawValue>,
    #[serde(default)]
    is_meta: bool,
    #[serde(default)]
    background_task_notification: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuddyToolResult<'a> {
    #[serde(borrow)]
    background_task: Option<BuddyTask<'a>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct BuddyTask<'a> {
    task_id: &'a str,
    status: &'a str,
}

// Qoder records tool results as user-role messages too. Only project the
// content type when classifying user rows; discard every content block body.
fn is_user_prompt(line: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct User {
        message: Body,
    }
    #[derive(Deserialize)]
    struct Body {
        #[serde(default)]
        content: Option<Prompt>,
    }
    struct Prompt(bool);
    impl<'de> Deserialize<'de> for Prompt {
        fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
            struct Visitor;
            impl<'de> de::Visitor<'de> for Visitor {
                type Value = Prompt;
                fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                    f.write_str("a prompt string or content blocks")
                }
                fn visit_str<E: de::Error>(self, _: &str) -> Result<Prompt, E> {
                    Ok(Prompt(true))
                }
                fn visit_seq<A: de::SeqAccess<'de>>(self, mut seq: A) -> Result<Prompt, A::Error> {
                    #[derive(Deserialize)]
                    struct Block<'a> {
                        #[serde(rename = "type")]
                        kind: Option<&'a str>,
                    }
                    let mut prompt = false;
                    while let Some(block) = seq.next_element::<Block>()? {
                        prompt |= matches!(
                            block.kind,
                            Some("text" | "image" | "document" | "input_text")
                        );
                    }
                    Ok(Prompt(prompt))
                }
            }
            d.deserialize_any(Visitor)
        }
    }
    serde_json::from_slice::<User>(line).is_ok_and(|u| u.message.content.is_none_or(|c| c.0))
}

#[derive(Deserialize)]
struct AntigravityRecord<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    source: Option<&'a str>,
    status: Option<&'a str>,
    step_index: Option<u64>,
    timestamp: Option<serde_json::Value>,
    // May contain JSON escapes. Discard message text after processing this row.
    content: Option<String>,
    tool_calls: Option<Vec<serde::de::IgnoredAny>>,
}

fn antigravity_id(path: &Path) -> Option<&str> {
    if !path.ends_with(".system_generated/logs/transcript.jsonl") {
        return None;
    }
    path.ancestors().nth(3)?.file_name()?.to_str()
}

#[derive(Clone, Copy, PartialEq, Default)]
enum Activity {
    #[default]
    Unknown,
    MetadataOnly,
    Working,
    Finished,
}

struct Boundary {
    after: Option<DateTime<Utc>>,
    turn: Option<String>,
}

#[derive(Default)]
pub(super) struct Transcript {
    id: Option<String>,
    parent: Option<String>,
    codex_history_start: Option<u64>,
    // Older tasks can keep a planner reply open, but their output cannot
    // renew a later turn that is waiting for input or approval.
    pending_tasks: HashMap<String, bool>,
    cli_tasks: super::cli_tasks::CliTasks,
    qoder_parent_boundary: Option<Boundary>,
    qoder_parent_closed: bool,
    qoder_child_origin: Option<Boundary>,
    activity: Activity,
    inode: u64,
    size: u64,
    modified: Option<SystemTime>,
    offset: u64,
    scanned_at: Option<DateTime<Utc>>,
    start: Option<Boundary>,
    end: Option<Boundary>,
    other_turn_end: Option<Boundary>,
}

impl Transcript {
    fn boundary(&self, timestamp: Option<&serde_json::Value>, turn: Option<&str>) -> Boundary {
        let written = timestamp
            .and_then(|ts| ts.as_str())
            .and_then(|ts| ts.parse::<DateTime<Utc>>().ok());
        // A cold read, replacement or truncation gives no ordering for undated rows.
        // An append first observed on a later scan comes after the previous scan.
        Boundary {
            after: written.or(self.scanned_at),
            turn: turn.map(str::to_owned),
        }
    }

    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    pub fn active(&self) -> bool {
        !matches!(self.activity, Activity::Finished | Activity::MetadataOnly)
    }

    pub fn owns_output(&self, task: &str) -> bool {
        self.pending_tasks.get(task) == Some(&true)
    }

    pub fn has_current_tasks(&self) -> bool {
        self.pending_tasks.values().any(|current| *current)
    }

    pub fn owns_output_path(&self, format: Format, task: &str, output: &Path) -> bool {
        self.owns_output(task) && (format != Format::Qoder || self.cli_tasks.qoder_paths.get(task).is_some_and(|(path, _)| path == output))
    }

    pub fn qoder_outputs(&self) -> impl Iterator<Item = (&Path, &str)> {
        self.cli_tasks.qoder_paths.iter().filter(|(task, _)| self.owns_output(task))
            .map(|(task, (path, _))| (path.as_path(), task.as_str()))
    }

    pub fn qoder_launch_at(&self, task: &str) -> Option<DateTime<Utc>> {
        let launch = self.cli_tasks.qoder_paths.get(task)?.1?;
        let origin = self.qoder_child_origin.as_ref()?.after?;
        (origin <= launch && Some(launch) <= self.scanned_at).then_some(origin)
    }

    pub fn allows_qoder_child(&self, launch: Option<DateTime<Utc>>) -> bool {
        !self.qoder_parent_closed && self.qoder_parent_boundary.as_ref().and_then(|b| b.after)
            .zip(launch).is_some_and(|(boundary, origin)| boundary <= origin)
    }

    fn antigravity_task<'a>(&self, receipt: &'a str) -> Option<&'a str> {
        let task = match receipt.split_once('/') {
            Some((session, task)) if self.id() == Some(session) => task,
            Some(_) => return None,
            None => receipt,
        };
        let number = task.strip_prefix("task-")?;
        (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())).then_some(task)
    }

    fn later(&self, b: &Boundary, hook: &HookState) -> bool {
        b.after
            .is_some_and(|t| t > hook.observed_at && Some(t) <= self.scanned_at)
    }

    // The rollout can miss a turn-start row entirely. An explicitly identified
    // abort still ends its own hook turn without touching another rollout turn.
    fn other_turn_ended(&self, hook: &HookState) -> bool {
        self.other_turn_end
            .as_ref()
            .is_some_and(|b| b.turn == hook.turn_id && self.later(b, hook))
    }

    pub fn finished(&self, hook: &HookState) -> bool {
        self.activity == Activity::Finished
            || self.end.is_some()
            || (self.other_turn_ended(hook)
                && !self.start.as_ref().is_some_and(|b| self.later(b, hook)))
    }

    pub fn supersedes(&self, hook: &HookState) -> bool {
        if !hook.active {
            return self.start.as_ref().is_some_and(|b| {
                self.later(b, hook)
                    && !matches!((&hook.turn_id, &b.turn), (Some(a), Some(b)) if a == b)
            });
        }
        // Antigravity only records CANCELED as a terminal boundary. A plain
        // planner reply can leave asynchronous jobs running (fullyIdle=false).
        self.other_turn_ended(hook)
            || self.end.as_ref().is_some_and(|b| {
                self.later(b, hook)
                    && !matches!((&hook.turn_id, &b.turn), (Some(a), Some(b)) if a != b)
            })
    }

    fn observe_antigravity(&mut self, row: AntigravityRecord<'_>) {
        let content = row.content.as_deref().unwrap_or_default();
        match (row.source, row.kind, row.status) {
            (Some("USER_EXPLICIT") | None, "USER_INPUT", Some("DONE") | None) => {
                // Another prompt can arrive while a previously launched command is still running.
                self.pending_tasks.values_mut().for_each(|current| *current = false);
                self.activity = Activity::Working;
                self.start = Some(self.boundary(row.timestamp.as_ref(), None));
                self.end = None;
            }
            (Some("SYSTEM_SDK"), "SYSTEM_MESSAGE", _) | (Some("SYSTEM"), "CHECKPOINT", _) => {
                if self.activity == Activity::Unknown {
                    self.activity = Activity::MetadataOnly;
                }
            }
            (Some("SYSTEM"), "SYSTEM_MESSAGE", Some("DONE")) => {
                // Only inspect the envelope. The message body may quote arbitrary sender IDs.
                let header = content
                    .split_once(" content=")
                    .map_or(content, |(header, _)| header);
                let sender = header
                    .split_ascii_whitespace()
                    .find_map(|field| field.strip_prefix("sender="))
                    .filter(|id| !id.is_empty());
                if let Some(sender) = sender {
                    self.pending_tasks.remove(self.antigravity_task(sender).unwrap_or(sender));
                    // The launch envelope identifies a worker's parent. Later replies can
                    // come from children or peers and must never change that relationship.
                    if matches!(self.activity, Activity::Unknown | Activity::MetadataOnly)
                        && row.step_index.is_none_or(|step| step <= 1)
                        && header.starts_with("[Message]")
                        && !sender.contains('/')
                        && self.id.as_deref() != Some(sender)
                    {
                        self.parent = Some(sender.to_owned());
                    }
                }
                self.activity = Activity::Working;
            }
            (Some("MODEL"), "GENERIC", Some("RUNNING")) => {
                // The launch row can quote a command before its native receipt.
                let receipt = content.lines().rev().find_map(|line| {
                    line.trim().strip_prefix("Tool is running as a background task with task id: ")
                        .and_then(|rest| rest.split_ascii_whitespace().next())
                });
                if let Some(id) = receipt.or_else(|| content.split_once("task id:")
                    .and_then(|(_, rest)| rest.split_ascii_whitespace().next())) {
                    let task = self.antigravity_task(id);
                    let current = self.pending_tasks.entry(task.unwrap_or(id).to_owned()).or_default();
                    *current |= task.is_some() && receipt.is_some();
                }
                self.activity = Activity::Working;
            }
            (Some("MODEL"), "PLANNER_RESPONSE", Some("CANCELED")) => {
                self.pending_tasks.clear();
                self.activity = Activity::Finished;
                self.end = Some(self.boundary(row.timestamp.as_ref(), None));
            }
            (Some("MODEL"), "PLANNER_RESPONSE", Some("DONE")) => {
                self.activity = if row.tool_calls.is_some_and(|calls| !calls.is_empty())
                    || !self.pending_tasks.is_empty()
                {
                    Activity::Working
                } else {
                    Activity::Finished
                };
            }
            (Some("MODEL"), "GENERIC", Some("DONE" | "ERROR"))
            | (Some("MODEL"), "PLANNER_RESPONSE", Some("ERROR"))
            | (Some("SYSTEM"), "ERROR_MESSAGE", Some("DONE")) => self.activity = Activity::Working,
            _ => {}
        }
    }

    fn observe(&mut self, format: Format, line: &[u8]) -> serde_json::Result<()> {
        match format {
            Format::WorkBuddy => {
                let row: BuddyRow = serde_json::from_slice(line)?;
                match row.kind {
                    "session-meta" => {
                        if let Some(id) = row.session_id {
                            self.id = Some(id.to_owned());
                        }
                        if self.activity == Activity::Unknown { self.activity = Activity::MetadataOnly; }
                    }
                    "message" if row.role == Some("user") && row.provider_data.as_ref().is_some_and(|p| p.background_task_notification) => {
                        super::cli_tasks::retire_notification(row.content, &mut self.pending_tasks);
                    }
                    "message" if row.role == Some("user") && !row.provider_data.as_ref().is_some_and(|p| p.is_meta) => {
                        self.cli_tasks.calls.clear();
                        self.pending_tasks.clear();
                        self.activity = Activity::Working;
                    }
                    "acp-terminal-state" | "turn-metrics" if row.source != Some("background-task") => {
                        self.cli_tasks.calls.clear();
                        if row.kind == "acp-terminal-state" && row.stop_reason != Some("end_turn") {
                            self.pending_tasks.clear();
                        }
                        self.activity = Activity::Finished;
                    }
                    "function_call" if self.activity != Activity::Finished => {
                        self.activity = Activity::Working;
                        if matches!(row.name, Some("Bash" | "PowerShell")) && let Some(id) = row.call_id {
                            self.cli_tasks.calls.insert(id.to_owned(), super::cli_tasks::ShellCall::Launch);
                        }
                    }
                    "function_call_result" if row.status == Some("completed")
                        && matches!(row.name, Some("Bash" | "PowerShell"))
                        && row.call_id.is_some_and(|id| self.cli_tasks.calls.remove(id).is_some()) => {
                        let task = row.provider_data.and_then(|data| data.tool_result)
                            .and_then(|raw| serde_json::from_str::<BuddyToolResult>(raw.get()).ok())
                            .and_then(|result| result.background_task);
                        if let Some(task) = task.filter(|task| task.status == "running" && super::cli_tasks::buddy_task_id(task.task_id)) {
                            self.pending_tasks.insert(task.task_id.to_owned(), true);
                        }
                    }
                    _ => {}
                }
            }
            Format::Codex => {
                let row: CodexRecord = serde_json::from_slice(line)?;
                // A paginated fork can contain copied parent turns before the
                // first ordinal assigned to the child's own history.
                if self.codex_history_start.is_some_and(|start| row.ordinal.is_none_or(|n| n < start)) {
                    return Ok(());
                }
                let Some(payload) = row.payload else {
                    return Ok(());
                };
                match row.kind {
                    // Both legacy and paginated forks can copy ancestor headers
                    // after the rollout's canonical first header.
                    "session_meta" if self.id.is_none() => {
                        if self.activity == Activity::Unknown {
                            self.activity = Activity::MetadataOnly;
                        }
                        self.id = payload.id.map(str::to_owned);
                        self.codex_history_start = payload.subagent_history_start_ordinal;
                        self.parent = payload
                            .source
                            .as_ref()
                            .and_then(|s| s.get("subagent"))
                            .and_then(|child| {
                                payload
                                    .parent_thread_id
                                    .or_else(|| {
                                        child
                                            .pointer("/thread_spawn/parent_thread_id")
                                            .and_then(|v| v.as_str())
                                    })
                                    .map(str::to_owned)
                            });
                    }
                    "event_msg" => match payload.kind {
                        Some("task_started" | "turn_started" | "user_message") => {
                            let turn = payload.turn_id.or_else(|| {
                                if payload.kind == Some("user_message")
                                    && self.activity == Activity::Working
                                {
                                    self.start.as_ref().and_then(|start| start.turn.as_deref())
                                } else {
                                    None
                                }
                            });
                            self.start = Some(self.boundary(row.timestamp.as_ref(), turn));
                            self.end = None;
                            self.other_turn_end = None;
                            self.activity = Activity::Working;
                        }
                        Some("task_complete" | "turn_complete" | "turn_aborted") => {
                            let current = self.start.as_ref().and_then(|b| b.turn.as_deref());
                            if !matches!((current, payload.turn_id), (Some(a), Some(b)) if a != b) {
                                self.activity = Activity::Finished;
                                self.end =
                                    Some(self.boundary(
                                        row.timestamp.as_ref(),
                                        payload.turn_id.or(current),
                                    ));
                            } else {
                                self.other_turn_end =
                                    Some(self.boundary(row.timestamp.as_ref(), payload.turn_id));
                            }
                        }
                        _ => {}
                    },
                    "response_item"
                        if matches!(self.activity, Activity::Unknown | Activity::MetadataOnly)
                            && matches!(
                                payload.kind,
                                Some("message" | "function_call" | "custom_tool_call")
                            ) =>
                    {
                        self.activity = Activity::Working;
                    }
                    _ => {}
                }
            }
            Format::Claude | Format::Qoder => {
                let row: Record = serde_json::from_slice(line)?;
                if self.id.is_none() {
                    self.id = row.session.map(str::to_owned);
                }
                if row.session.is_some() && row.session != self.id() { return Ok(()); }
                match row.kind {
                    "attachment" => {
                        if let Some(attachment) = row.attachment.and_then(|raw| serde_json::from_str::<QueuedNotification>(raw.get()).ok())
                            && attachment.kind == "queued_command" && (attachment.command_mode == Some("task-notification")
                                || attachment.origin.is_some_and(|origin| origin.kind == Some("task-notification"))) {
                            super::cli_tasks::retire_notification(attachment.prompt, &mut self.pending_tasks);
                        }
                    }
                    "user" if row.origin.as_ref().is_some_and(|origin| origin.kind == Some("task-notification")) => {
                        super::cli_tasks::retire_notification(row.message.as_ref().and_then(|m| m.content), &mut self.pending_tasks);
                    }
                    "user" if !row.meta && row.message.is_some() => {
                        if is_user_prompt(line) {
                            self.start = Some(self.boundary(row.timestamp.as_ref(), None));
                            if format == Format::Qoder {
                                self.qoder_parent_boundary = Some(self.boundary(row.timestamp.as_ref(), None));
                                self.qoder_parent_closed = false;
                                if row.sidechain && self.qoder_child_origin.is_none() {
                                    self.qoder_child_origin = Some(self.boundary(row.timestamp.as_ref(), None));
                                }
                            }
                            self.end = None;
                            self.pending_tasks.clear();
                            self.cli_tasks.qoder_paths.clear();
                            self.cli_tasks.calls.clear();
                        }
                        self.activity = Activity::Working;
                    }
                    "assistant" => {
                        if let Some(message) = &row.message {
                            self.activity = match message.stop_reason {
                                Some("end_turn" | "stop_sequence") => {
                                    self.end = self.pending_tasks.is_empty().then(|| self.boundary(row.timestamp.as_ref(), None));
                                    Activity::Finished
                                }
                                _ => Activity::Working,
                            };
                        }
                    }
                    "result" => {
                        self.activity = Activity::Finished;
                        self.end = Some(self.boundary(row.timestamp.as_ref(), None));
                        if format == Format::Qoder { self.qoder_parent_closed = true; }
                        self.pending_tasks.clear();
                    }
                    "system" if matches!(row.subtype, Some("task_notification" | "task_updated"))
                        && matches!(row.status, Some("completed" | "failed" | "stopped" | "killed"))
                        && let Some(id) = row.task_id => {
                            self.pending_tasks.remove(id);
                    }
                    "active-leaf"
                    | "last-prompt"
                    | "runtime-config"
                    | "ai-title"
                    | "workspace-directories"
                        if self.activity == Activity::Unknown =>
                    {
                        self.activity = Activity::MetadataOnly
                    }
                    _ => {}
                }
                if self.activity == Activity::Finished {
                    self.cli_tasks.calls.clear();
                } else if row.session.is_some() && !row.meta && matches!(row.kind, "user" | "assistant") {
                    let time = row.timestamp.as_ref().and_then(|value| value.as_str())
                        .and_then(|time| time.parse::<DateTime<Utc>>().ok());
                    self.cli_tasks.observe_call(format, row.kind, row.message.and_then(|m| m.content),
                        row.tool_result, &mut self.pending_tasks, time);
                }
            }
            Format::Antigravity => self.observe_antigravity(serde_json::from_slice(line)?),
        }
        Ok(())
    }

    fn refresh(
        &mut self,
        format: Format,
        path: &Path,
        meta: &Metadata,
        now: DateTime<Utc>,
    ) -> io::Result<()> {
        let modified = meta.modified()?;
        let size = meta.len();
        if self.inode == meta.ino() && self.size == size && self.modified == Some(modified) {
            self.scanned_at = Some(now);
            return Ok(());
        }
        let mut file = OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
        let opened = file.metadata()?;
        if !opened.is_file() || opened.ino() != meta.ino() || opened.dev() != meta.dev() {
            return Err(io::Error::other("transcript replaced during indexing"));
        }
        if self.inode != meta.ino() || size <= self.size {
            *self = Self::default();
        }
        if format == Format::Antigravity && self.id.is_none() {
            self.id = antigravity_id(path).map(str::to_owned);
        }
        if format == Format::WorkBuddy && self.id.is_none() {
            self.id = path.file_stem().and_then(|stem| stem.to_str()).map(str::to_owned);
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file.take(size - self.offset));
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            if self.observe(format, &line).is_err() && !line.ends_with(b"\n") {
                break; // Finish the partial record on the next append.
            }
            self.offset += n as u64;
        }
        self.inode = meta.ino();
        let sidechain_owner = (format == Format::Qoder && path.parent().and_then(Path::file_name).is_some_and(|dir| dir == "subagents")
            && path.file_stem().and_then(|stem| stem.to_str()).is_some_and(|stem| stem.starts_with("agent-")))
            .then(|| path.ancestors().nth(2)?.file_name()?.to_str()).flatten();
        if matches!(format, Format::Claude | Format::Qoder | Format::WorkBuddy)
            && sidechain_owner.or_else(|| path.file_stem().and_then(|stem| stem.to_str())) != self.id() {
            self.pending_tasks.clear();
            self.cli_tasks.calls.clear();
            self.cli_tasks.qoder_paths.clear();
        }
        self.size = size;
        self.modified = Some(modified);
        self.scanned_at = Some(now);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Transcripts(HashMap<PathBuf, Transcript>);

impl Transcripts {
    pub fn known_qoder_owners(&self, output: &Path) -> Vec<PathBuf> {
        self.0.iter().filter(|(_, log)| log.qoder_outputs().any(|(p, _)| p == output))
            .map(|(path, _)| path.clone()).collect()
    }

    /// Receipt hints can be historical, duplicated or from an earlier turn.
    /// Reconcile them against the current indexed transcript and parent turn.
    pub fn qoder_owner(
        &mut self,
        candidates: Vec<PathBuf>,
        base: &Path,
        files: &super::history::FileView<'_>,
        output: &Path,
        task: &str,
        now: DateTime<Utc>,
        retained: &mut HashSet<PathBuf>,
    ) -> Result<Option<PathBuf>, ()> {
        let mut owner = None;
        for path in candidates {
            if owner.as_ref() == Some(&path) { continue; }
            let Some(meta) = files.metadata(&path) else { continue };
            if !super::qoder_receipts::owned_primary(base, &path, meta).map_err(|_| ())? { continue; }
            retained.insert(path.clone());
            let log = self.inspect(Format::Qoder, &path, meta, now).ok_or(())?;
            if !log.owns_output_path(Format::Qoder, task, output) { continue; }
            if let Some(parent) = super::qoder_receipts::sidechain_parent(base, &path) {
                let launch = log.qoder_launch_at(task);
                let Some(meta) = files.metadata(&parent) else { continue };
                if !super::qoder_receipts::owned_primary(base, &parent, meta).map_err(|_| ())? { continue; }
                retained.insert(parent.clone());
                let log = self.inspect(Format::Qoder, &parent, meta, now).ok_or(())?;
                if !log.allows_qoder_child(launch) { continue; }
            }
            if owner.is_some() { return Ok(None); }
            owner = Some(path);
        }
        Ok(owner)
    }

    pub fn parent_supersedes(&self, path: &Path, hook: &HookState) -> bool {
        self.0.get(path).is_some_and(|parent| parent.supersedes(hook))
    }

    /// Unrecognized formats retain mtime-based protection.
    pub fn inspect(
        &mut self,
        format: Format,
        path: &Path,
        meta: &Metadata,
        now: DateTime<Utc>,
    ) -> Option<&Transcript> {
        if matches!(format, Format::Claude | Format::WorkBuddy)
            && !super::cli_tasks::is_session_log(format, path) {
            // Retain the configured freshness rule without reading auxiliary data.
            return Some(self.0.entry(path.to_owned()).or_default());
        }
        let log = self.0.entry(path.to_owned()).or_default();
        if log.refresh(format, path, meta, now).is_err() {
            self.0.remove(path);
            return None;
        }
        self.0.get(path)
    }

    pub fn parents<'a, 'p>(
        &self,
        format: Format,
        older_files: impl Iterator<Item = &'p PathBuf> + Clone,
        active_ids: impl Iterator<Item = &'a str>,
    ) -> HashMap<String, String> {
        let mut parents = HashMap::new();
        let mut pending: Vec<_> = active_ids.map(str::to_owned).collect();
        if pending.len() < 2 {
            return parents;
        }
        let mut known = HashSet::new();
        for (path, log) in &self.0 {
            if Format::for_directory(path) != Some(format) {
                continue;
            }
            if let Some(id) = &log.id {
                known.insert(id.clone());
                if let Some(parent) = &log.parent {
                    parents.insert(id.clone(), parent.clone());
                }
            }
        }
        pending.extend(parents.values().cloned());
        while let Some(id) = pending.pop() {
            if !known.insert(id.clone()) {
                continue;
            }
            // An official event can outlive its transcript's freshness window.
            // Read just the launch record to recover the relationship after a restart.
            let path = older_files.clone().find(|path| match format {
                Format::Antigravity => antigravity_id(path) == Some(id.as_str()),
                Format::Codex => path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| {
                        stem == id || stem.strip_suffix(&id).is_some_and(|s| s.ends_with('-'))
                    }),
                Format::Claude | Format::Qoder | Format::WorkBuddy => false,
            });
            let Some(file) = path.and_then(|p| File::open(p).ok()) else {
                continue;
            };
            let mut ancestor = Transcript::default();
            if format == Format::Antigravity {
                ancestor.id = Some(id.clone());
            }
            for line in BufReader::new(file).split(b'\n').map_while(Result::ok) {
                let _ = ancestor.observe(format, &line);
                // Codex puts its identity in the first row. Antigravity can emit
                // SDK metadata before its first message (the launch envelope).
                if format == Format::Codex
                    || matches!(ancestor.activity, Activity::Working | Activity::Finished)
                {
                    break;
                }
            }
            if ancestor.id.as_ref() == Some(&id)
                && let Some(parent) = ancestor.parent
            {
                pending.push(parent.clone());
                parents.insert(id, parent);
            }
        }
        parents
    }

    // Quiet sessions with an official hook still need a cursor to order a later
    // undated append against Stop. Consult the index only for already parsed logs.
    pub fn retain<'a>(
        &mut self,
        recent: &HashSet<PathBuf>,
        now: DateTime<Utc>,
        mut checkpoint: impl FnMut(&Path, &str) -> Option<&'a Metadata>,
    ) {
        self.0.retain(|path, log| {
            if recent.contains(path) { return true; }
            let Some(meta) = log.id.as_deref().and_then(|id| checkpoint(path, id)) else { return false };
            if log.inode == meta.ino() && log.size == meta.len() && log.modified == meta.modified().ok() {
                log.scanned_at = Some(now);
            }
            true
        });
    }
}
