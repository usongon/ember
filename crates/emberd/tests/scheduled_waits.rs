use chrono::{DateTime, Duration, Utc};
use emberd::{config::FileRule, evidence::file::FileSource, hooks::HookState};
use serde_json::{Value, json};
use std::{fs, path::PathBuf};

struct Session {
    root: PathBuf,
    path: PathBuf,
    start: DateTime<Utc>,
    files: FileSource,
}

impl Session {
    fn new(tool: &str) -> Self {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let (file, glob) = if tool == "qoder" {
            (".qoder/projects/repo/chat.jsonl", ".qoder/projects/**/*.jsonl")
        } else {
            (
                ".gemini/antigravity-cli/brain/chat/.system_generated/logs/transcript.jsonl",
                ".gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl",
            )
        };
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let files = FileSource::new(vec![FileRule {
            glob: root.join(glob).display().to_string(),
            freshness_window_secs: 180,
        }]);
        Self {
            root,
            path,
            files,
            start: Utc::now() - Duration::hours(2),
        }
    }

    fn write(&self, rows: &[Value]) {
        let temp = self.path.with_extension("tmp");
        fs::write(&temp, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
        fs::File::open(&temp)
            .unwrap()
            .set_modified(self.start.into())
            .unwrap();
        fs::rename(temp, &self.path).unwrap();
    }

    fn hook(&self, tool: &str) -> HookState {
        HookState {
            tool: tool.to_owned(),
            session_id: "chat".into(),
            active: false,
            turn_id: None,
            observed_at: self.start + Duration::seconds(10),
            guard_only: false,
            qoder_turn_stop: false,
            qoder_hard_stop_at: None,
            qoder_failure_at: None,
            codex_boundary_at: None,
        }
    }

    fn working(&mut self, seconds: i64, hooks: &[HookState]) -> bool {
        let now = self.start + Duration::seconds(seconds);
        self.files
            .evaluate_with_cutoff(now, hooks, Some(now - Duration::minutes(5)))
            .working
    }

    fn timer(&self, args: Value) -> Vec<Value> {
        vec![
            planner(json!([{"name":"run_command"},{"name":"schedule","args":args}])),
            json!({"type":"GENERIC","source":"MODEL","status":"RUNNING","created_at":self.start,
                "content":"Tool is running as a background task with task id: chat/task-1\nTask Description: Command"}),
            json!({"type":"GENERIC","source":"MODEL","status":"RUNNING","created_at":self.start,
                "content":"Tool is running as a background task with task id: chat/task-2\nTask Description: Timer: 20m, Prompt: ..."}),
            planner(json!([])),
        ]
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.root).unwrap();
    }
}

fn planner(calls: Value) -> Value {
    json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","tool_calls":calls})
}

#[test]
fn antigravity_recovers_a_quiet_one_shot_timer_beyond_hook_ttl_and_battery_cutoff() {
    let mut s = Session::new("antigravity");
    let mut timer = s.timer(json!({"DurationSeconds":"1200"}));
    timer.remove(1); // No accompanying shell output to keep the stop record alive.
    s.write(&timer);
    assert!(s.working(1000, &[]));
    let mut stop = s.hook("antigravity");
    stop.active = true;
    assert!(s.working(600, std::slice::from_ref(&stop)));
    stop.active = false;
    assert!(!s.working(1000, std::slice::from_ref(&stop)));
    assert!(
        s.files
            .pending_background_stop(s.start + Duration::seconds(1000), &stop)
    );
    assert!(s.working(1230, &[]));
    assert!(!s.working(1231, &[]));
    assert!(
        !s.files
            .pending_background_stop(s.start + Duration::seconds(1231), &stop)
    );

    s.write(&s.timer(json!({"DurationSeconds":u64::MAX})));
    assert!(s.working(3550, &[]));
    // Keep the file inside the discovery window without extending the call.
    fs::File::open(&s.path)
        .unwrap()
        .set_modified((s.start + Duration::minutes(4)).into())
        .unwrap();
    assert!(!s.working(3601, &[]));
}

