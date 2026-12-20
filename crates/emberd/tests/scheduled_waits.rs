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
    assert!(!s.files.pending_background_stop(s.start + Duration::seconds(1231), &stop));

    s.write(&s.timer(json!({"DurationSeconds":u64::MAX})));
    assert!(s.working(3550, &[]));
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
