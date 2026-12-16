use chrono::{DateTime, Duration, Utc};
use emberd::{evidence::file::FileSource, hooks::HookState, presets::builtin_file_rules};
use serde_json::{Value, json};
use std::{
    fs,
    path::Path,
    process::{Child, Command},
};

const SESSION: &str = "session";
const TASK: &str = "b12345678";
const AGENT: &str = "aa1204ede10e3068c";

fn write(path: &Path, data: &[u8], at: DateTime<Utc>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
    fs::File::open(path)
        .unwrap()
        .set_modified(at.into())
        .unwrap();
}

fn log(path: &Path, rows: &[Value], at: DateTime<Utc>) {
    let content: String = rows.iter().map(|row| format!("{row}\n")).collect();
    write(path, content.as_bytes(), at);
}

struct Sleeper(Child);
impl Drop for Sleeper {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn background_shell_lifecycle() {
    // Production roots depend on HOME/TMPDIR. Run the fixture in its own process.
    let Some(dir) = std::env::var_os("EMBER_TEST_SILENT_SHELL") else {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&root).unwrap();
        let path = root.canonicalize().unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "background_shell_lifecycle", "--nocapture"])
            .env("HOME", &path)
            .env("TMPDIR", &path)
            .env("EMBER_TEST_SILENT_SHELL", &path)
            .status()
            .unwrap();
        fs::remove_dir_all(root).unwrap();
        assert!(status.success());
        return;
    };
    let dir = Path::new(&dir);
    let sleeper = Sleeper(Command::new("/bin/sleep").arg("40").spawn().unwrap());
    let call = Utc::now() - Duration::seconds(1);
    let receipt = call + Duration::minutes(2);
    let stop_at = receipt + Duration::seconds(8);
    let later = stop_at + Duration::minutes(4);
    let project = dir.join(".qoder/projects/-stored-project");
    let parent = project.join("session.jsonl");
    let child = project.join(format!("session/subagents/agent-{AGENT}.jsonl"));
    let output = dir.join(format!(
        "qoder-cli-{}/-alias/session-alias/tasks/{TASK}.output",
        unsafe { libc::getuid() }
    ));
    let bash = |pid: u32, started| {
        vec![
            json!({"type":"user","sessionId":SESSION,"timestamp":started,"message":{"content":"start"}}),
            json!({"type":"assistant","sessionId":SESSION,"timestamp":started,"message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash","id":"bash"}]}}),
            json!({"type":"user","sessionId":SESSION,"timestamp":receipt,"message":{"content":[{"type":"tool_result","tool_use_id":"bash"}]},"toolUseResult":{"kind":"backgrounded","taskId":TASK,"outputFile":output,"pid":pid,"processStarted":true}}),
            json!({"type":"assistant","sessionId":SESSION,"timestamp":stop_at,"message":{"stop_reason":"end_turn"}}),
        ]
    };
    let soft: HookState = serde_json::from_value(json!({"tool":"qoder","session_id":SESSION,"active":false,"observed_at":stop_at,"qoder_turn_stop":true})).unwrap();
    let hard = HookState {
        qoder_turn_stop: false,
        ..soft.clone()
    };
    let new_source = || FileSource::new(builtin_file_rules(&[], 180));
    let run = |src: &mut FileSource, event: &HookState, cutoff| {
        src.evaluate_with_cutoff(later, std::slice::from_ref(event), cutoff)
    };
    let mut rows = bash(sleeper.0.id(), call);
    log(&parent, &rows, stop_at);
    write(&output, b"fresh output", later);
    let mut src = new_source();
    assert!(
        run(&mut src, &soft, None).working,
        "owned primary output survives ordinary Stop"
    );
    assert!(
        !run(&mut src, &hard, None).working,
        "hard stop overrides even fresh writes"
    );
    write(&output, b"", call);
    // Neither a failed receipt read nor an incomplete primary directory can settle
    // cold recovery. The output mtime stays old after access is restored.
    use std::os::unix::fs::PermissionsExt;
    #[cfg(target_os = "macos")]
    {
        let permissions = fs::metadata(&parent).unwrap().permissions();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();
        write(&output, b"", DateTime::from_timestamp(42, 0).unwrap());
        let mut archived = new_source();
        let report = run(&mut archived, &soft, None);
        fs::set_permissions(&parent, permissions).unwrap();
        assert!(
            !report.working && archived.ready(),
            "pre-boot output must not initiate a receipt scan"
        );
        write(&output, b"", call);
    }
    for denied in [&parent, &project] {
        let permissions = fs::metadata(denied).unwrap().permissions();
        fs::set_permissions(denied, fs::Permissions::from_mode(0o000)).unwrap();
        let mut recovering = new_source();
        let blocked = run(&mut recovering, &soft, None);
        fs::set_permissions(denied, permissions).unwrap();
        assert!(!blocked.working);
        assert!(
            recovering
                .evaluate_with_events(later + Duration::seconds(6), std::slice::from_ref(&soft))
                .working,
            "recover stale empty output after access to {} returns",
            denied.display()
        );
    }
    // The output can cross its freshness boundary while the first asynchronous
    // alias lookup is queued. Keep the unresolved path until its owners publish.
    {
        use std::sync::{Mutex, mpsc};
        let (published, states) = mpsc::channel();
        let (release, gate) = mpsc::channel::<()>();
        let first = Mutex::new(Some(gate));
        log(&parent, &rows, call - Duration::hours(1));
        let mut watcher =
            FileSource::watching_with_callback(builtin_file_rules(&[], 180), move |_| {
                let _ = published.send(());
                if let Some(gate) = first.lock().unwrap().take() {
                    let _ = gate.recv();
                }
            });
        let timeout = std::time::Duration::from_secs(8);
        states.recv_timeout(timeout).unwrap();
        let initial = watcher.evaluate_with_events(stop_at, std::slice::from_ref(&soft));
        assert!(!initial.working && !watcher.ready());
        drop(release);
        states.recv_timeout(timeout).unwrap();
        assert!(
            run(&mut watcher, &soft, None).working,
            "fresh output became stale before the alias index published"
        );
        log(&parent, &rows, stop_at);
    }
    let mut src = new_source();
    assert!(
        run(&mut src, &soft, None).working,
        "cold start, stale 0-byte alias output, live process"
    );
    assert!(run(&mut src, &soft, Some(receipt - Duration::seconds(1))).working);
    assert!(
        !run(&mut src, &soft, Some(receipt + Duration::seconds(1))).working,
        "PID survival is not battery progress"
    );
    assert!(
        run(&mut src, &soft, None).working,
        "open lid restores live silent job"
    );
    assert!(!run(&mut src, &hard, None).working);
    let failed_window = bash(sleeper.0.id(), receipt - Duration::seconds(5));
    log(&parent, &failed_window, stop_at);
    assert!(
        !run(&mut new_source(), &soft, None).working,
        "process predates the shell call"
    );
    log(&parent, &rows, stop_at);
    let mut root = vec![
        json!({"type":"user","sessionId":SESSION,"timestamp":call-Duration::seconds(3),"message":{"content":"dispatch"}}),
        json!({"type":"assistant","sessionId":SESSION,"timestamp":call-Duration::seconds(2),"message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"Agent","id":"worker"}]}}),
        json!({"type":"user","sessionId":SESSION,"timestamp":call-Duration::seconds(1),"message":{"content":[{"type":"tool_result","tool_use_id":"worker"}]},"toolUseResult":{"isAsync":true,"status":"async_launched","agentId":AGENT}}),
        rows[3].clone(),
    ];
    for row in &mut rows {
        row["isSidechain"] = json!(true);
    }
    log(&parent, &root, stop_at);
    log(&child, &rows, stop_at);
    write(&output, b"compiling", later);
    let mut src = new_source();
    assert_eq!(
        run(&mut src, &soft, None).agents,
        [("Qoder".into(), 1)],
        "owned child Bash is grouped under its stopped parent"
    );
    root.push(json!({"type":"user","sessionId":SESSION,"isMeta":true,"timestamp":later,"origin":{"kind":"task-notification"},"message":{"content":format!("<task-notification><agent-id>{AGENT}</agent-id><status>completed</status></task-notification>")}}));
    log(&parent, &root, later);
    assert!(
        !run(&mut src, &soft, None).working,
        "a child's completion retires its background shell"
    );
    fs::remove_file(&child).unwrap();
    let mut rows = bash(sleeper.0.id(), call);
    log(&parent, &rows, stop_at);
    write(&output, b"", call);
    let mut src = new_source();
    assert!(run(&mut src, &soft, None).working);
    rows.push(json!({"type":"user","sessionId":SESSION,"isMeta":true,"origin":{"kind":"task-notification"},"message":{"content":format!("<task-notification><task-id>{TASK}</task-id><status>completed</status></task-notification>")}}));
    log(&parent, &rows, later);
    let finished = run(&mut src, &soft, None);
    assert!(
        !finished.working && finished.explicit_end,
        "completion retires a still-live PID"
    );
    rows.pop();
    log(&parent, &rows, stop_at);
    drop(sleeper);
    assert!(
        !run(&mut new_source(), &soft, None).working,
        "exited process cannot keep a stale empty file alive"
    );
}