#[test]
fn antigravity_retires_the_matching_timer_only() {
    let mut s = Session::new("antigravity");
    let rows = s.timer(json!({"DurationSeconds":1200}));
    let fired = |task: &str| {
        json!({"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE",
        "content":format!("[Message] sender={task} content=done")})
    };
    let kill = |task: &str| planner(json!([{"name":"manage_task","args":{"Action":"kill","TaskId":task}}]));
    for (end, expected) in [
        (fired("chat/task-1"), true),
        (fired("chat/task-2"), false),
        (kill("other/task-2"), true),
        (kill("chat/task-2"), false),
        (kill("task-2"), false),
        (
            json!({"source":"MODEL","type":"PLANNER_RESPONSE","status":"CANCELED"}),
            false,
        ),
    ] {
        let mut log = rows.clone();
        log.push(end.clone());
        s.write(&log);
        assert_eq!(s.working(1000, &[]), expected, "{end}");
    }
}

#[test]
fn antigravity_needs_both_a_bounded_schedule_and_a_dated_native_timer_receipt() {
    let mut s = Session::new("antigravity");
    for args in [
        json!({"DurationSeconds":"1200","CronExpression":"* * * * *"}),
        json!({"DurationSeconds":1200,"IsDaemon":true}),
        json!({"DurationSeconds":1200,"IsDaemon":"true"}),
        json!({"DurationSeconds":-1}),
        json!({"DurationSeconds":"0"}),
        json!({}),
    ] {
        s.write(&s.timer(args));
        assert!(!s.working(1000, &[]));
    }
    let mut rows = s.timer(json!({"DurationSeconds":"1200"}));
    s.write(&rows[..2]);
    assert!(!s.working(1000, &[]));
    rows[2]["created_at"] = Value::Null;
    s.write(&rows);
    assert!(!s.working(1000, &[]));
}

fn qoder_call(name: &str, id: &str, start: DateTime<Utc>) -> Value {
    json!({"type":"assistant","sessionId":"chat","timestamp":start,
        "message":{"content":[{"type":"tool_use","id":id,"name":name}]}})
}

fn qoder_result(id: &str, result: Value) -> Value {
    json!({"type":"user","sessionId":"chat","toolUseResult":result,
        "message":{"content":[{"type":"tool_result","tool_use_id":id,"is_error":false}]}})
}

fn monitor(start: DateTime<Utc>) -> Vec<Value> {
    vec![
        qoder_call("Monitor", "watch", start),
        qoder_result(
            "watch",
            json!({"taskId":"b12345678","timeoutMs":1200000,"persistent":false}),
        ),
        json!({"type":"assistant","sessionId":"chat","message":{"stop_reason":"end_turn"}}),
    ]
}

#[test]
fn monitor_outlives_turn_end_but_not_session_end_interrupt_or_timeout() {
    let mut s = Session::new("qoder");
    s.write(&monitor(s.start));
    let mut stop = s.hook("qoder");
    stop.qoder_turn_stop = true;
    assert!(s.working(600, std::slice::from_ref(&stop)));
    assert!(s.working(1000, &[]));
    assert!(s.working(1230, &[]));
    assert!(!s.working(1231, &[]));
    assert!(
        s.files
            .evaluate_with_events(s.start + Duration::seconds(1000), &[])
            .working
    );

    stop.qoder_turn_stop = false;
    assert!(!s.working(1000, std::slice::from_ref(&stop)));
    assert!(
        s.files
            .pending_background_stop(s.start + Duration::seconds(1000), &stop)
    );
    assert!(
        !s.files
            .pending_background_stop(s.start + Duration::seconds(1231), &stop)
    );
    stop.qoder_turn_stop = true;
    stop.qoder_hard_stop_at = Some(s.start);
    assert!(!s.working(600, std::slice::from_ref(&stop)));
    stop.qoder_hard_stop_at = Some(s.start - Duration::seconds(1));
    assert!(s.working(600, std::slice::from_ref(&stop)));
    stop.qoder_failure_at = Some(stop.observed_at);
    assert!(!s.working(600, &[stop]));
}

