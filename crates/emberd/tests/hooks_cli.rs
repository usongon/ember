use chrono::{Duration, Utc};
use emberd::hooks::{HookState, clear_tool, read_valid};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        Self(PathBuf::from("/tmp").join(format!("ember-hooks-{}", uuid::Uuid::new_v4().simple())))
    }

    fn runtime(&self) -> PathBuf {
        self.0.join("Library/Application Support/ember")
    }

    fn cli(&self, args: &[&str]) -> String {
        let output = Command::new(env!("CARGO_BIN_EXE_ember"))
            .env("HOME", &self.0)
            .env_remove("CODEX_HOME")
            .env_remove("QODER_CONFIG_DIR")
            .env_remove("EMBER_UI_LANGUAGE")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn hook(&self, tool: &str, bytes: &[u8]) -> Vec<u8> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_ember"))
            .env("HOME", &self.0)
            .args(["hook", tool])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(bytes).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(output.stderr.is_empty(), "{output:?}");
        output.stdout
    }

    fn event(&self, tool: &str, event: Value) {
        let output = self.hook(tool, &serde_json::to_vec(&event).unwrap());
        let expect: &[u8] = if tool == "antigravity" && event["hookEventName"] == "Stop" {
            b"{\"decision\":\"\"}\n"
        } else {
            b"{}\n"
        };
        assert_eq!(output, expect);
    }

    fn state(&self, tool: &str) -> HookState {
        let mut found: Vec<_> = read_valid(&self.runtime(), Utc::now(), 300)
            .into_iter()
            .filter(|s| s.tool == tool)
            .collect();
        assert_eq!(found.len(), 1);
        found.pop().unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn diagnostics_distinguish_configured_hooks_from_enabled_presets() {
    let f = Home::new();
    let tools = ["antigravity", "codex", "qoder"];
    for tool in tools {
        f.cli(&["integrate", tool]);
        let event = if tool == "antigravity" {
            json!({"hookEventName":"PreInvocation", "conversationId":"diag-session"})
        } else {
            json!({"hook_event_name":"UserPromptSubmit", "session_id":"diag-session"})
        };
        f.event(tool, event);
    }
    for disabled in tools {
        f.cli(&["config", "set", "--json", &json!({"disabled_presets":[disabled]}).to_string()]);
        let status: Value = serde_json::from_str(&f.cli(&["integrate", "status", "--json"])).unwrap();
        for tool in tools {
            assert_eq!(status[tool]["installed"], true);
            assert!(status[tool]["last_event_at"].is_string());
            assert_eq!(status[tool]["preset_enabled"], tool != disabled, "{status}");
        }
        for args in [&["doctor"][..], &["integrate", "status"]] {
            let text = f.cli(args);
            let warnings = text.split_once("warnings:").expect(&text).1;
            let ignored: Vec<_> = warnings.lines().filter(|line| line.contains("忽略")).collect();
            assert_eq!(ignored.len(), 1, "{text}");
            assert!(ignored[0].contains(disabled) && ignored[0].contains("disabled_presets"), "{text}");
        }
    }
    f.cli(&["integrate", "qoder", "--remove"]);
    assert!(!f.cli(&["doctor"]).contains("忽略"));
    f.cli(&["integrate", "qoder"]);
    assert!(f.cli(&["doctor"]).lines().any(|line| line.contains("qoder") && line.contains("忽略")));
}

#[test]
fn antigravity_stops_only_when_idle_and_keeps_only_session_metadata() {
    let f = Home::new();
    let id = "ec33ebf9-0cba-4100-8142-c61503f6c587";
    for name in ["PreInvocation", "PostInvocation", "PostToolUse"] {
        f.event("antigravity", json!({"hookEventName":name, "conversationId":id,
            "lastUserInput":"sensitive", "workspacePaths":["/private/repo"], "toolCall":{"args":"sensitive"}}));
        assert!(f.state("antigravity").active);
    }
    for idle in [false, true] {
        f.event("antigravity", json!({"hookEventName":"Stop", "conversationId":id,
            "executionNum":0, "fullyIdle":idle, "continuationActive":false,"terminationReason":"NO_TOOL_CALL"}));
        assert_eq!(f.state("antigravity").active, !idle);
    }
    let dir = f.runtime().join("hooks/antigravity");
    let record = fs::read_dir(dir).unwrap().next().unwrap().unwrap();
    let saved: Value = serde_json::from_slice(&fs::read(record.path()).unwrap()).unwrap();
    assert_eq!(saved.as_object().unwrap().len(), 5);
    assert_eq!(saved["session_id"], id);
    assert!(!saved.to_string().contains("sensitive"));
    f.event(
        "antigravity",
        json!({"hookEventName":"PreInvocation", "conversationId":id}),
    );
    f.event(
        "antigravity",
        json!({"hookEventName":"Stop", "conversationId":id,"terminationReason":"USER_CANCELED"}),
    );
    assert!(!f.state("antigravity").active);
}

#[test]
fn codex_old_turn_and_late_tool_events_cannot_end_or_reopen_current_turn() {
    let f = Home::new();
    let event = |name, turn| {
        json!({"hook_event_name":name, "session_id":"thr_123", "turn_id":turn,
        "cwd":"/workspace", "permission_mode":"default", "prompt":"sensitive"})
    };
    f.event("codex", event("UserPromptSubmit", "A"));
    f.event("codex", event("UserPromptSubmit", "B"));
    f.event("codex", event("Stop", "A"));
    f.event("codex", event("Interrupt", "A"));
    f.event("codex", event("PostToolUse", "A"));
    assert!(f.state("codex").active);
    assert_eq!(f.state("codex").turn_id.as_deref(), Some("B"));
    f.event("codex", event("Interrupt", "B"));
    f.event("codex", event("PostToolUse", "B"));
    assert!(!f.state("codex").active);
    f.event("codex", event("UserPromptSubmit", "C"));
    f.event(
        "codex",
        json!({"hook_event_name":"SessionEnd", "session_id":"thr_123", "reason":"other"}),
    );
    assert!(!f.state("codex").active);
}

#[test]
fn qoder_observes_normal_completion_failures_and_explicit_interrupt() {
    let f = Home::new();
    let id = "会话-42";
    for name in ["Stop", "StopFailure", "SessionEnd", "PostToolUseFailure"] {
        f.event(
            "qoder",
            json!({"hook_event_name":"UserPromptSubmit", "session_id":id, "prompt":"private"}),
        );
        f.event("qoder", json!({"hook_event_name":"PostToolUseFailure", "session_id":id, "is_interrupt":false,
            "error_type":"execution_failed", "tool_name":"Bash", "tool_input":{"command":"private"}}));
        assert!(f.state("qoder").active);
        f.event("qoder", json!({"hook_event_name":name, "session_id":id, "is_interrupt":true, "reason":"other",
            "error_type":"server_error", "last_assistant_message":"private", "stop_hook_active":true}));
        assert!(!f.state("qoder").active);
    }
}

#[test]
fn expires_with_configured_ttl_and_removal_is_scoped() {
    let f = Home::new();
    for tool in ["qoder", "codex"] {
        f.event(
            tool,
            json!({"hook_event_name":"UserPromptSubmit", "session_id":"Same"}),
        );
    }
    f.event(
        "codex",
        json!({"hook_event_name":"UserPromptSubmit", "session_id":"same"}),
    );
    let now = Utc::now();
    assert_eq!(
        read_valid(&f.runtime(), now + Duration::minutes(14), 300).len(),
        3
    );
    f.event(
        "qoder",
        json!({"hook_event_name":"Stop", "session_id":"Same"}),
    );
    clear_tool(&f.runtime(), "codex").unwrap();
    let states = read_valid(&f.runtime(), now + Duration::minutes(16), 3600);
    assert_eq!(states.len(), 1);
    assert!(!states[0].active);
    assert!(read_valid(&f.runtime(), now + Duration::hours(25), u32::MAX).is_empty());
    assert!(emberd::hooks::read_for_activity(&f.runtime(), now + Duration::hours(25), u32::MAX, &[], |_| false).is_empty());
    assert_eq!(
        fs::read_dir(f.runtime().join("hooks/qoder"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn malformed_unknown_oversize_and_traversal_fail_open() {
    let f = Home::new();
    assert_eq!(f.hook("codex", b"not JSON"), b"{}\n");
    f.event(
        "qoder",
        json!({"hook_event_name":"SessionStart", "session_id":"new"}),
    );
    f.event(
        "antigravity",
        json!({"hookEventName":"Stop", "conversationId":"../escape", "fullyIdle":true}),
    );
    let event = json!({"hook_event_name":"UserPromptSubmit","session_id":"new","prompt":"x".repeat(4 * 1024 * 1024)});
    assert_eq!(
        f.hook("codex", &serde_json::to_vec(&event).unwrap()),
        b"{}\n"
    );
    assert!(!f.runtime().exists());
    fs::create_dir_all(&f.0).unwrap();
    fs::write(f.0.join("Library"), "unwritable runtime").unwrap();
    f.event(
        "antigravity",
        json!({"hookEventName":"Stop","conversationId":"a","fullyIdle":true}),
    );
}

#[test]
fn kick_is_delivered_without_waiting_for_a_daemon_reply() {
    let f = Home::new();
    fs::create_dir_all(f.runtime()).unwrap();
    let listener = UnixListener::bind(f.runtime().join("ember.sock")).unwrap();
    // Leave the listener untouched until the hook exits; an RPC waiting for a
    // response would time out here before returning.
    let start = std::time::Instant::now();
    f.event(
        "codex",
        json!({"hook_event_name":"UserPromptSubmit","session_id":"a","turn_id":"t"}),
    );
    assert!(start.elapsed() < std::time::Duration::from_secs(2));
    listener.set_nonblocking(true).unwrap();
    let (stream, _) = listener.accept().unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    assert_eq!(
        serde_json::from_str::<ember_proto::Request>(&line).unwrap(),
        ember_proto::Request::Kick
    );
}
