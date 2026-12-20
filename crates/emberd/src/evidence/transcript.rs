//! Read turn boundaries and chat identities without retaining messages or tool output.
use super::antigravity::{self, Action};
use crate::hooks::HookState;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, de};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs::{File, Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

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
    #[serde(rename = "isApiErrorMessage", default)]
    api_error: bool,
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

// All windows start at launch. Allow a little time to flush a wake-up
// result, but a lost notification must never hold indefinitely.
const CODEX_CALL_WINDOW: Duration = Duration::from_secs(600);
const WAKE_BUFFER: Duration = Duration::from_secs(30);
pub(super) const SCHEDULED_WAIT_LIMIT: Duration = Duration::from_secs(3_600);

enum CodexCall {
    Tool(SystemTime),
    Sleep(CodexWait),
}

pub(super) struct ScheduledWait {
    start: SystemTime,
    window: Duration,
}

impl ScheduledWait {
    pub fn new(start: SystemTime, duration: Duration) -> Self {
        Self { start, window: duration.saturating_add(WAKE_BUFFER).min(SCHEDULED_WAIT_LIMIT) }
    }

    fn pending(&self, now: SystemTime) -> bool {
        now.duration_since(self.start).is_ok_and(|age| age <= self.window)
    }
}

struct CodexWait {
    timer: ScheduledWait,
    turn: Option<String>,
}

impl CodexWait {
    fn different_turn(&self, hook: &HookState) -> bool {
        matches!((&self.turn, &hook.turn_id), (Some(a), Some(b)) if a != b)
    }

    // A prompt hook may be the only evidence that a new turn began.
    // A later heartbeat from this very turn does not cancel its timer.
    fn replaced_by(&self, hook: &HookState) -> bool {
        if !hook.active { return false; }
        if self.turn.is_none() || hook.turn_id.is_none() {
            return hook.codex_boundary_at.is_some_and(|at| SystemTime::from(at) > self.timer.start);
        }
        self.different_turn(hook) && SystemTime::from(hook.observed_at) >= self.timer.start
    }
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
    call_id: Option<&'a str>,
    namespace: Option<&'a str>,
    name: Option<&'a str>,
    #[serde(borrow)]
    arguments: Option<&'a serde_json::value::RawValue>,
    parent_thread_id: Option<&'a str>,
    subagent_history_start_ordinal: Option<u64>,
    source: Option<serde_json::Value>,
}

impl CodexPayload<'_> {
    fn sleep_duration(&self) -> Option<Duration> {
        if (self.kind, self.namespace, self.name) != (Some("function_call"), Some("clock"), Some("sleep")) {
            return None;
        }
        // Arguments are JSON encoded inside a string. Decode only clock.sleep,
        // so unrelated tools can carry large or differently shaped arguments.
        #[derive(Deserialize)]
        struct Sleep { duration_ms: u64 }
        let args: String = serde_json::from_str(self.arguments?.get()).ok()?;
        let Sleep { duration_ms } = serde_json::from_str(&args).ok()?;
        (duration_ms > 0).then(|| Duration::from_millis(duration_ms))
    }
}

#[derive(Deserialize)]
struct Message<'a> {
    model: Option<&'a str>,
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
    created_at: Option<serde_json::Value>,
    timestamp: Option<serde_json::Value>,
    // May contain JSON escapes. Discard message text after processing this row.
    content: Option<String>,
    #[serde(borrow)]
    tool_calls: Option<Vec<&'a serde_json::value::RawValue>>,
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
    codex_calls: HashMap<String, CodexCall>,
    // Older tasks can keep a planner reply open, but their output cannot
    // renew a later turn that is waiting for input or approval.
    pending_tasks: HashMap<String, bool>,
    schedules: VecDeque<Option<Duration>>,
    cli_tasks: super::cli_tasks::CliTasks,
    qoder_parent_closed: bool,
    qoder_child_origin: Option<Boundary>,
    qoder_child_progress: Option<DateTime<Utc>>,
    qoder_assistant_work: Option<DateTime<Utc>>,
    qoder_failure: Option<QoderFailure>,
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

struct QoderFailure {
    at: DateTime<Utc>,
    // If this failure's root turn continued, remember its start and the proving step
    // even after the user sends another prompt. No per-turn history is retained.
    continuation: Option<(DateTime<Utc>, DateTime<Utc>)>,
    failed_child_receipt: Option<DateTime<Utc>>,
}

impl QoderFailure {
    fn new(at: DateTime<Utc>) -> Self {
        Self { at, continuation: None, failed_child_receipt: None }
    }
}

fn row_time(timestamp: Option<&serde_json::Value>) -> Option<DateTime<Utc>> {
    timestamp?.as_str()?.parse().ok()
}

// An in-place rewrite can grow a log while moving the previous cursor
// inside a JSON record. Accept a separator on either side because the
// previous last record may have been complete without a trailing newline.
fn at_line_boundary(file: &File, offset: u64) -> io::Result<bool> {
    if offset == 0 { return Ok(true); }
    let mut edge = [0; 2];
    file.read_exact_at(&mut edge, offset - 1)?;
    Ok(edge.contains(&b'\n'))
}

impl Transcript {
    fn boundary(&self, timestamp: Option<&serde_json::Value>, turn: Option<&str>) -> Boundary {
        // A cold read, replacement or truncation gives no ordering for undated rows.
        // An append first observed on a later scan comes after the previous scan.
        Boundary {
            after: row_time(timestamp).or(self.scanned_at),
            turn: turn.map(str::to_owned),
        }
    }

    pub fn id(&self) -> Option<&str> {
        self.id.as_deref()
    }

