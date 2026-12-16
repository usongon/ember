use chrono::{DateTime, Duration, Utc};
use emberd::evidence::file::FileSource;
use emberd::hooks::HookState;
use emberd::presets::builtin_file_rules;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

fn put(path: &Path, body: &[u8], time: DateTime<Utc>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    fs::File::open(path)
        .unwrap()
        .set_modified(time.into())
        .unwrap();
}

fn transcript(path: &Path, rows: &[Value], time: DateTime<Utc>) {
    let mut bytes = Vec::new();
    for row in rows {
        serde_json::to_writer(&mut bytes, row).unwrap();
        bytes.push(b'\n');
    }
    put(path, &bytes, time);
}

#[test]
fn stock_cli_progress() {
    // These tests use the production presets, including their process-level
    // HOME and temp-root resolution, isolated from the user's actual sessions.
    if std::env::var_os("EMBER_TEST_CLI_HOME").is_none() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir_all(&dir).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "stock_cli_progress", "--nocapture"])
            .env("HOME", &dir)
            .env("TMPDIR", &dir)
            .env("CLAUDE_CODE_TMPDIR", &dir)
            .env("EMBER_TEST_CLI_HOME", &dir)
            .status()
            .unwrap();
        fs::remove_dir_all(dir).unwrap();
        assert!(status.success());
        return;
    }
    let home = std::path::PathBuf::from(std::env::var_os("EMBER_TEST_CLI_HOME").unwrap());
    // Advance evaluation time while preserving the real creation order.
    let now = Utc::now() + Duration::minutes(20) + Duration::seconds(2);
    let cutoff = now - Duration::minutes(5);
    let old = now - Duration::minutes(20);
    let session = "10c76fc4-b2de-4c46-bf68-929f3795ad2a";
    let task = "b12345678";
    for (name, cli, label) in [
        ("claude", "claude", "Claude Code"),
        ("qoder", "qoder-cli", "Qoder"),
    ] {
        let log = home.join(format!(".{name}/projects/-project/{session}.jsonl"));
        let output = home.join(format!(
            "{cli}-{}/-project/{session}/tasks/{task}.output",
            unsafe { libc::getuid() }
        ));
        let other = output
            .ancestors()
            .nth(3)
            .unwrap()
            .join(format!("other-session/tasks/{task}.output"));
        let prompt =
            json!({"type":"user","sessionId":session,"message":{"role":"user","content":"start"}});
        let call = json!({"type":"assistant","sessionId":session,"message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash","id":"call"}]}});
        let launch = if name == "qoder" {
            json!({"kind":"backgrounded","taskId":task,"outputFile":output})
        } else {
            json!({"backgroundTaskId":task})
        };
        let receipt = json!({"type":"user","sessionId":session,"message":{"content":[{"type":"tool_result","tool_use_id":"call","content":"private output"}]},"toolUseResult":launch});
        let mut rows = vec![prompt.clone(), call.clone(), receipt.clone()];
        transcript(&log, &rows, old);
        put(&other, b"other session", now);
        put(
            &output.with_file_name("b00000000.output"),
            b"unrelated task",
            now,
        );
        put(&output, b"no progress", old);
        let mut src = FileSource::new(builtin_file_rules(&[], 180));
        let tick = |src: &mut FileSource, hooks: &[HookState]| {
            src.evaluate_with_cutoff(now, hooks, Some(cutoff))
        };
        assert!(
            !tick(&mut src, &[]).working,
            "{name}: unrelated writes and an old owned output"
        );
        put(&output, b"child-only update", now);
        assert_eq!(
            tick(&mut src, &[]).agents,
            [(label.to_owned(), 1)],
            "{name}: silent parent with active task"
        );
        let scoped_start = rows.clone();
        rows.push(json!({"type":"assistant","sessionId":session,"message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"TaskStop","id":"stop-call"}]}}));
        rows.push(json!({"type":"user","sessionId":session,"message":{"content":[{"type":"tool_result","tool_use_id":"stop-call"}]},"toolUseResult":{"task_id":task,"task_type":"local_bash"}}));
        transcript(&log, &rows, old);
        assert!(
            !tick(&mut src, &[]).working,
            "{name}: successful TaskStop retires just this launch"
        );
        rows = scoped_start;
        transcript(&log, &rows, old);
        if name == "qoder" {
            let stop = HookState {
                codex_boundary_at: None, guard_only: false,
                qoder_turn_stop: false,
                qoder_hard_stop_at: None,
                qoder_failure_at: None,
                tool: name.into(),
                session_id: session.into(),
                active: false,
                observed_at: now,
                turn_id: None,
            };
            assert!(!tick(&mut src, &[stop]).working, "official Stop");
        }
        rows.push(
            json!({"type":"assistant","sessionId":session,"message":{"stop_reason":"end_turn"}}),
        );
        transcript(&log, &rows, old);
        assert!(
            tick(&mut src, &[]).working,
            "{name}: background shell outlives its model reply"
        );
        rows.push(json!({"type":"system","subtype":"task_notification","sessionId":session,"task_id":task,"status":"completed"}));
        transcript(&log, &rows, now);
        assert!(
            !tick(&mut src, &[]).working,
            "{name}: completed task cannot renew a finished model turn"
        );
        rows.pop();
        rows.push(prompt);
        transcript(&log, &rows, old);
        assert!(
            !tick(&mut src, &[]).working,
            "{name}: old task from the previous turn"
        );
        rows.clear();
        rows.push(receipt);
        transcript(&log, &rows, old);
        assert!(
            !tick(&mut src, &[]).working,
            "{name}: receipt with no matching shell invocation"
        );
        fs::remove_file(log).unwrap();
    }

    let qoder_project = home.join(".qoder/projects/-stored-project");
    let canonical_log = qoder_project.join(format!("{session}.jsonl"));
    let alias_out = home.join(format!(
        "qoder-cli-{}/-temp-project/temp-session/tasks/{task}.output",
        unsafe { libc::getuid() }
    ));
    let native_spelling = alias_out.to_string_lossy();
    let native_spelling = if native_spelling.starts_with("/private/var/")
        || native_spelling.starts_with("/private/tmp/")
    {
        native_spelling.strip_prefix("/private").unwrap()
    } else {
        &native_spelling
    };
    let qoder_rows = [
        json!({"type":"user","sessionId":session,"timestamp":old-Duration::seconds(1),"message":{"role":"user","content":"run"}}),
        json!({"type":"assistant","sessionId":session,"message":{"stop_reason":"tool_use","content":[{"type":"tool_use","name":"Bash","id":"call"}]}}),
        json!({"type":"user","sessionId":session,"timestamp":old,"message":{"content":[{"type":"tool_result","tool_use_id":"call"}]},
            "toolUseResult":{"kind":"backgrounded","taskId":task,"outputFile":native_spelling}}),
        json!({"type":"assistant","sessionId":session,"message":{"stop_reason":"end_turn"}}),
    ];
    let cold = || FileSource::new(builtin_file_rules(&[], 180));
    let tick = |src: &mut FileSource| src.evaluate_with_cutoff(now, &[], Some(cutoff));
    for sidechain in [false, true] {
        let log = if sidechain {
            transcript(&canonical_log, &qoder_rows[..1], old);
            qoder_project
                .join(session)
                .join("subagents/agent-worker.jsonl")
        } else {
            canonical_log.clone()
        };
        let mut worker_rows = qoder_rows.clone();
        if sidechain {
            for row in &mut worker_rows {
                row["isSidechain"] = json!(true);
            }
        }
        transcript(&log, &worker_rows, old);
        put(
            &alias_out,
            b"progress under different temp session and project",
            now,
        );
        let mut src = cold();
        assert_eq!(
            tick(&mut src).agents,
            [("Qoder".to_owned(), 1)],
            "cold alias lookup, sidechain={sidechain}"
        );
        if sidechain {
            let mut new_turn = qoder_rows[0].clone();
            new_turn["timestamp"] = json!(old + Duration::seconds(1));
            transcript(
                &canonical_log,
                std::slice::from_ref(&new_turn),
                old + Duration::seconds(1),
            );
            assert!(
                !tick(&mut src).working,
                "the parent's new turn does not inherit the old child"
            );
            let mut late_launch = worker_rows.clone();
            late_launch[2]["timestamp"] = json!(old + Duration::seconds(2));
            transcript(&log, &late_launch, old + Duration::seconds(2));
            assert!(
                !tick(&mut src).working,
                "a previous worker cannot acquire ownership by launching after the new prompt"
            );
            new_turn["type"] = json!("result");
            transcript(
                &canonical_log,
                &[qoder_rows[0].clone(), new_turn],
                old + Duration::seconds(1),
            );
            assert!(
                !tick(&mut src).working,
                "explicit parent termination suppresses the late worker launch"
            );
            transcript(&log, &worker_rows, old);
            transcript(&canonical_log, &qoder_rows[..1], old);
        } else {
            let (send, receive) = std::sync::mpsc::channel();
            let mut watching =
                FileSource::watching_with_callback(builtin_file_rules(&[], 180), move |checked| {
                    let _ = send.send(checked);
                });
            let timeout = std::time::Duration::from_secs(10);
            receive
                .recv_timeout(timeout)
                .expect("initial history baseline");
            let initial = tick(&mut watching);
            if !initial.working {
                assert!(
                    !watching.ready(),
                    "a missing alias index cannot authorize sleep"
                );
            }
            let deadline = std::time::Instant::now() + timeout;
            while !tick(&mut watching).working || !watching.ready() {
                receive
                    .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                    .expect("Qoder receipt-index publication");
            }
            assert!(!watching.refresh_for_sleep());
            while !receive
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .expect("pre-sleep check")
            {}
            assert!(watching.refresh_for_sleep());
            assert!(tick(&mut watching).working && watching.ready());
        }
        let stop = HookState {
            codex_boundary_at: None, guard_only: false,
            qoder_turn_stop: false,
            qoder_hard_stop_at: None,
            qoder_failure_at: None,
            tool: "qoder".into(),
            session_id: session.into(),
            active: false,
            observed_at: now,
            turn_id: None,
        };
        assert!(
            !src.evaluate_with_cutoff(now, std::slice::from_ref(&stop), Some(cutoff))
                .working
        );
        let mut completed = worker_rows.to_vec();
        completed.push(json!({"type":"attachment","sessionId":session,"attachment":{"type":"queued_command",
            "commandMode":"task-notification","prompt":"<task-notification>\n<task-id>b12345678</task-id>\n<status>completed</status>\n<summary>Done</summary>\n</task-notification>"}}));
        transcript(&log, &completed, old);
        assert!(
            !tick(&mut src).working,
            "harness notification retires the task behind the alias"
        );
        fs::remove_file(log).unwrap();
    }
    fs::remove_file(canonical_log).unwrap();
    let mut src = FileSource::new(builtin_file_rules(&[], 180));
    let tick = |src: &mut FileSource| src.evaluate_with_cutoff(now, &[], Some(cutoff));
    let buddy = home.join(format!(".codebuddy/projects/-project/{session}.jsonl"));
    let output = home.join(format!(
        "codebuddy-{}/-project/{session}/bg-tasks/A123Bc.stderr.log",
        unsafe { libc::getuid() }
    ));
    let mut rows = vec![
        json!({"type":"session-meta","sessionId":session,"meta":{}}),
        json!({"type":"message","role":"user","content":"run"}),
        json!({"type":"function_call","name":"Bash","callId":"call","status":"completed"}),
        json!({"type":"function_call_result","name":"Bash","callId":"call","status":"completed",
            "providerData":{"toolResult":{"backgroundTask":{"status":"running","taskId":"A123Bc"}}}}),
        json!({"type":"turn-metrics","durationMs":1000,"tokenDelta":100}),
    ];
    transcript(&buddy, &rows, old);
    put(&output, b"old", old);
    put(
        &output.with_file_name("unlaun.stdout.log"),
        b"different native task",
        now,
    );
    let other = output
        .ancestors()
        .nth(3)
        .unwrap()
        .join("other-session/bg-tasks/A123Bc.stderr.log");
    put(&other, b"foreign session", now);
    assert!(
        !tick(&mut src).working,
        "WorkBuddy only accepts an owned, fresh task"
    );
    put(&output, b"new stderr output", now);
    assert_eq!(tick(&mut src).agents, [("WorkBuddy".to_owned(), 1)]);
    rows.push(json!({"type":"message","role":"user","providerData":{"isMeta":true,"backgroundTaskNotification":true},
        "content":[{"type":"input_text","text":"<task-notification>\n<task-id>A123Bc</task-id>\n<status>completed</status>\n<summary>Done</summary>\n</task-notification>"}]}));
    transcript(&buddy, &rows, old);
    assert!(!tick(&mut src).working, "WorkBuddy task-level completion");
    rows.pop();
    rows.push(json!({"type":"acp-terminal-state","stopReason":"cancelled"}));
    transcript(&buddy, &rows, now);
    assert!(
        !tick(&mut src).working,
        "WorkBuddy explicit cancellation with fresh output"
    );
    fs::remove_file(buddy).unwrap();

    let sdk =
        home.join("Library/Application Support/QwenWorkCN/logs/day/qodercli/qoder-agent-sdk.log");
    put(&sdk, b"SDK activity", now);
    assert_eq!(tick(&mut src).agents, [("千问办公".to_owned(), 1)]);
    put(&sdk, b"old SDK activity", old);
    put(
        &sdk.with_file_name("unattributed-child.output"),
        b"unrelated progress",
        now,
    );
    assert!(
        !tick(&mut src).working,
        "QwenWork provides an SDK log without a native per-session child attribution"
    );
}
