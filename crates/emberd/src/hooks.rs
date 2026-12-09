//! Passive CLI lifecycle hooks. Keep only the latest observation per tool and session.
use chrono::{DateTime, Utc};
use ember_proto::{Request, paths};
use serde::{Deserialize, Serialize};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const TOOLS: [&str; 3] = ["antigravity", "codex", "qoder"];
const MAX_INPUT: u64 = 4 * 1024 * 1024;
const DEFAULT_TTL_SECS: u32 = 900;
const MAX_TTL_SECS: u32 = 86_400;
const PASS: &[u8] = b"{}\n";
const ALLOW_ANTIGRAVITY_STOP: &[u8] = b"{\"decision\":\"\"}\n";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HookState {
    /// Ember preset ID, e.g. `antigravity`.
    pub tool: String,
    pub session_id: String,
    pub active: bool,
    pub observed_at: DateTime<Utc>,
    pub turn_id: Option<String>,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Record {
    #[serde(flatten)]
    state: HookState,
    // A late heartbeat from the outgoing Codex turn can acquire the lock
    // before an already-started hook for the incoming turn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    turn_started_at: Option<DateTime<Utc>>,
}

#[derive(Deserialize)]
struct Input {
    #[serde(rename = "hookEventName")]
    antigravity_event: Option<String>,
    #[serde(rename = "conversationId")]
    conversation_id: Option<String>,
    #[serde(rename = "fullyIdle")]
    fully_idle: Option<bool>,
    hook_event_name: Option<String>,
    session_id: Option<String>,
    turn_id: Option<String>,
    is_interrupt: Option<bool>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Event {
    Start,
    Progress,
    BackgroundWork,
    EndTurn,
    EndSession,
}

fn classify(tool: &str, input: &Input) -> Option<Event> {
    let event = if tool == "antigravity" {
        input.antigravity_event.as_deref()?
    } else {
        input.hook_event_name.as_deref()?
    };
    match (tool, event) {
        ("antigravity", "PreInvocation") | ("codex" | "qoder", "UserPromptSubmit") => {
            Some(Event::Start)
        }
        ("antigravity", "PostInvocation" | "PostToolUse") | ("codex" | "qoder", "PostToolUse") => {
            Some(Event::Progress)
        }
        ("antigravity", "Stop") if input.fully_idle == Some(false) => Some(Event::BackgroundWork),
        // Older Antigravity versions omit fullyIdle on Stop.
        ("antigravity", "Stop")
        | ("codex", "Stop" | "Interrupt")
        | ("qoder", "Stop" | "StopFailure") => Some(Event::EndTurn),
        ("qoder", "PostToolUseFailure") if input.is_interrupt == Some(true) => Some(Event::EndTurn),
        ("qoder", "PostToolUseFailure") => Some(Event::Progress),
        ("codex" | "qoder", "SessionEnd") => Some(Event::EndSession),
        _ => None,
    }
}

fn valid_id(id: &str) -> bool {
    !id.trim().is_empty()
        && id.len() <= 120
        && !id.contains(['/', '\\'])
        && !id.contains("..")
        && !id.chars().any(char::is_control)
}

// Lowercase hex preserves case-sensitive, Unicode identities on macOS volumes
// even when the filesystem ignores case or normalizes Unicode filenames.
fn filename(id: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut name = String::with_capacity(id.len() * 2 + 5);
    for &b in id.as_bytes() {
        name.push(HEX[(b >> 4) as usize] as char);
        name.push(HEX[(b & 15) as usize] as char);
    }
    name.push_str(".json");
    name
}

fn tool_dir(runtime: &Path, tool: &str, create: bool) -> io::Result<PathBuf> {
    if !TOOLS.contains(&tool) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "unknown tool"));
    }
    let hooks = runtime.join("hooks");
    let dir = hooks.join(tool);
    if create {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(runtime)?;
    }
    for path in [runtime, hooks.as_path(), dir.as_path()] {
        if create && path != runtime {
            match DirBuilder::new().mode(0o700).create(path) {
                Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(e),
                _ => {}
            }
        }
        if !fs::symlink_metadata(path)?.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "expected a directory",
            ));
        }
    }
    Ok(dir)
}

