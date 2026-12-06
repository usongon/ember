//! Read turn boundaries and chat identities without retaining messages or tool output.
use serde::Deserialize;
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
    parent_thread_id: Option<&'a str>,
    source: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Message<'a> {
    stop_reason: Option<&'a str>,
}

#[derive(Deserialize)]
struct AntigravityRecord<'a> {
    #[serde(rename = "type")]
    kind: &'a str,
    source: Option<&'a str>,
    status: Option<&'a str>,
    step_index: Option<u64>,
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

#[derive(Default)]
struct Transcript {
    id: Option<String>,
    parent: Option<String>,
    pending_tasks: HashSet<String>,
    activity: Activity,
    inode: u64,
    size: u64,
    modified: Option<SystemTime>,
    offset: u64,
}

impl Transcript {
    fn observe_antigravity(&mut self, row: AntigravityRecord<'_>) {
        let content = row.content.as_deref().unwrap_or_default();
        match (row.source, row.kind, row.status) {
            (Some("USER_EXPLICIT") | None, "USER_INPUT", Some("DONE") | None) => {
                // Another prompt can arrive while a previously launched command is still running.
                self.activity = Activity::Working;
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
                            self.activity = Activity::Working
                        }
                        Some("task_complete" | "turn_complete" | "turn_aborted") => {
                            self.activity = Activity::Finished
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
                        self.activity = Activity::Working
                    }
                    "assistant" => {
                        if let Some(message) = row.message {
                            self.activity = match message.stop_reason {
                                Some("end_turn" | "stop_sequence") => Activity::Finished,
                                _ => Activity::Working,
                            };
                        }
                    }
                    "result" => self.activity = Activity::Finished,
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

    fn refresh(&mut self, format: Format, path: &Path, meta: &Metadata) -> io::Result<()> {
        let modified = meta.modified()?;
        let size = meta.len();
        if self.inode == meta.ino() && self.size == size && self.modified == Some(modified) {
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
        Ok(())
    }
}

#[derive(Default)]
pub(super) struct Transcripts(HashMap<PathBuf, Transcript>);

impl Transcripts {
    /// Unrecognized formats retain mtime-based protection.
    pub fn active_session(
        &mut self,
        format: Format,
        path: &Path,
        meta: &Metadata,
    ) -> Option<String> {
        let log = self.0.entry(path.to_owned()).or_default();
        if log.refresh(format, path, meta).is_err() {
            self.0.remove(path);
            return Some(path.to_string_lossy().into_owned());
        }
        if matches!(log.activity, Activity::Finished | Activity::MetadataOnly) {
            return None;
        }
        Some(
            log.id
                .clone()
                .unwrap_or_else(|| path.to_string_lossy().into_owned()),
        )
    }

    pub fn parents(&self, format: Format, older_files: &[PathBuf]) -> HashMap<String, String> {
        let mut parents = HashMap::new();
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
        let mut pending: Vec<_> = parents.values().cloned().collect();
        while let Some(id) = pending.pop() {
            if !known.insert(id.clone()) {
                continue;
            }
            // Read stale logs only when an active descendant refers to them.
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
