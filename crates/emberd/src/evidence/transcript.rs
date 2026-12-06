//! Read turn boundaries and chat identities without retaining messages or tool output.
use crate::hooks::HookState;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, de};
use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Codex,
    Qoder,
    Antigravity,
}

impl Format {
    pub fn for_directory(path: &Path) -> Option<Self> {
        path.ancestors().find_map(|dir| {
            if dir.ends_with(".codex/sessions") {
                Some(Self::Codex)
            } else if dir.ends_with(".qoder/projects") {
                Some(Self::Qoder)
            } else if dir.ends_with(".gemini/antigravity/brain")
                || dir.ends_with(".gemini/antigravity-cli/brain")
                || dir.ends_with(".gemini/antigravity-ide/brain")
            {
                Some(Self::Antigravity)
            } else {
                None
            }
        })
    }
}

#[derive(Deserialize)]
struct Record<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    #[serde(rename = "sessionId")]
    session: Option<&'a str>,
    #[serde(rename = "isMeta", default)]
    meta: bool,
    timestamp: Option<serde_json::Value>,
    #[serde(borrow)]
    payload: Option<Payload<'a>>,
    #[serde(borrow)]
    message: Option<Message<'a>>,
}

#[derive(Deserialize)]
struct Payload<'a> {
    #[serde(rename = "type")]
    kind: Option<&'a str>,
    id: Option<&'a str>,
    turn_id: Option<&'a str>,
    parent_thread_id: Option<&'a str>,
    source: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Message<'a> {
    stop_reason: Option<&'a str>,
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
    pending_tasks: HashSet<String>,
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
                    self.pending_tasks.remove(sender);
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
                if let Some(id) = content
                    .split_once("task id:")
                    .and_then(|(_, rest)| rest.split_ascii_whitespace().next())
                {
                    self.pending_tasks.insert(id.to_owned());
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
            Format::Codex => {
                let row: Record = serde_json::from_slice(line)?;
                let Some(payload) = row.payload else {
                    return Ok(());
                };
                match row.kind {
                    "session_meta" => {
                        if self.activity == Activity::Unknown {
                            self.activity = Activity::MetadataOnly;
                        }
                        self.id = payload.id.map(str::to_owned);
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
            Format::Qoder => {
                let row: Record = serde_json::from_slice(line)?;
                if self.id.is_none() {
                    self.id = row.session.map(str::to_owned);
                }
                match row.kind {
                    "user" if !row.meta && row.message.is_some() => {
                        if is_user_prompt(line) {
                            self.start = Some(self.boundary(row.timestamp.as_ref(), None));
                            self.end = None;
                        }
                        self.activity = Activity::Working;
                    }
                    "assistant" => {
                        if let Some(message) = row.message {
                            self.activity = match message.stop_reason {
                                Some("end_turn" | "stop_sequence") => {
                                    self.end = Some(self.boundary(row.timestamp.as_ref(), None));
                                    Activity::Finished
                                }
                                _ => Activity::Working,
                            };
                        }
                    }
                    "result" => {
                        self.activity = Activity::Finished;
                        self.end = Some(self.boundary(row.timestamp.as_ref(), None));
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
        let mut file = File::open(path)?;
        if self.inode != meta.ino() || size <= self.size {
            *self = Self::default();
        }
        if format == Format::Antigravity && self.id.is_none() {
            self.id = antigravity_id(path).map(str::to_owned);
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
        self.size = size;
        self.modified = Some(modified);
        self.scanned_at = Some(now);
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Transcripts(HashMap<PathBuf, Transcript>);

impl Transcripts {
    // Keep an already parsed hook session's cursor while it is quiet. On a
    // later append we can still order an undated prompt after the old Stop.
    pub fn checkpoint(
        &mut self,
        path: &Path,
        meta: &Metadata,
        now: DateTime<Utc>,
        hooked: impl FnOnce(&str) -> bool,
    ) -> bool {
        let Some(log) = self.0.get_mut(path) else {
            return false;
        };
        if !log.id.as_deref().is_some_and(hooked) {
            return false;
        }
        if log.inode == meta.ino() && log.size == meta.len() && log.modified == meta.modified().ok()
        {
            log.scanned_at = Some(now);
        }
        true
    }

    /// Unrecognized formats retain mtime-based protection.
    pub fn inspect(
        &mut self,
        format: Format,
        path: &Path,
        meta: &Metadata,
        now: DateTime<Utc>,
    ) -> Option<&Transcript> {
        let log = self.0.entry(path.to_owned()).or_default();
        if log.refresh(format, path, meta, now).is_err() {
            self.0.remove(path);
            return None;
        }
        self.0.get(path)
    }

    pub fn parents<'a>(
        &self,
        format: Format,
        older_files: &[PathBuf],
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
            let path = older_files.iter().find(|path| match format {
                Format::Antigravity => antigravity_id(path) == Some(id.as_str()),
                Format::Codex => path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| {
                        stem == id || stem.strip_suffix(&id).is_some_and(|s| s.ends_with('-'))
                    }),
                Format::Qoder => false,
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

    pub fn retain(&mut self, recent: &HashSet<PathBuf>) {
        self.0.retain(|path, _| recent.contains(path));
    }
}