/// Lock the stable directory inode: rename and cleanup of the individual records
/// cannot invalidate this lock. Never hold it while talking to the daemon.
fn lock(dir: &Path) -> io::Result<File> {
    let file = File::open(dir)?;
    let start = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if start.elapsed() < Duration::from_millis(75) => {
                std::thread::sleep(Duration::from_millis(2));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

fn read_state(path: &Path) -> Option<Record> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > 4096 {
        return None;
    }
    serde_json::from_reader(file.take(4096)).ok()
}

fn apply(runtime: &Path, event: Event, mut state: HookState) -> io::Result<bool> {
    let dir = tool_dir(runtime, &state.tool, true)?;
    let _lock = lock(&dir)?;
    let path = dir.join(filename(&state.session_id));
    let mut turn_started_at = state.turn_id.as_ref().map(|_| state.observed_at);
    if let Some(record) = read_state(&path) {
        let prior = record.state;
        let different_turn =
            matches!((&prior.turn_id, &state.turn_id), (Some(old), Some(new)) if old != new);
        let earliest = if different_turn && event == Event::Start {
            record.turn_started_at.unwrap_or(prior.observed_at)
        } else {
            prior.observed_at
        };
        if earliest > state.observed_at {
            return Ok(false);
        }
        if different_turn && !matches!(event, Event::Start | Event::EndSession) {
            return Ok(false);
        }
        // A late tool result cannot reopen a turn that ended explicitly.
        if !prior.active && event == Event::Progress {
            return Ok(false);
        }
        if state.turn_id.is_none() && event != Event::Start {
            state.turn_id = prior.turn_id;
        }
        if !different_turn && state.turn_id.is_some() {
            turn_started_at = record.turn_started_at.or(turn_started_at);
        }
    }
    // Writers sharing this per-tool temporary name hold the directory lock.
    let tmp = dir.join("pending.tmp");
    // Discard a temp file left by an interrupted write without following links.
    match fs::remove_file(&tmp) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(&Record {
        state,
        turn_started_at,
    })?)?;
    fs::rename(tmp, path)?;
    Ok(true)
}

fn fresh(state: &HookState, now: DateTime<Utc>, ttl_secs: u32) -> bool {
    let age = now.signed_duration_since(state.observed_at);
    // Evaluation may start just before a concurrent observer timestamps a record.
    let ttl = ttl_secs.clamp(DEFAULT_TTL_SECS, MAX_TTL_SECS);
    age >= -chrono::Duration::minutes(1) && age < chrono::Duration::seconds(ttl.into())
}

pub fn read_valid(runtime: &Path, now: DateTime<Utc>, ttl_secs: u32) -> Vec<HookState> {
    read_records(runtime, now, ttl_secs, &[], None::<fn(&HookState) -> bool>)
}

/// Only the activity evaluator can determine whether an expired Stop still
/// guards a task whose output could otherwise renew its old turn.
pub fn read_for_activity(
    runtime: &Path,
    now: DateTime<Utc>,
    ttl_secs: u32,
    disabled: &[String],
    pending_background_stop: impl FnMut(&HookState) -> bool,
) -> Vec<HookState> {
    read_records(runtime, now, ttl_secs, disabled, Some(pending_background_stop))
}

