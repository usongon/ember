//! Read turn boundaries and chat identities without retaining messages or tool output.
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

#[derive(Clone, Copy)]
pub(super) enum Format {
    Codex,
    Qoder,
}

impl Format {
    pub fn for_directory(path: &Path) -> Option<Self> {
        path.ancestors().find_map(|dir| {
            if dir.ends_with(".codex/sessions") {
                Some(Self::Codex)
            } else if dir.ends_with(".qoder/projects") {
                Some(Self::Qoder)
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
    activity: Activity,
    inode: u64,
    size: u64,
    modified: Option<SystemTime>,
    offset: u64,
}

impl Transcript {
    fn observe(&mut self, format: Format, row: Record<'_>) {
        match format {
            Format::Codex => {
                let Some(payload) = row.payload else { return };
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
        }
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
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file.take(size - self.offset));
        let mut line = Vec::new();
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            match serde_json::from_slice(&line) {
                Ok(row) => self.observe(format, row),
                Err(_) if !line.ends_with(b"\n") => break, // Finish the partial record on the next append.
                Err(_) => {}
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

    pub fn codex_parents(&self, older_files: &[PathBuf]) -> HashMap<String, String> {
        let mut parents: HashMap<_, _> = self
            .0
            .values()
            .filter_map(|log| Some((log.id.clone()?, log.parent.clone()?)))
            .collect();
        let mut known: HashSet<_> = self.0.values().filter_map(|log| log.id.clone()).collect();
        let mut pending: Vec<_> = parents.values().cloned().collect();
        while let Some(id) = pending.pop() {
            if !known.insert(id.clone()) {
                continue;
            }
            // Resolve only referenced ancestors. A rollout's filename ends in its thread ID.
            let path = older_files.iter().find(|path| {
                path.file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| {
                        stem == id || stem.strip_suffix(&id).is_some_and(|s| s.ends_with('-'))
                    })
            });
            let Some(file) = path.and_then(|p| File::open(p).ok()) else {
                continue;
            };
            let mut header = Vec::new();
            if BufReader::new(file).read_until(b'\n', &mut header).is_err() {
                continue;
            }
            let Ok(row) = serde_json::from_slice(&header) else {
                continue;
            };
            let mut ancestor = Transcript::default();
            ancestor.observe(Format::Codex, row);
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