    pub fn active(&self) -> bool {
        !matches!(self.activity, Activity::Finished | Activity::MetadataOnly)
    }

    pub fn waiting(&self, now: SystemTime, hook: Option<&HookState>) -> bool {
        if self.cli_tasks.waits.is_empty() { return false; }
        let stop = hook.and_then(|event| match event.tool.as_str() {
            // A normal Qoder Stop ends the reply, not a background Monitor.
            "qoder" => self.qoder_fence(event),
            "antigravity" if !event.active => Some(event.observed_at),
            _ => None,
        }).map(SystemTime::from);
        self.cli_tasks.waits.values().any(|wait| wait.pending(now) && Some(wait.start) > stop)
    }

    pub fn guards_wait(&self, now: DateTime<Utc>, stop: DateTime<Utc>) -> bool {
        self.cli_tasks.waits.values().any(|wait| wait.start <= stop.into() && wait.pending(now.into()))
    }

    pub fn codex_call_pending(&self, now: SystemTime, hook: Option<&HookState>, allow_ordinary: bool) -> bool {
        self.activity == Activity::Working && self.codex_calls.values().any(|call| match call {
            CodexCall::Tool(start) => allow_ordinary
                && now.duration_since(*start).is_ok_and(|age| age <= CODEX_CALL_WINDOW),
            CodexCall::Sleep(wait) => wait.timer.pending(now) && !hook.is_some_and(|h| wait.replaced_by(h)),
        })
    }

    pub fn needs_codex_boundary(&self, now: SystemTime, hook: &HookState) -> bool {
        // A partial last line may be the very call this hook interrupted.
        if self.offset < self.size { return true; }
        if !hook.active && self.supersedes(hook) { return false; }
        self.codex_calls.values().any(|call| {
            let CodexCall::Sleep(wait) = call else { return false };
            wait.timer.pending(now) && (!hook.active || wait.replaced_by(hook))
        })
    }

    fn observe_codex_response(&mut self, payload: CodexPayload<'_>, timestamp: Option<&serde_json::Value>,
                              undated: &mut HashSet<String>) {
        let current = self.start.as_ref().and_then(|b| b.turn.as_deref());
        if self.activity == Activity::Finished
            || matches!((current, payload.turn_id), (Some(a), Some(b)) if a != b) {
            return;
        }
        let id = payload.call_id.filter(|id| !id.trim().is_empty());
        match payload.kind {
            Some("function_call" | "custom_tool_call") => {
                self.activity = Activity::Working;
                let Some(id) = id else { return };
                // A scheduled wake needs an explicit timestamp.
                let Some(start) = row_time(timestamp).map(SystemTime::from) else {
                    undated.insert(id.to_owned());
                    return;
                };
                self.codex_calls.entry(id.to_owned()).or_insert_with(|| match payload.sleep_duration() {
                    Some(duration) => CodexCall::Sleep(CodexWait {
                        timer: ScheduledWait::new(start, duration), turn: current.or(payload.turn_id).map(str::to_owned),
                    }),
                    None => CodexCall::Tool(start),
                });
            }
            Some("function_call_output" | "custom_tool_call_output") => {
                if let Some(id) = id {
                    undated.remove(id);
                    self.codex_calls.remove(id);
                }
            }
            _ => {
                undated.clear();
                if payload.kind == Some("message") { self.activity = Activity::Working; }
            }
        }
    }

    pub fn owns_output(&self, task: &str) -> bool {
        self.pending_tasks.get(task) == Some(&true)
    }

    pub fn has_current_tasks(&self) -> bool {
        self.pending_tasks.values().any(|current| *current)
    }

    pub fn owns_output_path(&self, format: Format, task: &str, output: &Path) -> bool {
        self.owns_output(task) && (format != Format::Qoder || self.cli_tasks.qoder_paths.get(task).is_some_and(|shell| shell.output == output))
    }

    pub fn qoder_outputs(&self) -> impl Iterator<Item = (&Path, &str)> {
        self.cli_tasks.qoder_paths.iter().filter(|(task, _)| self.owns_output(task))
            .map(|(task, shell)| (shell.output.as_path(), task.as_str()))
    }

    pub fn qoder_shell(&self, task: &str) -> Option<&super::cli_tasks::QoderShell> {
        self.cli_tasks.qoder_paths.get(task).filter(|_| self.owns_output(task))
    }

    pub fn qoder_turn_after(&self, fence: DateTime<Utc>) -> bool {
        self.cli_tasks.qoder_turn_start.is_some_and(|turn| turn > fence && Some(turn) <= self.scanned_at)
    }

    pub fn qoder_shell_after(&self, task: &str, fence: DateTime<Utc>) -> bool {
        self.cli_tasks.qoder_turn_start.zip(self.qoder_shell(task).and_then(|s| s.backgrounded))
            .is_some_and(|(turn, time)| turn > fence && turn <= time && Some(time) <= self.scanned_at)
    }

    pub fn qoder_launch_at(&self, task: &str) -> Option<DateTime<Utc>> {
        let launch = self.cli_tasks.qoder_paths.get(task)?.backgrounded?;
        let origin = self.qoder_child_started_at()?;
        (origin <= launch && Some(launch) <= self.scanned_at).then_some(origin)
    }

    pub fn allows_qoder_child(&self, launch: Option<DateTime<Utc>>) -> bool {
        !self.qoder_parent_closed && self.cli_tasks.qoder_turn_start
            .zip(launch).is_some_and(|(boundary, origin)| boundary <= origin)
    }

    pub fn has_qoder_agents(&self) -> bool {
        !self.qoder_parent_closed && !self.cli_tasks.qoder_agents.is_empty()
    }

