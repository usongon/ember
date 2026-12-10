use chrono::{DateTime, Duration, Utc};
use emberd::config::FileRule;
use emberd::evidence::file::FileSource;
use emberd::hooks::HookState;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const SESSION: &str = "2644e451-1f91-48c1-8634-b4f7c9c97eeb";
const AGENT: &str = "aa1204ede10e3068c";

struct Fixture {
    root: PathBuf,
    now: DateTime<Utc>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            root: std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()),
            now: Utc::now(),
        }
    }

    fn base(&self) -> PathBuf {
        self.root.join(".qoder/projects")
    }

    fn parent(&self) -> PathBuf {
        self.base()
            .join("-project")
            .join(format!("{SESSION}.jsonl"))
    }

    fn child(&self, agent: &str) -> PathBuf {
        self.base()
            .join("-project")
            .join(SESSION)
            .join("subagents")
            .join(format!("agent-{agent}.jsonl"))
    }

    fn source(&self) -> FileSource {
        FileSource::new(vec![FileRule {
            glob: self.base().join("**/*.jsonl").display().to_string(),
            freshness_window_secs: 180,
        }])
    }

    fn stopped_at(&self) -> DateTime<Utc> {
        self.now - Duration::minutes(5)
    }

    fn stop(&self) -> HookState {
        serde_json::from_value(json!({"tool":"qoder","session_id":SESSION,"active":false,
            "observed_at":self.stopped_at(),"turn_id":null,"qoder_turn_stop":true}))
        .unwrap()
    }

    fn launched(&self, agents: &[&str]) -> Vec<Value> {
        let at = self.stopped_at() - Duration::minutes(1);
        let mut rows = vec![
            json!({"type":"user","sessionId":SESSION,"timestamp":at,"message":{"role":"user","content":"start"}}),
        ];
        for id in agents {
            rows.push(json!({"type":"assistant","sessionId":SESSION,"timestamp":at,"message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"Agent","id":id}]}}));
            rows.push(json!({"type":"user","sessionId":SESSION,"timestamp":at,"message":{"content":[{"type":"tool_result","tool_use_id":id}]},"toolUseResult":{"isAsync":true,"status":"async_launched","agentId":id}}));
        }
        rows.push(json!({"type":"assistant","sessionId":SESSION,"timestamp":self.stopped_at(),"message":{"stop_reason":"end_turn"}}));
        rows
    }

    fn working_child(&self) -> Vec<Value> {
        vec![
            json!({"type":"user","sessionId":SESSION,"isSidechain":true,"timestamp":self.stopped_at() - Duration::seconds(1),"message":{"role":"user","content":"review"}}),
            json!({"type":"assistant","sessionId":SESSION,"isSidechain":true,"timestamp":self.now,"message":{"stop_reason":"tool_use","content":[{"type":"tool_use","id":"c2","name":"Bash"}]}}),
            json!({"type":"user","sessionId":SESSION,"isSidechain":true,"timestamp":self.now,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"c2","content":"ok"}]}}),
        ]
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn write_rows(path: &Path, rows: &[Value], time: DateTime<Utc>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(
        path,
        rows.iter()
            .map(|row| format!("{row}\n"))
            .collect::<String>(),
    )
    .unwrap();
    fs::File::open(path)
        .unwrap()
        .set_modified(time.into())
        .unwrap();
}

#[test]
fn an_async_child_keeps_its_stopped_parent_session_awake() {
    let f = Fixture::new();
    write_rows(&f.parent(), &f.launched(&[AGENT]), f.stopped_at());
    write_rows(&f.child(AGENT), &f.working_child(), f.now);
    let mut source = f.source();
    let stop = [f.stop()];
    let cutoff = Some(f.now - Duration::minutes(4));
    let report = source.evaluate_with_cutoff(f.now, &stop, cutoff);
    assert!(
        report.working,
        "fresh, attributed sidechain after ordinary parent Stop"
    );
    assert_eq!(report.agents, [("Qoder".to_owned(), 1)]);
    assert!(!report.explicit_end);
}

#[test]
fn sibling_receipts_survive_a_callback_and_only_the_last_end_releases_sleep() {
    let f = Fixture::new();
    let sibling = "a8d9f9c5603386894";
    let mut parent = f.launched(&[AGENT, sibling]);
    write_rows(&f.parent(), &parent, f.stopped_at());
    let child = f.working_child();
    for id in [AGENT, sibling] {
        write_rows(&f.child(id), &child, f.now);
    }
    let mut source = f.source();
    let mut stop = f.stop();
    let cutoff = Some(f.now - Duration::minutes(1));
    let tick = |s: &mut FileSource, h: &HookState| {
        s.evaluate_with_cutoff(f.now, std::slice::from_ref(h), cutoff)
    };
    assert_eq!(tick(&mut source, &stop).agents, [("Qoder".to_owned(), 1)]);
    let notification = json!({"type":"user","sessionId":SESSION,"isMeta":true,"origin":{"kind":"task-notification"},
        "timestamp":f.now,"message":{"role":"user","content":format!("[SYSTEM NOTIFICATION - NOT USER INPUT]\nThis is an automated background-task event, NOT a message from the user.\nDo NOT interpret this as user acknowledgement, confirmation, or response to any pending question.\n\n<task-notification>\n<task-id>a345496839cbb8529</task-id>\n<agent-id>{AGENT}</agent-id>\n<status>completed</status>\n<summary>done</summary>\n</task-notification>")}});
    parent.push(notification);
    parent.push(json!({"type":"assistant","sessionId":SESSION,"timestamp":f.now,"message":{"stop_reason":"end_turn"}}));
    write_rows(&f.parent(), &parent, f.now);
    stop.observed_at = f.now;
    assert_eq!(
        tick(&mut source, &stop).agents,
        [("Qoder".to_owned(), 1)],
        "a callback's ordinary Stop still has one active sibling"
    );
    let mut finished = child.clone();
    finished.push(json!({"type":"assistant","isSidechain":true,"sessionId":SESSION,"timestamp":f.now,"message":{"stop_reason":"end_turn"}}));
    finished.push(child[2].clone());
    write_rows(&f.child(sibling), &finished, f.now);
    let done = tick(&mut source, &stop);
    assert!(
        !done.working && done.explicit_end,
        "terminal sidechain + retired sibling + ordinary Stop"
    );
}

#[test]
fn metadata_cannot_refresh_child_progress_past_the_battery_cutoff() {
    let f = Fixture::new();
    write_rows(&f.parent(), &f.launched(&[AGENT]), f.stopped_at());
    let child = f.working_child();
    let mut stalled = child.clone();
    for row in &mut stalled[1..] {
        row["timestamp"] = json!(f.now - Duration::seconds(40));
    }
    stalled
        .push(json!({"type":"ai-title","isSidechain":true,"sessionId":SESSION,"timestamp":f.now}));
    write_rows(&f.child(AGENT), &stalled, f.now);
    let mut source = f.source();
    let stop = [f.stop()];
    assert!(source.evaluate_with_events(f.now, &stop).working);
    let cutoff = f.now - Duration::seconds(30);
    let report = source.evaluate_with_cutoff(f.now, &stop, Some(cutoff));
    assert!(!report.working && report.explicit_end);
    assert!(source.cutoff_excluded_active());
    write_rows(&f.child(AGENT), &child, cutoff - Duration::seconds(1));
    assert!(
        !source
            .evaluate_with_cutoff(f.now, &stop, Some(cutoff))
            .working,
        "fresh row timestamp with stale file mtime"
    );
}

#[test]
fn a_hard_or_legacy_stop_and_its_callback_cannot_reauthorize_old_children() {
    let f = Fixture::new();
    write_rows(&f.parent(), &f.launched(&[AGENT]), f.stopped_at());
    let mut child = f.working_child();
    // Even a delayed first child prompt cannot establish a new parent turn.
    child[0]["timestamp"] = json!(f.now);
    write_rows(&f.child(AGENT), &child, f.now);
    let legacy: HookState = serde_json::from_value(json!({"tool":"qoder","session_id":SESSION,
        "active":false,"turn_id":null,"observed_at":f.stopped_at()}))
    .unwrap();
    let mut source = f.source();
    assert!(
        source.pending_background_stop(f.now, &legacy),
        "cold retention of the hard guard"
    );
    assert!(
        !source
            .evaluate_with_events(f.now, std::slice::from_ref(&legacy))
            .working
    );
    let mut callback_stop = f.stop();
    callback_stop.observed_at = f.now;
    callback_stop.qoder_hard_stop_at = Some(legacy.observed_at);
    assert!(!source.evaluate_with_events(f.now, &[callback_stop]).working);
    let mut callback_active = legacy.clone();
    callback_active.active = true;
    callback_active.qoder_hard_stop_at = Some(legacy.observed_at);
    let cutoff = f.now - Duration::seconds(30);
    assert!(
        !source
            .evaluate_with_cutoff(f.now, &[callback_active], Some(cutoff))
            .working,
        "pre-hard-stop child cannot renew a stalled active callback"
    );
    let mut parent = f.launched(&[AGENT]);
    parent.push(json!({"type":"result","sessionId":SESSION,"timestamp":f.now}));
    write_rows(&f.parent(), &parent, f.now);
    assert!(
        !source.pending_background_stop(f.now, &legacy),
        "the primary native result retires the old launches"
    );
    assert!(!source.evaluate_with_events(f.now, &[]).working);
}

#[test]
fn unowned_or_terminal_sidechains_cannot_keep_an_idle_session_awake_without_hooks() {
    use std::os::unix::fs::symlink;
    let f = Fixture::new();
    let mut source = f.source();
    let child = f.working_child();
    let parent = f.launched(&[AGENT]);
    let other = f.child("adeadbeefdeadbeef");
    write_rows(&other, &child, f.now);
    assert!(
        !source.evaluate_with_events(f.now, &[]).working,
        "missing parent"
    );
    write_rows(&f.parent(), &parent, f.stopped_at());
    assert!(
        !source.evaluate_with_events(f.now, &[]).working,
        "missing launch"
    );
    symlink(&other, f.child(AGENT)).unwrap();
    assert!(
        !source.evaluate_with_events(f.now, &[]).working,
        "child symlink"
    );
    fs::remove_file(f.child(AGENT)).unwrap();
    write_rows(&f.child(AGENT), &child, f.now);
    assert!(source.evaluate_with_events(f.now, &[]).working);
    let moved = f.root.join("moved");
    fs::rename(f.parent(), &moved).unwrap();
    symlink(&moved, f.parent()).unwrap();
    assert!(
        !source.evaluate_with_events(f.now, &[]).working,
        "parent symlink"
    );
    fs::remove_file(f.parent()).unwrap();
    write_rows(&f.parent(), &parent, f.stopped_at());
    let mut finished = child;
    finished
        .push(json!({"type":"result","isSidechain":true,"sessionId":SESSION,"timestamp":f.now}));
    write_rows(&f.child(AGENT), &finished, f.now);
    assert!(
        !source.evaluate_with_events(f.now, &[]).working,
        "native child result"
    );
}

#[test]
fn a_foreground_agent_call_accepts_its_sidechain_until_the_parent_stops() {
    let f = Fixture::new();
    let parent = f.launched(&[AGENT]);
    write_rows(&f.parent(), &parent[..2], f.stopped_at());
    let working = f.working_child();
    write_rows(&f.child(AGENT), &working, f.now);
    let mut source = f.source();
    assert!(
        source.evaluate_with_events(f.now, &[]).working,
        "synchronous dispatch with a quiet parent and live worker"
    );
    // A stopped turn requires an actual async launch receipt.
    let done = source.evaluate_with_events(f.now, &[f.stop()]);
    assert!(!done.working && done.explicit_end);
    let mut late = parent[..2].to_vec();
    late.push(parent.last().unwrap().clone());
    write_rows(&f.parent(), &late, f.stopped_at());
    assert!(
        !source.evaluate_with_events(f.now, &[]).working,
        "a terminal parent cannot authorize its unresolved synchronous call"
    );
}

#[test]
fn later_real_prompt_does_not_remove_a_hard_fence_while_an_older_launch_survives() {
    let f = Fixture::new();
    let mut rows = f.launched(&[AGENT]);
    let hard = HookState {
        qoder_turn_stop: false,
        ..f.stop()
    };
    rows.push(json!({"type":"user","sessionId":SESSION,"timestamp":f.now - Duration::seconds(1),"message":{"role":"user","content":"new question"}}));
    rows.push(json!({"type":"assistant","sessionId":SESSION,"timestamp":f.now,"message":{"stop_reason":"end_turn"}}));
    write_rows(&f.parent(), &rows, f.now);
    write_rows(&f.child(AGENT), &f.working_child(), f.now);
    let mut source = f.source();
    assert!(
        source.pending_background_stop(f.now, &hard),
        "retain the hard fence for the original, unretired launch across restart"
    );
    assert!(!source.evaluate_with_events(f.now, &[hard]).working);
    assert!(
        source.evaluate_with_events(f.now, &[f.stop()]).working,
        "ordinary turns permit the earlier confirmed async launch"
    );
}

#[test]
fn published_child_with_unpublished_parent_receipt_and_retirement_uses_the_current_parent() {
    use std::io::Write;
    use std::sync::mpsc;
    let f = Fixture::new();
    let rows = f.launched(&[AGENT]);
    write_rows(&f.parent(), &rows[..1], f.stopped_at());
    write_rows(&f.child(AGENT), &f.working_child(), f.now);
    let rule = FileRule {
        glob: f.base().join("**/*.jsonl").display().to_string(),
        freshness_window_secs: 180,
    };
    let (ready, published) = mpsc::channel();
    let (release, gate) = mpsc::channel::<()>();
    let gate = std::sync::Mutex::new(Some(gate));
    let mut src = FileSource::watching_with_callback(vec![rule], move |_| {
        if let Some(gate) = gate.lock().unwrap().take() {
            let _ = ready.send(());
            let _ = gate.recv();
        }
    });
    published
        .recv_timeout(std::time::Duration::from_secs(10))
        .unwrap();
    let mut fd = fs::OpenOptions::new()
        .append(true)
        .open(f.parent())
        .unwrap();
    for row in &rows[1..] {
        writeln!(fd, "{row}").unwrap();
    }
    let hard = HookState {
        qoder_turn_stop: false,
        ..f.stop()
    };
    assert!(
        src.pending_background_stop(f.now, &hard),
        "never prune a hard stop using an outdated transcript size"
    );
    assert!(
        src.evaluate_with_events(f.now, &[f.stop()]).working,
        "launch is on disk ahead of watcher publication"
    );
    let result = json!({"type":"result","sessionId":SESSION,"timestamp":f.now});
    writeln!(fd, "{result}").unwrap();
    let report = src.evaluate_with_events(f.now, &[f.stop()]);
    assert!(
        !report.working && report.explicit_end,
        "retirement is on disk ahead of watcher publication"
    );
    drop(release);
}

#[test]
fn per_project_rules_share_the_canonical_qoder_ownership_boundary() {
    let f = Fixture::new();
    let old_project = f.parent().parent().unwrap().to_owned();
    let named_subagents = f.base().join("subagents");
    write_rows(&f.parent(), &f.launched(&[AGENT]), f.stopped_at());
    write_rows(&f.child(AGENT), &f.working_child(), f.now);
    fs::rename(old_project, &named_subagents).unwrap();
    let mut source = FileSource::new(vec![FileRule {
        glob: named_subagents.join("**/*.jsonl").display().to_string(),
        freshness_window_secs: 180,
    }]);
    let stop = f.stop();
    assert!(source.pending_background_stop(f.now, &stop));
    assert_eq!(
        source.evaluate_with_events(f.now, &[stop]).agents,
        [("Qoder".to_owned(), 1)]
    );
    fs::remove_file(
        named_subagents
            .join(SESSION)
            .join("subagents")
            .join(format!("agent-{AGENT}.jsonl")),
    )
    .unwrap();
    let primary = named_subagents.join(format!("{SESSION}.jsonl"));
    let foreground = json!({"type":"user","sessionId":SESSION,"timestamp":f.now,"message":{"role":"user","content":"start"}});
    write_rows(&primary, &[foreground], f.now);
    assert!(
        source.evaluate_with_events(f.now, &[]).working,
        "regular primary in a project named subagents"
    );
}
