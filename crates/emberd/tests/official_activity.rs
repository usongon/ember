use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime};

struct Fixture {
    home: PathBuf,
    daemon: Option<Child>,
}

impl Fixture {
    fn new() -> Self {
        // Keep the daemon's socket path short enough for macOS sockaddr_un.
        let home = Path::new("/tmp").join(format!("ember-{}", uuid::Uuid::new_v4().simple()));
        fs::DirBuilder::new().mode(0o700).create(&home).unwrap();
        Self { home, daemon: None }
    }

    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("HOME", &self.home)
            .env("PATH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures:/usr/bin:/bin:/usr/sbin:/sbin"))
            .current_dir(&self.home);
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        let out = self
            .command(env!("CARGO_BIN_EXE_ember"))
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn start(&mut self) {
        self.start_with_tick(1);
    }

    fn start_with_tick(&mut self, tick_secs: u64) {
        self.run(&[
            "config",
            "set",
            "--json",
            &json!({"tick_secs":tick_secs, "notify":false, "keep_awake_with_lid_closed":false}).to_string(),
        ]);
        let stderr = fs::File::create(self.home.join("daemon.log")).unwrap();
        self.daemon = Some(
            self.command(env!("CARGO_BIN_EXE_emberd"))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(stderr)
                .spawn()
                .unwrap(),
        );
        let socket = self
            .home
            .join("Library/Application Support/ember/ember.sock");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !socket.exists() {
            let exited = self.daemon.as_mut().unwrap().try_wait().unwrap().is_some();
            assert!(
                !exited && Instant::now() < deadline,
                "Daemon failed to start: {}",
                fs::read_to_string(self.home.join("daemon.log")).unwrap()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn hook(&self, tool: &str, input: Value) {
        let mut child = self
            .command(env!("CARGO_BIN_EXE_ember"))
            .args(["hook", tool])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{input}").unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{tool} {input}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let expected = if tool == "antigravity" && input["hookEventName"] == "Stop" {
            json!({"decision":""})
        } else {
            json!({})
        };
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            expected
        );
    }

    fn log(&self, relative: &str, rows: &[Value]) -> PathBuf {
        let path = self.home.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let mut file = fs::File::create(&path).unwrap();
        for row in rows {
            writeln!(file, "{row}").unwrap();
        }
        path
    }

    /// Poll the live IPC state. Counts are still visible when battery policy vetoes holding.
    fn expect(&self, tool: &str, sessions: usize, explicitly_ended: bool) -> Value {
        let agents = if sessions == 0 {
            json!([])
        } else {
            json!([{"name":tool,"sessions":sessions}])
        };
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let state: Value =
                serde_json::from_slice(&self.run(&["status", "--live", "--json"]).stdout).unwrap();
            let policy_blocked = state["status"] == "blocked";
            let expected_power = policy_blocked
                || if sessions > 0 {
                    state["status"] == "holding" && state["hold"] == true
                } else {
                    !explicitly_ended || (state["status"] == "idle" && state["hold"] == false)
                };
            if state["agents"] == agents && expected_power {
                return state;
            }
            assert!(
                Instant::now() < deadline,
                "Expected {agents}, explicitly_ended={explicitly_ended}; last live state {state}"
            );
            std::thread::sleep(Duration::from_millis(75));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(child) = self.daemon.as_mut() {
            let _ = child.kill();
            let _ = child.wait();
        }
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[test]
fn opt_in_cli_registers_and_removes_each_tool_independently() {
    let f = Fixture::new();
    let tools = ["antigravity", "codex", "qoder"];
    let status = || {
        serde_json::from_slice::<Value>(&f.run(&["integrate", "status", "--json"]).stdout).unwrap()
    };
    let original = status();
    for tool in tools {
        assert_eq!(original[tool]["installed"], false);
    }
    for tool in tools {
        f.run(&["integrate", tool]);
        let enabled = status();
        for other in tools {
            assert_eq!(
                enabled[other]["installed"],
                other == tool,
                "{other} after installing {tool}"
            );
        }
        f.run(&["integrate", tool, "--remove"]);
        assert_eq!(status(), original);
    }
}

fn set_age(path: &Path, seconds: u64) {
    fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(seconds))
        .unwrap();
}

#[test]
fn file_activity_wakes_the_engine_with_a_long_configured_tick() {
    let mut fixture = Fixture::new();
    let log = fixture.log(".qoder/projects/test/session.jsonl", &[
        json!({"type":"user","sessionId":"q","message":{"role":"user"}}),
    ]);
    fixture.start_with_tick(3600);
    fixture.expect("Qoder", 1, false);
    fs::remove_file(log).unwrap();
    fixture.expect("Qoder", 0, false);
}

#[test]
fn antigravity_hook_only_workers_rejoin_their_parent_after_a_daemon_restart() {
    let mut f = Fixture::new();
    let worker = f.log(
        ".gemini/antigravity/brain/worker/.system_generated/logs/transcript.jsonl",
        &[
            json!({"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE","step_index":1,
                 "content":"[Message] sender=parent content=Run the tests"}),
        ],
    );
    set_age(&worker, 3600);
    let hook = |name, id, idle| json!({"hookEventName":name,"conversationId":id,"fullyIdle":idle});
    for id in ["parent", "worker"] {
        f.hook("antigravity", hook("PreInvocation", id, false));
    }
    f.start();
    f.expect("Antigravity", 1, false);
    f.hook("antigravity", hook("Stop", "parent", true));
    f.expect("Antigravity", 1, false);
    f.hook("antigravity", hook("Stop", "worker", true));
    f.expect("Antigravity", 0, true);
}

#[test]
fn antigravity_file_and_official_hooks_share_identity_and_stop_ends_active_protection() {
    let mut f = Fixture::new();
    let rel = |id: &str| {
        format!(".gemini/antigravity/brain/{id}/.system_generated/logs/transcript.jsonl")
    };
    let turn = &[json!({"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE"})];
    let log = f.log(&rel("a"), turn);
    f.start();
    f.expect("Antigravity", 1, false);

    let event = |name: &str| json!({"hookEventName":name,"conversationId":"a"});
    f.hook("antigravity", event("PreInvocation"));
    // A second file-only chat coexists with the hooked one. The latter contributes once.
    let other = f.log(&rel("b"), turn);
    f.hook("antigravity", event("PostInvocation"));
    f.expect("Antigravity", 2, false);
    // Make a strictly hook-only and a strictly file-only chat, then retire the latter.
    set_age(&log, 3600);
    f.hook("antigravity", event("PostToolUse"));
    f.expect("Antigravity", 2, false);
    set_age(&other, 3600);
    f.expect("Antigravity", 1, false);

    let stop =
        |fully_idle| json!({"hookEventName":"Stop","conversationId":"a","fullyIdle":fully_idle});
    f.hook("antigravity", stop(false));
    f.expect("Antigravity", 1, false);
    // Fresh transcript still says Working. Official Stop is authoritative for this session.
    set_age(&log, 1);
    f.hook("antigravity", stop(true));
    f.expect("Antigravity", 0, true);
    set_age(&log, 3600);
    // fullyIdle:false is independently sufficient evidence even with a stale transcript.
    f.hook("antigravity", stop(false));
    f.expect("Antigravity", 1, false);
    f.hook("antigravity", stop(true));
    f.expect("Antigravity", 0, true);
}

#[test]
fn codex_clock_sleep_survives_daemon_start_without_a_live_hook() {
    let mut f = Fixture::new();
    let start = chrono::Utc::now() - chrono::Duration::seconds(960);
    let path = f.log(".codex/sessions/rollout-wait.jsonl", &[
        json!({"type":"session_meta","payload":{"id":"wait"}}),
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t"}}),
        json!({"type":"response_item","timestamp":start,"payload":{
            "type":"function_call","namespace":"clock","name":"sleep","call_id":"timer",
            "arguments":r#"{"duration_ms":1200000}"#}}),
    ]);
    let mut log = fs::OpenOptions::new().append(true).open(path).unwrap();
    log.set_modified(start.into()).unwrap();
    f.start();
    f.expect("Codex", 1, false);
    writeln!(log, "{}", json!({"type":"response_item","payload":{
        "type":"function_call_output","call_id":"timer","output":"interrupted"}})).unwrap();
    log.set_modified((start + chrono::Duration::seconds(1)).into()).unwrap();
    f.expect("Codex", 0, false);
}

#[test]
fn removing_codex_after_interrupt_does_not_restart_a_sleep_on_daemon_restart() {
    let mut f = Fixture::new();
    f.run(&["integrate", "codex"]);
    let start = chrono::Utc::now() - chrono::Duration::minutes(20);
    let timer = f.log(".codex/sessions/rollout-wait.jsonl", &[
        json!({"type":"session_meta","payload":{"id":"wait"}}),
        json!({"type":"event_msg","timestamp":start,"payload":{"type":"task_started","turn_id":"t"}}),
        json!({"type":"response_item","timestamp":start,"payload":{
            "type":"function_call","namespace":"clock","name":"sleep","call_id":"timer",
            "arguments":r#"{"duration_ms":2400000}"#}}),
    ]);
    set_age(&timer, 1200);
    f.start();
    f.expect("Codex", 1, false);
    f.hook("codex", json!({"hook_event_name":"Interrupt","session_id":"wait","turn_id":"t"}));
    f.expect("Codex", 0, true);
    let mut daemon = f.daemon.take().unwrap();
    daemon.kill().unwrap();
    daemon.wait().unwrap();
    fs::remove_file(f.home.join("Library/Application Support/ember/ember.sock")).unwrap();

    f.hook("codex", json!({"hook_event_name":"UserPromptSubmit","session_id":"hook-only"}));
    for _ in 0..2 {
        f.run(&["integrate", "codex", "--remove"]);
        let status: Value = serde_json::from_slice(&f.run(&["integrate", "status", "--json"]).stdout).unwrap();
        assert_eq!(status["codex"]["installed"], false);
        assert_eq!(status["codex"]["last_event_at"], Value::Null);
    }
    // A second chat proves the restarted daemon finished its first file scan.
    f.log(".codex/sessions/rollout-new.jsonl", &[
        json!({"type":"session_meta","payload":{"id":"new"}}),
        json!({"type":"event_msg","payload":{"type":"task_started"}}),
    ]);
    f.start();
    f.expect("Codex", 1, false);
}

#[test]
fn qoder_and_codex_hooks_cancel_live_file_sessions_and_preserve_manual_leases() {
    let mut f = Fixture::new();
    f.start();
    let qoder = |name: &str| json!({"hook_event_name":name,"session_id":"q"});
    f.log(
        ".qoder/projects/test/q.jsonl",
        &[json!({"type":"user","sessionId":"q","message":{"role":"user"}})],
    );
    f.hook("qoder", qoder("UserPromptSubmit"));
    f.expect("Qoder", 1, false);
    f.hook(
        "qoder",
        json!({"hook_event_name":"PostToolUseFailure","session_id":"q","is_interrupt":true}),
    );
    f.expect("Qoder", 0, true);
    for ending in ["StopFailure", "SessionEnd"] {
        f.hook("qoder", qoder("UserPromptSubmit"));
        f.expect("Qoder", 1, false);
        f.hook("qoder", qoder(ending));
        f.expect("Qoder", 0, true);
    }

    f.log(
        ".codex/sessions/rollout-c.jsonl",
        &[
            json!({"type":"session_meta","payload":{"id":"c","source":"cli"}}),
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
        ],
    );
    let codex =
        |name: &str, turn: &str| json!({"hook_event_name":name,"session_id":"c","turn_id":turn});
    f.hook("codex", codex("UserPromptSubmit", "first"));
    f.expect("Codex", 1, false);
    f.hook("codex", codex("Interrupt", "first"));
    f.expect("Codex", 0, true);
    f.hook("codex", codex("UserPromptSubmit", "second"));
    f.expect("Codex", 1, false);
    f.run(&[
        "config",
        "set",
        "--json",
        r#"{"disabled_presets":["codex"]}"#,
    ]);
    f.expect("Codex", 0, false);
    // Same display name and ID as the disabled official observer.
    f.run(&[
        "lease",
        "acquire",
        "--id",
        "c",
        "--task",
        "manual job",
        "--tool",
        "Codex",
    ]);
    f.hook("codex", codex("SessionEnd", "second"));
    let live = f.expect("Codex", 1, false);
    if live["status"] == "holding" {
        assert!(
            live["reasons"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["source"] == "lease" && r["task"] == "manual job")
        );
    }
    f.run(&["lease", "release", "--id", "c"]);
    f.expect("Codex", 0, true);
}