    pub fn owns_qoder_agent(&self, agent: &str, after_hard_stop: Option<DateTime<Utc>>) -> bool {
        let Some(launch) = self.cli_tasks.qoder_agents.get(agent) else { return false };
        !self.qoder_parent_closed && after_hard_stop.is_none_or(|fence| {
            launch.parent_turn.zip(launch.time).is_some_and(|(start, launched)| {
                start > fence && launched >= start && Some(launched) <= self.scanned_at
            })
        })
    }

    pub fn qoder_recorded_dispatch(&self) -> bool { self.cli_tasks.qoder_recorded_dispatch }

    pub fn qoder_agents(&self, fence: Option<DateTime<Utc>>) -> impl Iterator<Item = &str> {
        self.cli_tasks.qoder_agents.keys().map(String::as_str)
            .filter(move |agent| self.owns_qoder_agent(agent, fence))
    }

    pub fn has_guarded_qoder_agents(&self, hard_stop: DateTime<Utc>) -> bool {
        self.cli_tasks.qoder_agents.keys().any(|agent| !self.owns_qoder_agent(agent, Some(hard_stop)))
    }

    pub fn qoder_child_started_at(&self) -> Option<DateTime<Utc>> {
        self.qoder_child_origin.as_ref()?.after
    }

    pub fn qoder_waits_for_agent(&self, child_origin: Option<DateTime<Utc>>, hard_stop: Option<DateTime<Utc>>) -> bool {
        let Some(prompt) = self.cli_tasks.qoder_turn_start else { return false };
        let Some(origin) = child_origin else { return false };
        self.activity == Activity::Working && !self.qoder_parent_closed
            && hard_stop.is_none_or(|stop| prompt > stop) && Some(origin) <= self.scanned_at
            && self.cli_tasks.calls.values().any(|call| matches!(
                call, super::cli_tasks::NativeCall::Agent(Some(started)) if prompt <= *started && *started <= origin
            ))
    }

    pub fn qoder_child_progress(&self) -> Option<DateTime<Utc>> {
        if self.activity == Activity::Working { self.qoder_child_progress } else { None }
    }

    // A bare StopFailure may come from a child sharing this session ID. Only a
    // real assistant step in the same root turn can disprove that boundary.
    fn continued_after_qoder_failure(&self, hook: &HookState) -> bool {
        let Some(failure) = &self.qoder_failure else { return false };
        let Some((start, work)) = failure.continuation else { return false };
        !self.qoder_parent_closed && Some(failure.at) == hook.qoder_failure_at && Some(work) <= self.scanned_at
            && hook.last_qoder_hard_stop().is_none_or(|stop| start > stop)
    }

    pub fn qoder_fence(&self, hook: &HookState) -> Option<DateTime<Utc>> {
        let unresolved = hook.qoder_failure_at.filter(|_| !self.continued_after_qoder_failure(hook));
        hook.last_qoder_hard_stop().max(unresolved)
    }

    pub fn qoder_assistant_work(&self) -> Option<DateTime<Utc>> {
        (self.activity == Activity::Working).then_some(self.qoder_assistant_work).flatten()
            .filter(|time| Some(*time) <= self.scanned_at)
    }