#[test]
fn only_matching_terminal_notifications_retire_a_monitor() {
    let mut s = Session::new("qoder");
    for (id, fields, expected) in [
        (
            "b12345678",
            "<summary>Monitor event: ok</summary><event>still running</event>",
            true,
        ),
        (
            "b12345678",
            "<summary>Monitor event: <event>[Monitor expired after 1m]</event></summary>",
            true,
        ),
        (
            "b12345678",
            "<summary>Monitor event: ok</summary>\n<event>[Monitor expired after 25m, 1 event delivered.]</event>",
            false,
        ),
        (
            "b12345678",
            "<tool-use-id>watch</tool-use-id><status>completed</status><summary>stream ended</summary>",
            false,
        ),
        (
            "b12345678",
            "<status>running</status><event>[Monitor expired after 1m]</event>",
            true,
        ),
        ("b87654321", "<status>completed</status>", true),
        ("b87654321", "<event>[Monitor expired after 1m]</event>", true),
    ] {
        let mut rows = monitor(s.start);
        let content = format!("<task-notification><task-id>{id}</task-id>{fields}</task-notification>");
        rows.push(
            json!({"type":"user","sessionId":"chat","origin":{"kind":"task-notification"},
            "message":{"content":content}}),
        );
        s.write(&rows);
        assert_eq!(s.working(600, &[]), expected, "{content}");
    }
}

#[test]
fn monitor_is_retired_by_task_stop_prompt_or_session_result() {
    let mut s = Session::new("qoder");
    for end in [
        vec![
            qoder_call("TaskStop", "stop", s.start),
            qoder_result("stop", json!({"task_id":"b12345678"})),
        ],
        vec![
            qoder_call("TaskStop", "stop", s.start),
            qoder_result("stop", json!({"stopped_task_id":"b12345678"})),
        ],
        vec![json!({"type":"user","sessionId":"chat","message":{"content":"new prompt"}})],
        vec![json!({"type":"result","sessionId":"chat"})],
    ] {
        let mut rows = monitor(s.start);
        rows.extend(end);
        s.write(&rows);
        assert!(!s.working(600, &[]), "{rows:?}");
    }
}

#[test]
fn monitor_requires_a_paired_successful_nonpersistent_receipt_and_is_capped() {
    let mut s = Session::new("qoder");
    let mut rows = monitor(s.start);
    rows[1]["toolUseResult"]["timeoutMs"] = json!(u64::MAX);
    s.write(&rows);
    assert!(s.working(3550, &[]));
    // Keep the file inside the discovery window without extending the call.
    fs::File::open(&s.path)
        .unwrap()
        .set_modified((s.start + Duration::minutes(4)).into())
        .unwrap();
    assert!(!s.working(3601, &[]));
    for (path, value) in [
        ("/1/toolUseResult/persistent", json!(true)),
        ("/1/toolUseResult/timeoutMs", json!(0)),
        ("/1/toolUseResult/taskId", json!("../chat")),
        ("/1/message/content/0/is_error", json!(true)),
        ("/1/message/content/0/tool_use_id", json!("different")),
        ("/0/message/content/0/name", json!("Bash")),
        ("/0/timestamp", Value::Null),
        ("/0/timestamp", json!(s.start + Duration::hours(1))),
    ] {
        let mut log = json!(monitor(s.start));
        *log.pointer_mut(path).unwrap() = value;
        s.write(log.as_array().unwrap());
        assert!(!s.working(600, &[]), "{path}");
    }
}

#[test]
fn a_longer_rewritten_notification_cannot_leave_a_monitor_running() {
    use std::io::Write;

    let mut s = Session::new("qoder");
    s.write(&monitor(s.start));
    assert!(s.working(600, &[]));
    let notification = |event| {
        let content = format!(
            "<task-notification><task-id>b12345678</task-id><event>{event}</event></task-notification>"
        );
        json!({"type":"user","sessionId":"chat","origin":{"kind":"task-notification"},
               "message":{"content":content}})
    };
    let original = fs::read_to_string(&s.path).unwrap();
    let mut log = fs::OpenOptions::new().append(true).open(&s.path).unwrap();
    writeln!(log, "{}", notification("still running")).unwrap();
    log.set_modified((s.start + Duration::seconds(1)).into()).unwrap();
    assert!(s.working(601, &[]));

    // Same inode, but the previous cursor is now in the middle of a row.
    let end = notification("[Monitor expired after 25m, 1 event delivered.]");
    fs::write(&s.path, format!("{original}{end}\n")).unwrap();
    log.set_modified((s.start + Duration::seconds(2)).into()).unwrap();
    assert!(!s.working(602, &[]));
}