fn read_records(
    runtime: &Path,
    now: DateTime<Utc>,
    ttl_secs: u32,
    disabled: &[String],
    mut retain_stop: Option<impl FnMut(&HookState) -> bool>,
) -> Vec<HookState> {
    let mut states = Vec::new();
    for tool in TOOLS {
        if disabled.iter().any(|id| id == tool) { continue; }
        let Ok(dir) = tool_dir(runtime, tool, false) else {
            continue;
        };
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.extension().is_some_and(|ext| ext == "json") {
                continue;
            }
            let Some(record) = read_state(&path) else {
                continue;
            };
            let state = &record.state;
            if state.tool != tool
                || !valid_id(&state.session_id)
                || entry.file_name() != filename(&state.session_id).as_str()
            {
                continue;
            }
            if fresh(state, now, ttl_secs) {
                states.push(record.state);
                continue;
            }
            // Only the activity evaluator prunes expired records. Status and doctor are read-only.
            let Some(retain_stop) = retain_stop.as_mut() else { continue };
            if matches!(tool, "antigravity" | "qoder") && !state.active && state.observed_at <= now && retain_stop(state) {
                states.push(record.state);
                continue;
            }
            if let Ok(_lock) = lock(&dir) {
                // Atomic writers may have refreshed the same path since the scan.
                if read_state(&path).as_ref() == Some(&record) {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }
    states
}

pub fn clear_tool(runtime: &Path, tool: &str) -> io::Result<()> {
    let dir = match tool_dir(runtime, tool, false) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    let _lock = lock(&dir)?;
    for entry in fs::read_dir(&dir)? {
        let entry = entry?;
        let path = entry.path();
        let observation = read_state(&path).is_some_and(|record| {
            let state = record.state;
            state.tool == tool
                && valid_id(&state.session_id)
                && entry.file_name() == filename(&state.session_id).as_str()
        });
        if entry.file_type()?.is_file() && (observation || entry.file_name() == "pending.tmp") {
            fs::remove_file(path)?;
        }
    }
    Ok(())
}

fn consume(
    tool: &str,
    runtime: Option<&Path>,
    reader: impl Read,
    now: DateTime<Utc>,
) -> (&'static [u8], bool) {
    let mut bytes = Vec::new();
    if reader.take(MAX_INPUT + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX_INPUT
    {
        return (PASS, false);
    }
    let Ok(input) = serde_json::from_slice::<Input>(&bytes) else {
        return (PASS, false);
    };
    let output = if tool == "antigravity" && input.antigravity_event.as_deref() == Some("Stop") {
        ALLOW_ANTIGRAVITY_STOP
    } else {
        PASS
    };
    let Some(event) = classify(tool, &input) else {
        return (output, false);
    };
    let id = if tool == "antigravity" {
        input.conversation_id
    } else {
        input.session_id
    };
    let Some(id) = id.filter(|s| valid_id(s)) else {
        return (output, false);
    };
    let turn_id = if tool == "codex" { input.turn_id } else { None };
    if turn_id.as_deref().is_some_and(|id| !valid_id(id)) {
        return (output, false);
    }
    let state = HookState {
        tool: tool.to_owned(),
        session_id: id,
        active: !matches!(event, Event::EndTurn | Event::EndSession),
        observed_at: now,
        turn_id,
    };
    (
        output,
        runtime.is_some_and(|r| apply(r, event, state).unwrap_or(false)),
    )
}

fn ring(runtime: &Path) {
    let socket = runtime.join("ember.sock");
    if !socket.exists() {
        return;
    }
    // UnixStream::connect itself can block on a full listener backlog. Bound the
    // whole operation in the short-lived hook process, including that connect.
    let (tx, rx) = std::sync::mpsc::channel();
    if std::thread::Builder::new()
        .spawn(move || {
            if let Ok(mut stream) = UnixStream::connect(socket) {
                if stream
                    .set_write_timeout(Some(Duration::from_millis(50)))
                    .is_ok()
                {
                    if let Ok(mut line) = serde_json::to_vec(&Request::Kick) {
                        line.push(b'\n');
                        let _ = stream.write_all(&line);
                    }
                }
            }
            let _ = tx.send(());
        })
        .is_ok()
    {
        let _ = rx.recv_timeout(Duration::from_millis(75));
    }
}

pub fn run(tool: &str) {
    // paths::runtime_dir assumes HOME exists. A tool launching with a stripped
    // environment must still receive the passive reply, especially on Stop.
    let runtime = std::env::var("HOME")
        .ok()
        .filter(|s| Path::new(s).is_absolute())
        .map(|_| paths::runtime_dir());
    let (response, wrote) = consume(tool, runtime.as_deref(), io::stdin().lock(), Utc::now());
    if let Some(runtime) = runtime.filter(|_| wrote) {
        ring(&runtime);
    }
    let _ = io::stdout().lock().write_all(response);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    #[test]
    fn expired_stop_guards_its_background_turn_across_diagnostic_reads_and_restarts() {
        use crate::config::FileRule;
        use crate::evidence::file::FileSource;
        use serde_json::json;

        let runtime = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let now = Utc::now();
        let cutoff = now - chrono::Duration::minutes(5);
        let stop = HookState {tool: "antigravity".into(), session_id: "chat".into(),
            active: false, observed_at: now - chrono::Duration::minutes(17), turn_id: None};
        apply(&runtime, Event::EndTurn, stop.clone()).unwrap();
        assert!(read_valid(&runtime, now, 900).is_empty());
        let path = runtime.join("hooks/antigravity").join(filename("chat"));
        assert!(path.exists(), "doctor must leave Stop available for the daemon's transcript lookup");
        let disabled = vec!["antigravity".to_owned()];
        assert!(read_for_activity(&runtime, now, 900, &disabled, |_| {
            panic!("disabled presets must not inspect transcripts");
        }).is_empty());
        assert!(path.exists(), "the Stop must survive until the preset is re-enabled");

        let brain = runtime.join(".gemini/antigravity/brain");
        let generated = brain.join("chat/.system_generated");
        fs::create_dir_all(generated.join("logs")).unwrap();
        fs::create_dir(generated.join("tasks")).unwrap();
        let primary = generated.join("logs/transcript.jsonl");
        let launch = json!({"type":"GENERIC","source":"MODEL","status":"RUNNING",
            "content":"Tool is running as a background task with task id: chat/task-7"});
        let prompt = |time| json!({"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","timestamp":time});
        let write_turn = |at: DateTime<Utc>| {
            fs::write(&primary, format!("{}\n{launch}\n", prompt(at))).unwrap();
            File::open(&primary).unwrap().set_modified(at.into()).unwrap();
        };
        write_turn(stop.observed_at - chrono::Duration::minutes(1));
        let output = generated.join("tasks/task-7.log");
        fs::write(&output, "background output").unwrap();
        File::open(output).unwrap().set_modified(now.into()).unwrap();
        let rule = FileRule {glob: brain.join("*/.system_generated/logs/transcript.jsonl").display().to_string(),
            freshness_window_secs: 180};
        let daemon_tick = || {
            let mut source = FileSource::new(vec![rule.clone()]);
            let events = read_for_activity(&runtime, now, 900, &[], |event| source.pending_background_stop(now, event));
            source.evaluate_with_cutoff(now, &events, Some(cutoff)).working
        };
        assert!(!daemon_tick());
        assert!(!daemon_tick(), "restarting the daemon must preserve this Stop");
        write_turn(stop.observed_at + chrono::Duration::minutes(1));
        assert!(daemon_tick(), "a later native turn can launch work");
        assert!(!path.exists(), "the old Stop no longer guards this transcript");
        fs::remove_dir_all(runtime).unwrap();
    }

    #[test]
    fn overlapping_turns_keep_the_newer_start_even_if_the_old_stop_commits_first() {
        let runtime = std::env::temp_dir().join(format!("ember-overlap-{}", uuid::Uuid::new_v4()));
        let now = Utc::now();
        let state = |turn: &str, secs: i64, active| HookState {
            tool: "codex".into(),
            session_id: "one".into(),
            turn_id: Some(turn.into()),
            observed_at: now + chrono::Duration::seconds(secs),
            active,
        };
        let start = state("new", 1, true);
        apply(&runtime, Event::Start, state("old", 0, true)).unwrap();
        apply(&runtime, Event::EndTurn, state("old", 2, false)).unwrap();
        // The new hook timestamp predates the old Stop; it finished reading
        // stdin later. Compare their turn starts, not the last heartbeat.
        assert!(apply(&runtime, Event::Start, start.clone()).unwrap());
        let gate = Arc::new(Barrier::new(3));
        std::thread::scope(|s| {
            for (event, signal) in [
                (Event::EndTurn, state("old", 4, false)),
                (Event::Progress, state("new", 3, true)),
            ] {
                let gate = Arc::clone(&gate);
                let runtime = &runtime;
                s.spawn(move || {
                    gate.wait();
                    apply(runtime, event, signal).unwrap();
                });
            }
            gate.wait();
        });
        assert!(!apply(&runtime, Event::Start, state("old", 0, true)).unwrap());
        assert_eq!(
            read_valid(&runtime, now + chrono::Duration::seconds(5), 0),
            [state("new", 3, true)]
        );
        fs::remove_dir_all(runtime).unwrap();
    }
}