    pub fn qoder_worker_fence(&self, hook: &HookState, work: Option<DateTime<Utc>>) -> Option<DateTime<Utc>> {
        if let (Some(failure), Some(work)) = (&self.qoder_failure, work)
            && Some(failure.at) == hook.qoder_failure_at && work > failure.at
            && failure.failed_child_receipt.is_some_and(|receipt| Some(receipt) <= self.scanned_at)
        {
            // The root retired a known failed agent, while a different, still-owned
            // worker advanced. Neither the foreground nor unrelated workers inherit this proof.
            return hook.last_qoder_hard_stop();
        }
        self.qoder_fence(hook)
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
            // A dated wait in a different turn can prove ordering even if
            // task_started was undated on a cold read.
            if hook.tool == "codex" && self.codex_calls.values().any(|call| {
                matches!(call, CodexCall::Sleep(wait) if wait.different_turn(hook)
                    && wait.timer.start > hook.observed_at.into() && Some(wait.timer.start) <= self.scanned_at.map(Into::into))
            }) {
                return true;
            }
            if !hook.qoder_turn_stop && hook.qoder_failure_at == Some(hook.observed_at)
                && self.continued_after_qoder_failure(hook) {
                return true;
            }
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
        let timestamp = row.created_at.as_ref().or(row.timestamp.as_ref());
        if matches!(row.kind, "PLANNER_RESPONSE" | "USER_INPUT" | "ERROR_MESSAGE") {
            self.schedules.clear();
        }
        match (row.source, row.kind, row.status) {
            (Some("USER_EXPLICIT") | None, "USER_INPUT", Some("DONE") | None) => {
                // Another prompt can arrive while a previously launched command is still running.
                self.pending_tasks.values_mut().for_each(|current| *current = false);
                self.activity = Activity::Working;
                self.start = Some(self.boundary(timestamp, None));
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
                    let task = self.antigravity_task(sender).unwrap_or(sender);
                    self.pending_tasks.remove(task);
                    self.cli_tasks.waits.remove(task);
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
                let receipt = antigravity::receipt(content);
                if let Some((id, true)) = receipt
                    && let Some(Some(duration)) = self.schedules.pop_front()
                    && id.contains('/')
                    && let Some(task) = self.antigravity_task(id)
                    && let Some(start) = row_time(timestamp)
                {
                    self.cli_tasks.waits.insert(task.to_owned(), ScheduledWait::new(start.into(), duration));
                } else if let Some(id) = receipt.map(|(id, _)| id).or_else(|| content.split_once("task id:")
                    .and_then(|(_, rest)| rest.split_ascii_whitespace().next())) {
                    let task = self.antigravity_task(id);
                    let current = self.pending_tasks.entry(task.unwrap_or(id).to_owned()).or_default();
                    *current |= task.is_some() && receipt.is_some();
                }
                self.activity = Activity::Working;
            }
            (Some("MODEL"), "PLANNER_RESPONSE", Some("CANCELED")) => {
                self.pending_tasks.clear();
                self.cli_tasks.waits.clear();
                self.activity = Activity::Finished;
                self.end = Some(self.boundary(timestamp, None));
            }
            (Some("MODEL"), "PLANNER_RESPONSE", Some("DONE")) => {
                let calls = row.tool_calls.unwrap_or_default();
                for action in calls.iter().filter_map(|raw| antigravity::action(raw)) {
                    match action {
                        Action::Schedule(duration) => self.schedules.push_back(duration),
                        Action::Kill(id) => {
                            if let Some(task) = self.antigravity_task(id) {
                                self.cli_tasks.waits.remove(task);
                                self.pending_tasks.remove(task);
                            }
                        }
                    }
                }
                self.activity = if !calls.is_empty() || !self.pending_tasks.is_empty() {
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

    fn observe(&mut self, format: Format, line: &[u8], sidechain_owner: Option<&str>,
               undated: &mut HashSet<String>) -> serde_json::Result<()> {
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
                        self.cli_tasks.retire_notification(format, row.content, &mut self.pending_tasks);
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
                            self.cli_tasks.calls.insert(id.to_owned(), super::cli_tasks::NativeCall::Shell(None));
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
                if row.kind != "response_item" || row.payload.is_none() || row.timestamp.is_some() {
                    undated.clear();
                }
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
                            // Steering can append a user message while the same tool is running.
                            let current = self.start.as_ref().and_then(|b| b.turn.as_deref());
                            let steering = payload.kind == Some("user_message") && self.activity == Activity::Working;
                            let turn = payload.turn_id.or(if steering { current } else { None });
                            if !steering || turn != current { self.codex_calls.clear(); }
                            self.start = Some(self.boundary(row.timestamp.as_ref(), turn));
                            self.end = None;
                            self.other_turn_end = None;
                            self.activity = Activity::Working;
                        }
                        Some("task_complete" | "turn_complete" | "turn_aborted") => {
                            let current = self.start.as_ref().and_then(|b| b.turn.as_deref());
                            if !matches!((current, payload.turn_id), (Some(a), Some(b)) if a != b) {
                                self.codex_calls.clear();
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
                    "response_item" => self.observe_codex_response(payload, row.timestamp.as_ref(), undated),
                    _ => {}
                }
            }
            Format::Claude | Format::Qoder => {
                let row: Record = serde_json::from_slice(line)?;
                let notification = row.origin.as_ref().is_some_and(|o| o.kind == Some("task-notification"));
                if format == Format::Qoder {
                    let callback = notification || matches!(row.kind, "attachment" | "system");
                    if row.session.is_none() || sidechain_owner.is_some_and(|owner| Some(owner) != row.session)
                        || (row.sidechain != sidechain_owner.is_some() && !(sidechain_owner.is_some() && callback))
                    {
                        if self.activity == Activity::Unknown { self.activity = Activity::MetadataOnly; }
                        return Ok(());
                    }
                    // SubagentStop may veto a model's end_turn. Only a later
                    // assistant step can resume it; a delayed tool result cannot.
                    if sidechain_owner.is_some() && self.activity == Activity::Finished && !callback && row.kind != "result" {
                        let paused = self.end.as_ref().and_then(|end| end.after);
                        let step = self.boundary(row.timestamp.as_ref(), None).after;
                        let resumed = !self.qoder_parent_closed && !row.meta && row.kind == "assistant"
                            && paused.is_none_or(|paused| step.is_some_and(|step| step > paused))
                            && row.message.as_ref().is_some_and(|m| {
                                !matches!(m.stop_reason, Some("end_turn" | "stop_sequence"))
                                    && super::cli_tasks::qoder_work_row("assistant", m.content)
                            });
                        if !resumed { return Ok(()); }
                    }
                }
                if self.id.is_none() {
                    self.id = row.session.map(str::to_owned);
                }
                if row.session.is_some() && row.session != self.id() { return Ok(()); }
                if format == Format::Qoder && row.kind == "assistant"
                    && (row.api_error || row.message.as_ref().is_some_and(|m| m.model == Some("<synthetic>"))) {
                    self.qoder_child_progress = None;
                    self.qoder_assistant_work = None;
                    if sidechain_owner.is_some() {
                        self.activity = Activity::Finished;
                        self.end = Some(self.boundary(row.timestamp.as_ref(), None));
                    } else if self.activity == Activity::Unknown {
                        self.activity = Activity::MetadataOnly;
                    }
                    return Ok(());
                }
                let prompt = row.kind == "user" && !row.meta && row.message.is_some()
                    && !notification
                    && is_user_prompt(line);
                if format == Format::Qoder && self.qoder_parent_closed && !prompt { return Ok(()); }
                if format == Format::Qoder && !row.meta
                    && !notification && row.kind == "assistant"
                    && let Some(msg) = &row.message
                    && !matches!(msg.stop_reason, Some("end_turn" | "stop_sequence"))
                    && super::cli_tasks::qoder_work_row(row.kind, msg.content)
                    && let Some(time) = row.timestamp.as_ref().and_then(|t| t.as_str())
                        .and_then(|t| t.parse::<DateTime<Utc>>().ok())
                {
                    self.qoder_assistant_work = Some(time);
                    if sidechain_owner.is_none() && let Some(failure) = &mut self.qoder_failure
                        && let Some(start) = self.cli_tasks.qoder_turn_start
                        && start <= failure.at && failure.at < time
                        && failure.continuation.is_none_or(|(_, seen)| time < seen)
                    {
                        failure.continuation = Some((start, time));
                    }
                }
                if sidechain_owner.is_some() && row.sidechain && !row.meta && self.qoder_child_origin.is_some()
                    && !notification
                    && super::cli_tasks::qoder_work_row(row.kind, row.message.as_ref().and_then(|m| m.content))
                {
                    self.qoder_child_progress = self.boundary(row.timestamp.as_ref(), None).after;
                }
                match row.kind {
                    "attachment" => {
                        if let Some(attachment) = row.attachment.and_then(|raw| serde_json::from_str::<QueuedNotification>(raw.get()).ok())
                            && attachment.kind == "queued_command" && (attachment.command_mode == Some("task-notification")
                                || attachment.origin.is_some_and(|origin| origin.kind == Some("task-notification"))) {
                            self.retire_notification(format, attachment.prompt, row.timestamp.as_ref());
                        }
                    }
                    "user" if notification => {
                        self.retire_notification(format, row.message.as_ref().and_then(|m| m.content), row.timestamp.as_ref());
                    }
                    "user" if !row.meta && row.message.is_some() => {
                        if prompt {
                            self.start = Some(self.boundary(row.timestamp.as_ref(), None));
                            if format == Format::Qoder {
                                self.cli_tasks.qoder_turn_start = self.boundary(row.timestamp.as_ref(), None).after;
                                self.qoder_parent_closed = false;
                                if row.sidechain && self.qoder_child_origin.is_none()
                                    && row.message.as_ref().and_then(|m| m.content)
                                        .is_some_and(|raw| raw.get() != "\"\"")
                                {
                                    let start = self.boundary(row.timestamp.as_ref(), None);
                                    self.qoder_child_progress = start.after;
                                    self.qoder_child_origin = Some(start);
                                }
                            }
                            self.end = None;
                            self.pending_tasks.clear();
                            self.cli_tasks.qoder_paths.clear();
                            self.cli_tasks.waits.clear();
                            self.cli_tasks.calls.clear();
                        }
                        self.activity = Activity::Working;
                    }
                    "assistant" => {
                        if let Some(message) = &row.message {
                            self.activity = match message.stop_reason {
                                Some("end_turn" | "stop_sequence") => {
                                    self.end = (sidechain_owner.is_some() || self.pending_tasks.is_empty()).then(|| self.boundary(row.timestamp.as_ref(), None));
                                    Activity::Finished
                                }
                                _ => Activity::Working,
                            };
                        }
                    }
                    "result" => {
                        self.activity = Activity::Finished;
                        self.end = Some(self.boundary(row.timestamp.as_ref(), None));
                        if format == Format::Qoder {
                            self.qoder_parent_closed = true;
                            self.cli_tasks.waits.clear();
                            self.cli_tasks.clear_qoder_agents();
                        }
                        self.pending_tasks.clear();
                    }
                    "system" if matches!(row.subtype, Some("task_notification" | "task_updated"))
                        && (matches!(row.status, Some("completed" | "failed" | "stopped" | "killed"))
                            || (format == Format::Qoder && row.status == Some("cancelled")))
                        && let Some(id) = row.task_id => {
                            self.pending_tasks.remove(id);
                            self.cli_tasks.waits.remove(id);
                            if format == Format::Qoder { self.cli_tasks.retire_qoder_agent(Some(id), None); }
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
                } else if row.session.is_some() && !row.meta && !notification && matches!(row.kind, "user" | "assistant") {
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

    fn retire_notification(&mut self, format: Format, content: Option<&serde_json::value::RawValue>,
                           timestamp: Option<&serde_json::Value>) {
        if let Some(launch) = self.cli_tasks.retire_notification(format, content, &mut self.pending_tasks)
            && let Some(failure) = self.qoder_failure.as_mut()
            && let Some(at) = timestamp.and_then(|v| v.as_str()).and_then(|t| t.parse().ok())
            && launch <= failure.at && failure.at <= at
            && failure.failed_child_receipt.is_none_or(|old| at < old)
        {
            failure.failed_child_receipt = Some(at);
        }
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
            self.cli_tasks.resolve_stopped_tasks(path, now);
            self.scanned_at = Some(now);
            return Ok(());
        }
        let mut file = OpenOptions::new().read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(path)?;
        let opened = file.metadata()?;
        if !opened.is_file() || opened.ino() != meta.ino() || opened.dev() != meta.dev() {
            return Err(io::Error::other("transcript replaced during indexing"));
        }
        if self.inode != meta.ino() || size <= self.size || !at_line_boundary(&file, self.offset)? {
            let failure = self.qoder_failure.as_ref().map(|f| f.at);
            *self = Self::default();
            self.qoder_failure = failure.map(QoderFailure::new);
        }
        if format == Format::Antigravity && self.id.is_none() {
            self.id = antigravity_id(path).map(str::to_owned);
        }
        if format == Format::WorkBuddy && self.id.is_none() {
            self.id = path.file_stem().and_then(|stem| stem.to_str()).map(str::to_owned);
        }
        let sidechain_owner = (format == Format::Qoder && path.parent().and_then(Path::file_name).is_some_and(|dir| dir == "subagents")
            && path.file_stem().and_then(|stem| stem.to_str()).is_some_and(|stem| stem.starts_with("agent-")))
            .then(|| path.ancestors().nth(2)?.file_name()?.to_str()).flatten();
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file.take(size - self.offset));
        let mut line = Vec::new();
        // Only the trailing batch of undated tools can use this write's mtime.
        // Match parallel results before committing the still-open calls.
        let mut undated = HashSet::new();
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            if self.observe(format, &line, sidechain_owner, &mut undated).is_err() {
                undated.clear();
                if !line.ends_with(b"\n") { break; } // Finish the partial record on the next append.
            }
            self.offset += n as u64;
        }
        for id in undated {
            self.codex_calls.entry(id).or_insert(CodexCall::Tool(modified));
        }
        self.inode = meta.ino();
        if matches!(format, Format::Claude | Format::Qoder | Format::WorkBuddy)
            && sidechain_owner.or_else(|| path.file_stem().and_then(|stem| stem.to_str())) != self.id() {
            self.pending_tasks.clear();
            self.cli_tasks.calls.clear();
            self.cli_tasks.qoder_paths.clear();
            self.cli_tasks.waits.clear();
            self.cli_tasks.clear_qoder_agents();
        } else if format == Format::Qoder {
            self.cli_tasks.resolve_stopped_tasks(path, now);
        }
        self.size = size;
        self.modified = Some(modified);
        self.scanned_at = Some(now);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Transcripts {
    logs: HashMap<PathBuf, Transcript>,
    failures: HashMap<String, DateTime<Utc>>,
}

/// All readers in one evaluation share the same observation time and cache retention set.
pub(super) struct TranscriptScan<'a> {
    pub logs: &'a mut Transcripts,
    pub now: DateTime<Utc>,
    pub recent: HashSet<PathBuf>,
}

impl Transcripts {
    pub fn scan(&mut self, now: DateTime<Utc>) -> TranscriptScan<'_> {
        TranscriptScan { logs: self, now, recent: HashSet::new() }
    }

    pub fn track_qoder_failure(&mut self, hook: &HookState) {
        if hook.tool == "qoder" && let Some(at) = hook.qoder_failure_at {
            self.failures.insert(hook.session_id.clone(), at);
        }
    }

    pub fn track_qoder_failures(&mut self, hooks: &[HookState]) {
        self.failures.clear();
        for hook in hooks { self.track_qoder_failure(hook); }
    }
    pub fn cached(&self, path: &Path) -> Option<&Transcript> { self.logs.get(path) }

    pub fn quiet_shell_outputs(&self) -> impl Iterator<Item = &Path> {
        self.logs.values().flat_map(|log| log.cli_tasks.qoder_paths.iter().filter_map(|(task, shell)| {
            (log.owns_output(task) && shell.process.as_ref().is_some_and(|p| p.candidate())).then_some(shell.output.as_path())
        }))
    }

    pub fn known_qoder_owners(&self) -> HashMap<PathBuf, Vec<PathBuf>> {
        let mut owners: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        for (path, log) in &self.logs {
            for (output, _) in log.qoder_outputs() {
                owners.entry(output.to_owned()).or_default().push(path.clone());
            }
        }
        owners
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
            return Some(self.logs.entry(path.to_owned()).or_default());
        }
        let log = self.logs.entry(path.to_owned()).or_default();
        if format == Format::Qoder {
            let failure = path.file_stem().and_then(|id| id.to_str()).and_then(|id| self.failures.get(id)).copied();
            if failure != log.qoder_failure.as_ref().map(|f| f.at) {
                // An out-of-order failure may refer to a turn already parsed. Replay
                // this root once for that boundary, then resume incremental reads.
                if failure.is_some_and(|f| log.scanned_at.is_some_and(|scanned| f <= scanned)) {
                    *log = Transcript::default();
                }
                log.qoder_failure = failure.map(QoderFailure::new);
            }
        }
        if log.refresh(format, path, meta, now).is_err() {
            self.logs.remove(path);
            return None;
        }
        self.logs.get(path)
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
        for (path, log) in &self.logs {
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
                let _ = ancestor.observe(format, &line, None, &mut HashSet::new());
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
        self.logs.retain(|path, log| {
            if recent.contains(path) { return true; }
            let Some(meta) = log.id.as_deref().and_then(|id| checkpoint(path, id)) else { return false };
            if log.inode == meta.ino() && log.size == meta.len() && log.modified == meta.modified().ok() {
                log.scanned_at = Some(now);
            }
            true
        });
    }
}

#[cfg(test)]
mod qoder_tests {
    use super::*;
    use serde_json::{Value, json};

    fn append(log: &mut Transcript, row: Value, worker: Option<&str>) {
        log.observe(Format::Qoder, row.to_string().as_bytes(), worker, &mut HashSet::new()).unwrap();
    }

    fn call(name: &str, id: &str) -> Value {
        json!({"type":"assistant","sessionId":"chat","message":{"content":[{"type":"tool_use","id":id,"name":name}]}})
    }

    fn receipt(id: &str, result: Value) -> Value {
        json!({"type":"user","sessionId":"chat","message":{"content":[{"type":"tool_result","tool_use_id":id}]},
               "toolUseResult":result})
    }

    fn launch(agent: &str) -> Value {
        json!({"isAsync":true,"status":"async_launched","agentId":agent})
    }

    fn notify(log: &mut Transcript, text: &str) {
        let row = json!({"type":"user","isMeta":true,"sessionId":"chat","origin":{"kind":"task-notification"},
            "message":{"role":"user","content":text}});
        log.observe(Format::Qoder, row.to_string().as_bytes(), None, &mut HashSet::new()).unwrap();
    }

    #[test]
    fn qoder_notification_ignores_quoted_result() {
        let mut log = Transcript::default();
        log.pending_tasks.insert("b12345678".into(), true);
        notify(&mut log, "<task-notification><result>quoted <task-id>b12345678</task-id><status>completed</status></result></task-notification>");
        assert!(log.owns_output("b12345678"), "quoted tool output cannot complete a task");
    }

    #[test]
    fn prefixed_qoder_notification_retires_shell() {
        let mut log = Transcript::default();
        log.pending_tasks.insert("b12345678".into(), true);
        notify(&mut log, "[SYSTEM NOTIFICATION - NOT USER INPUT]\nThis is an automated background-task event, NOT a message from the user.\nDo NOT interpret this as user acknowledgement, confirmation, or response to any pending question.\n\n<task-notification>\n<task-id>b12345678</task-id>\n<status>completed</status>\n<summary>Done</summary>\n</task-notification>");
        assert!(!log.owns_output("b12345678"), "Qoder's native notification retires the shell");
    }

    #[test]
    fn qoder_result_closes_parent_until_an_actual_new_prompt() {
        let mut log = Transcript::default();
        for row in [
            json!({"type":"result","sessionId":"chat"}),
            json!({"type":"user","sessionId":"chat","message":{"content":[{"type":"tool_result","tool_use_id":"late"}]}}),
        ] {
            log.observe(Format::Qoder, row.to_string().as_bytes(), None, &mut HashSet::new()).unwrap();
        }
        assert!(!log.active());
    }

    #[test]
    fn qoder_agent_ownership_requires_correlated_native_success() {
        let mut log = Transcript::default();
        append(&mut log, receipt("missing", launch("a0")), None);
        append(&mut log, call("Read", "read"), None);
        append(&mut log, receipt("read", launch("a1")), None);
        for (result, failed) in [
            (launch("a2"), true), (launch("../a3"), false),
            (json!({"isAsync":false,"status":"async_launched","agentId":"a4"}), false),
            (json!({"isAsync":true,"status":"completed","agentId":"a5"}), false),
        ] {
            append(&mut log, call("Agent", "call"), None);
            let mut row = receipt("call", result);
            row["message"]["content"][0]["is_error"] = json!(failed);
            append(&mut log, row, None);
        }
        append(&mut log, call("Agent", ""), None);
        append(&mut log, receipt("", launch("emptyCall")), None);
        assert!(!log.has_qoder_agents(), "an empty call id cannot correlate a launch");

        append(&mut log, call("Agent", "call"), None);
        let mut other = receipt("call", launch("other"));
        other["sessionId"] = json!("another-session");
        append(&mut log, other, None);
        append(&mut log, receipt("call", launch("worker")), None);
        assert!(log.owns_qoder_agent("worker", None));
        assert!(!log.owns_qoder_agent("other", None));
        append(&mut log, json!({"type":"assistant","sessionId":"chat","message":{"stop_reason":"end_turn"}}), None);
        assert!(!log.active());
        assert!(!log.has_current_tasks(), "an agent receipt cannot stand in for shell progress");
    }

    #[test]
    fn scoped_qoder_notification_retires_only_the_named_agent() {
        let mut log = Transcript::default();
        for id in ["first", "second"] {
            append(&mut log, call("Agent", id), None);
            append(&mut log, receipt(id, launch(id)), None);
        }
        let envelope = "<task-notification><task-id>a345496839cbb8529</task-id><agent-id>first</agent-id><status>completed</status><summary><agent-id>second</agent-id></summary></task-notification>";
        notify(&mut log, &format!("Quoted: {envelope}"));
        let attachment = |prompt: &str, mode: &str| json!({"type":"attachment","sessionId":"chat",
            "attachment":{"type":"queued_command","commandMode":mode,"prompt":prompt}});
        append(&mut log, attachment(envelope, "prompt"), None);
        assert!(log.owns_qoder_agent("first", None));
        let mut unscoped = attachment(envelope, "task-notification");
        unscoped.as_object_mut().unwrap().remove("sessionId");
        append(&mut log, unscoped, None);
        assert!(log.owns_qoder_agent("first", None), "an unscoped callback cannot retire a scoped launch");
        append(&mut log, attachment(envelope, "task-notification"), None);
        assert!(!log.owns_qoder_agent("first", None));
        assert!(log.owns_qoder_agent("second", None));
        append(&mut log, json!({"type":"user","sessionId":"chat","message":{"content":"next turn"}}), None);
        assert!(log.owns_qoder_agent("second", None), "a real prompt does not stop a running async worker");
    }

    #[test]
    fn a_later_notification_payload_block_cannot_retire_a_sibling() {
        let mut log = Transcript::default();
        for id in ["first", "second"] {
            append(&mut log, call("Agent", id), None);
            append(&mut log, receipt(id, launch(id)), None);
        }
        let envelope = |id| json!({"type":"text","text":format!(
            "<task-notification><agent-id>{id}</agent-id><status>completed</status><summary>Done</summary></task-notification>")});
        append(&mut log, json!({"type":"user","sessionId":"chat","isMeta":true,
            "origin":{"kind":"task-notification"},"message":{"content":[envelope("first"),envelope("second"),{"type":"image","source":{"data":"ignored"}}]}}), None);
        assert!(!log.owns_qoder_agent("first", None));
        assert!(log.owns_qoder_agent("second", None));
    }

    #[test]
    fn task_only_completion_retires_the_agent_with_the_matching_launch_receipt() {
        let mut log = Transcript::default();
        let task = "a345496839cbb8529";
        let mut first = launch("first");
        first["taskId"] = json!(task);
        for (id, result) in [("first", first), ("second", launch("second"))] {
            append(&mut log, call("Agent", id), None);
            append(&mut log, receipt(id, result), None);
        }
        notify(&mut log, &format!("<task-notification><task-id>{task}</task-id><status>cancelled</status></task-notification>"));
        assert!(!log.owns_qoder_agent("first", None));
        assert!(log.owns_qoder_agent("second", None));
    }

    #[test]
    fn misplaced_sidechain_rows_cannot_open_a_primary_log() {
        let mut log = Transcript::default();
        append(&mut log, json!({"type":"user","sessionId":"chat","isSidechain":true,
            "message":{"content":"worker"}}), None);
        assert!(!log.active());
    }

    #[test]
    fn unchanged_parent_retires_successful_stop_when_native_sidecar_arrives() {
        use std::fs;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let project = root.join(".qoder/projects/project");
        let workers = project.join("chat/subagents");
        fs::create_dir_all(&workers).unwrap();
        let parent = project.join("chat.jsonl");
        let task = "a1234567890abcdef";
        let rows = [call("Agent", "worker"), receipt("worker", launch("worker")),
            call("TaskStop", "stop"), receipt("stop", json!({"task_id":task}))];
        fs::write(&parent, rows.iter().map(|row| format!("{row}\n")).collect::<String>()).unwrap();
        let meta = fs::metadata(&parent).unwrap();
        let mut log = Transcript::default();
        let now = Utc::now();
        log.refresh(Format::Qoder, &parent, &meta, now).unwrap();
        assert!(log.owns_qoder_agent("worker", None));
        let sidecar = workers.join(format!("task-{task}.json"));
        fs::write(&sidecar, json!({"taskId":task,"sessionId":"chat","agentId":"worker"}).to_string()).unwrap();
        log.refresh(Format::Qoder, &parent, &meta, now + chrono::Duration::seconds(2)).unwrap();
        assert!(!log.owns_qoder_agent("worker", None));
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn hard_stop_uses_each_async_agents_own_launch_turn() {
        let mut log = Transcript::default();
        let old = "2026-12-10T06:41:00Z";
        let new = "2026-12-10T06:51:00Z";
        log.scanned_at = Some(new.parse().unwrap());
        for (time, id) in [(old, "old"), (new, "new")] {
            append(&mut log, json!({"type":"user","sessionId":"chat","timestamp":time,"message":{"content":id}}), None);
            let mut request = call("Agent", id);
            request["timestamp"] = json!(time);
            append(&mut log, request, None);
            let mut result = receipt(id, launch(id));
            result["timestamp"] = json!(time);
            append(&mut log, result, None);
        }
        assert!(log.owns_qoder_agent("old", None));
        let fence = Some("2026-12-10T06:49:00Z".parse().unwrap());
        assert!(!log.owns_qoder_agent("old", fence));
        assert!(log.owns_qoder_agent("new", fence));
    }

    #[test]
    fn only_the_first_real_child_prompt_counts_as_startup_progress() {
        let mut log = Transcript::default();
        for (extra, content) in [(json!(true), Some(json!("callback"))), (json!(false), None),
            (json!(false), Some(json!("")))] {
            let mut row = json!({"type":"user","sessionId":"chat","isSidechain":true,"isMeta":extra,
                "message":{},"timestamp":"2026-12-10T06:41:59Z"});
            if let Some(value) = content { row["message"]["content"] = value; }
            append(&mut log, row, Some("chat"));
        }
        assert!(log.qoder_child_progress().is_none());
        let start = "2026-12-10T06:42:00Z";
        let mut row = json!({"type":"user","sessionId":"chat","isSidechain":true,
            "message":{"content":"review"},"timestamp":start});
        append(&mut log, row.clone(), Some("chat"));
        assert_eq!(log.qoder_child_progress(), Some(start.parse().unwrap()));
        row["timestamp"] = json!("2026-12-10T06:56:00Z");
        append(&mut log, row, Some("chat"));
        assert_eq!(log.qoder_child_progress(), Some(start.parse().unwrap()));
    }

    #[test]
    fn qoder_child_progress_ignores_metadata_and_stays_closed_after_end() {
        let mut log = Transcript::default();
        let time = "2026-12-10T06:42:00Z";
        let mut work = call("Read", "child");
        work["isSidechain"] = json!(true);
        work["timestamp"] = json!(time);
        append(&mut log, work.clone(), Some("chat"));
        assert!(log.qoder_child_progress().is_none(), "worker needs its own initial prompt");
        append(&mut log, json!({"type":"user","sessionId":"chat","isSidechain":true,
            "message":{"content":"begin review"}}), Some("chat"));
        append(&mut log, work, Some("chat"));
        let at: DateTime<Utc> = time.parse().unwrap();
        assert_eq!(log.qoder_child_progress(), Some(at));
        append(&mut log, json!({"type":"active-leaf","sessionId":"chat","isSidechain":true,
            "timestamp":"2026-12-10T06:55:00Z"}), Some("chat"));
        assert_eq!(log.qoder_child_progress(), Some(at));
        append(&mut log, json!({"type":"assistant","sessionId":"chat","isSidechain":true,
            "message":{"stop_reason":"end_turn"}}), Some("chat"));
        append(&mut log, json!({"type":"user","sessionId":"chat","isSidechain":true,
            "timestamp":"2026-12-10T06:56:00Z","message":{"content":[{"type":"tool_result","tool_use_id":"child"}]}}), Some("chat"));
        assert!(log.qoder_child_progress().is_none());
    }
}
