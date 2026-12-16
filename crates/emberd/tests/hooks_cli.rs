use chrono::{Duration, Utc};
use emberd::hooks::{HookState, clear_tool, read_valid};
use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Stdio};

struct Home(PathBuf);

#[path = "cases/codex_plugin.rs"]
mod codex_plugin;

impl Home {
    fn new() -> Self {
        Self(PathBuf::from("/tmp").join(format!("ember-hooks-{}", uuid::Uuid::new_v4().simple())))
    }

    fn runtime(&self) -> PathBuf {
        self.0.join("Library/Application Support/ember")
    }

    fn cli(&self, args: &[&str]) -> String {
        let output = self.command()
            .env("EMBER_UI_LANGUAGE", "zh-Hans")
            .args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn command(&self) -> Command {
        let mut cli = Command::new(env!("CARGO_BIN_EXE_ember"));
        cli.env("HOME", &self.0)
            .env("PATH", concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures:/usr/bin:/bin"))
            .env_remove("CODEX_HOME")
            .env_remove("QODER_CONFIG_DIR")
            .env_remove("EMBER_UI_LANGUAGE");
        cli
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
fn codex_diagnostics_follow_current_hook_positions_and_preserve_user_approvals() {
    let f = Home::new();
    let codex = f.0.join(".codex");
    fs::create_dir_all(&codex).unwrap();
    let hooks = codex.join("hooks.json");
    let config = codex.join("config.toml");
    let unrelated = r#"{"hooks":[{"type":"command","command":"true"}]}"#;
    fs::write(&hooks, format!(r#"{{"hooks":{{"Stop":[{unrelated}]}}}}"#)).unwrap();
    let approval = format!("[hooks.state.\"{}:stop:0:0\"]\ntrusted_hash = \"sha256:unrelated\"\n", hooks.display());
    fs::write(&config, &approval).unwrap();
    let install = f.command().env("EMBER_TEST_LEGACY", "1")
        .args(["integrate", "codex"]).output().unwrap();
    assert!(install.status.success() && String::from_utf8_lossy(&install.stdout).contains("/hooks"));
    let status = || serde_json::from_str::<Value>(&f.cli(&["integrate", "status", "--json"])).unwrap()["codex"].clone();
    let missing = status();
    assert_eq!(missing["installed"], true);
    assert_eq!(missing["update_available"], true);
    assert!(missing["warning"].as_str().is_some_and(|w| w.contains("Stop") && w.contains("/hooks")), "{missing}");
    assert!(f.cli(&["doctor"]).split_once("warnings:").unwrap().1.contains("/hooks"));
    assert_eq!(fs::read_to_string(&config).unwrap(), approval);

    // These values were reported by the native Codex hooks/list for these exact handlers.
    let mut reviewed = approval;
    for (event, index, hash) in [
        ("stop", 1, "aa6e0aabe4e3f83a9c86bc57539dafc5f2d4b435e1dba4c1229866c569291d3b"),
        ("post_tool_use", 0, "5ffb1640dacf8a644f907913d0024aec4b5a3f174b0daba97bf8ec1758ce4026"),
        ("user_prompt_submit", 0, "effc4e4c16d1b7b9b71d44fc69281fd81d4d71ab3e44fadf222de81fd4b84366"),
        ("session_end", 0, "a1d8897b3a6eaf14a345f47702085501a3a7c2d7dd39cf2530561237c4a035db"),
        ("interrupt", 0, "377288423dc8d9bfcd676a098d1bf84959d7ce77fdb3be9765ff84e9e9626f4a"),
    ] {
        reviewed.push_str(&format!("[hooks.state.\"{}:{event}:{index}:0\"]\ntrusted_hash = \"sha256:{hash}\"\n", hooks.display()));
    }
    fs::write(&config, &reviewed).unwrap();
    assert!(status()["warning"].is_null());
    let disabled = format!("{reviewed}enabled = false\n");
    fs::write(&config, &disabled).unwrap();
    let warning = status()["warning"].as_str().unwrap().to_owned();
    assert!(warning.contains("Interrupt") && warning.contains("停用"), "{warning}");
    let changed = reviewed.replace("377288423dc8d9bf", "0000000000000000");
    fs::write(&config, &changed).unwrap();
    assert!(status()["warning"].as_str().unwrap().contains("Interrupt"));
    fs::write(&config, &reviewed).unwrap();
    let mut contents = serde_json::from_slice::<Value>(&fs::read(&hooks).unwrap()).unwrap();
    contents["hooks"]["Stop"].as_array_mut().unwrap().insert(0, serde_json::from_str(unrelated).unwrap());
    fs::write(&hooks, contents.to_string()).unwrap();
    assert!(status()["warning"].as_str().unwrap().contains("Stop"));
    assert_eq!(fs::read_to_string(&config).unwrap(), reviewed);
    fs::write(&config, "private_token = 'confidential'\n[invalid").unwrap();
    let malformed = status();
    assert_eq!(malformed["installed"], true);
    assert!(malformed["warning"].as_str().unwrap().contains("config.toml"));
    assert!(!malformed.to_string().contains("confidential"));
}

#[test]
fn codex_install_and_doctor_use_the_terminal_or_app_language() {
    let f = Home::new();
    for args in [&["integrate", "codex"][..], &["doctor"]] {
        let mut cli = f.command();
        cli.args(args).env("LC_ALL", "en_US.UTF-8");
        let result = cli.output().unwrap();
        assert!(result.status.success());
        assert!(String::from_utf8(result.stdout).unwrap().contains("No saved Codex hook approvals"));
        let result = cli.env("EMBER_UI_LANGUAGE", "zh-Hans").output().unwrap();
        assert!(result.status.success());
        assert!(String::from_utf8(result.stdout).unwrap().contains("未找到 Codex 的 Hook 授信记录"));
    }
}

#[test]
fn diagnostic_reads_leave_expired_hook_records_for_the_daemon() {
    let f = Home::new();
    f.event("codex", json!({"hook_event_name":"Stop", "session_id":"expired"}));
    let dir = f.runtime().join("hooks/codex");
    let path = fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
    let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    record["observed_at"] = json!(Utc::now() - Duration::days(3));
    let contents = record.to_string();
    fs::write(&path, &contents).unwrap();
    f.cli(&["integrate", "status", "--json"]);
    f.cli(&["doctor"]);
    assert_eq!(fs::read_to_string(path).unwrap(), contents);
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
        let stopped = f.state("qoder");
        assert!(!stopped.active);
        let record = serde_json::to_value(&stopped).unwrap();
        assert_eq!(record.get("qoder_turn_stop"), (name == "Stop").then_some(&Value::Bool(true)));
        f.event("qoder", json!({"hook_event_name":"PostToolUse", "session_id":id}));
        assert_eq!(f.state("qoder"), stopped);
        if name != "Stop" {
            f.event("qoder", json!({"hook_event_name":"Stop", "session_id":id}));
            let next = f.state("qoder");
            if name == "StopFailure" {
                assert!(next.qoder_turn_stop, "a later ordinary Stop still ends the foreground");
                assert_eq!(next.qoder_failure_at, stopped.qoder_failure_at);
            } else {
                assert_eq!(next, stopped, "a trailing Stop must preserve {name}");
            }
        }
    }
}

#[test]
fn legacy_qoder_stop_stays_authoritative_until_a_new_start() {
    let f = Home::new();
    let dir = f.runtime().join("hooks/qoder");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("71.json"); // hex encoding of the session ID "q"
    let legacy = json!({"tool":"qoder","session_id":"q","active":false,
        "observed_at":Utc::now() - Duration::seconds(1),"turn_id":null});
    fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let saved = f.state("qoder");
    assert_eq!(serde_json::to_value(&saved).unwrap(), legacy);
    let event = |name| json!({"hook_event_name":name,"session_id":"q"});
    f.event("qoder", event("Stop"));
    assert_eq!(f.state("qoder"), saved);
    f.event("qoder", event("UserPromptSubmit"));
    let active = f.state("qoder");
    assert!(active.active);
    assert_eq!(serde_json::to_value(&active).unwrap()["qoder_hard_stop_at"], legacy["observed_at"]);
    f.event("qoder", event("Stop"));
    let current: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(current["qoder_turn_stop"], true);
    assert_eq!(current["qoder_hard_stop_at"], legacy["observed_at"]);
    assert_eq!(current["active"], false);
}

#[test]
fn qoder_callback_preserves_the_previous_hard_stop_even_after_its_active_hook_expires() {
    let f = Home::new();
    let event = |name| json!({"hook_event_name":name,"session_id":"q"});
    f.event("qoder", event("SessionEnd"));
    let hard_stop = f.state("qoder");
    for name in ["UserPromptSubmit", "PostToolUse"] {
        f.event("qoder", event(name));
        let callback = f.state("qoder");
        assert!(callback.active);
        let record = serde_json::to_value(&callback).unwrap();
        assert_eq!(record["qoder_hard_stop_at"], json!(hard_stop.observed_at));
        assert!(record.get("qoder_turn_stop").is_none());
    }
    let later = Utc::now() + Duration::minutes(20);
    for _ in 0..2 {
        let guards = emberd::hooks::read_for_activity(&f.runtime(), later, 900, &[], |stop| {
            !stop.active && stop.observed_at == hard_stop.observed_at
        });
        assert_eq!(guards, std::slice::from_ref(&hard_stop));
    }
    f.event("qoder", event("Stop"));
    let next_stop = serde_json::to_value(f.state("qoder")).unwrap();
    assert_eq!(next_stop["qoder_turn_stop"], true);
    assert_eq!(next_stop["qoder_hard_stop_at"], json!(hard_stop.observed_at));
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

#[test]
fn qoder_child_failures_do_not_replace_the_parent_observation() {
    let f = Home::new();
    let id = "parent";
    f.event("qoder", json!({"hook_event_name":"UserPromptSubmit","session_id":id}));
    let initial = f.state("qoder");
    for name in ["StopFailure", "PostToolUseFailure"] {
        f.event("qoder", json!({"hook_event_name":name,"session_id":id,"agent_id":"a1111111111111111",
            "agent_type":"Explore","is_interrupt":true}));
        assert_eq!(f.state("qoder"), initial, "{name} was scoped to the child");
        f.event("qoder", json!({"hook_event_name":name,"session_id":id,"is_interrupt":true,
            "transcript_path":"/project/parent/subagents/agent-a1111111111111111.jsonl"}));
        assert_eq!(f.state("qoder"), initial, "{name} carried the child transcript path");
    }
    f.event("qoder", json!({"hook_event_name":"StopFailure","session_id":id}));
    let failed = serde_json::to_value(f.state("qoder")).unwrap();
    assert_eq!(failed["active"], false);
    assert_eq!(failed["qoder_failure_at"], failed["observed_at"]);
    assert!(failed["qoder_hard_stop_at"].is_null());
}

#[test]
fn doctor_keeps_the_background_services_warning_for_other_codex_profiles() {
    let f = Home::new();
    fs::create_dir_all(f.runtime()).unwrap();
    let listener = UnixListener::bind(f.runtime().join("ember.sock")).unwrap();
    let foreground = f.0.join(".codex/hooks.json");
    let background = f.0.join("other/hooks.json");
    let expected = [(Some(background.as_path()), true), (Some(foreground.as_path()), false), (None, true)];
    for (source, keep) in expected {
        let response = json!({"type":"doctor","helper":{"connected":false},"desired_disablesleep":false,
            "assertions":[],"config_valid":true,"warnings":["[codex-hooks] background approval missing"],
            "leases":[],"file_rules":[],"codex_hooks_path":source});
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (mut client, _) = listener.accept().unwrap();
                let mut request = String::new();
                BufReader::new(&client).read_line(&mut request).unwrap();
                writeln!(client, "{response}").unwrap();
            });
            let report = f.cli(&["doctor"]);
            assert_eq!(report.contains("background approval missing"), keep, "{report}");
        });
    }
}

fn codex_sleep(f: &Home, id: Option<&str>, start: chrono::DateTime<Utc>) -> emberd::config::FileRule {
    let path = f.0.join(".codex/sessions/rollout-chat.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let meta = json!({"type":"session_meta","payload":{"id":"chat"}});
    let turn = json!({"type":"event_msg","timestamp":start,"payload":{"type":"turn_started","turn_id":id}});
    let timer = json!({"type":"response_item","timestamp":start,"payload":{
        "type":"function_call","namespace":"clock","name":"sleep","call_id":"c",
        "arguments":r#"{"duration_ms":2400000}"#}});
    fs::write(&path, format!("{meta}\n{turn}\n{timer}\n")).unwrap();
    fs::File::open(&path).unwrap().set_modified(start.into()).unwrap();
    emberd::config::FileRule { glob: path.display().to_string(), freshness_window_secs: 180 }
}

fn old_sleep(f: &Home) -> emberd::config::FileRule {
    codex_sleep(f, Some("t"), Utc::now() - Duration::minutes(20))
}

fn codex_on_battery(f: &Home, rule: &emberd::config::FileRule, at: chrono::DateTime<Utc>) -> bool {
    let mut files = emberd::evidence::file::FileSource::new(vec![rule.clone()]);
    let events = emberd::hooks::read_for_activity(&f.runtime(), at, 900, &[], |stop| {
        files.pending_background_stop(at, stop)
    });
    files.evaluate_with_cutoff(at, &events, Some(at - Duration::minutes(5))).working
}

#[test]
fn codex_interrupt_survives_missing_or_partial_rollout_on_restart() {
    for missing in [true, false] {
        let f = Home::new();
        let rule = old_sleep(&f);
        let log = &rule.glob;
        let bytes = fs::read(log).unwrap();
        let time = fs::metadata(log).unwrap().modified().unwrap();
        f.event("codex", json!({"hook_event_name":"Interrupt","session_id":"chat","turn_id":"t"}));
        f.cli(&["integrate", "codex", "--remove"]);
        if missing {
            fs::remove_file(log).unwrap();
        } else {
            fs::write(log, &bytes[..bytes.len()-7]).unwrap();
            fs::File::open(log).unwrap().set_modified(time).unwrap();
        }
        assert!(!codex_on_battery(&f, &rule, Utc::now()));
        fs::write(log, bytes).unwrap();
        fs::File::open(log).unwrap().set_modified(time).unwrap();
        assert!(!codex_on_battery(&f, &rule, Utc::now()), "cancelled wait revived, missing={missing}");
    }
}

#[test]
fn codex_dated_wait_in_a_new_turn_supersedes_an_interrupt_even_without_a_start_timestamp() {
    let f = Home::new();
    let rule = old_sleep(&f);
    f.event("codex", json!({"hook_event_name":"Interrupt","session_id":"chat","turn_id":"t"}));
    let start = Utc::now() + Duration::minutes(1);
    let mut file = fs::OpenOptions::new().append(true).open(&rule.glob).unwrap();
    writeln!(file, "{}", json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"u"}})).unwrap();
    writeln!(file, "{}", json!({"type":"response_item","timestamp":start,"payload":{
        "type":"function_call","namespace":"clock","name":"sleep","call_id":"d",
        "arguments":r#"{"duration_ms":2400000}"#}})).unwrap();
    file.set_modified(start.into()).unwrap();
    assert!(codex_on_battery(&f, &rule, start + Duration::minutes(10)));
    f.cli(&["integrate", "codex", "--remove"]);
    assert!(codex_on_battery(&f, &rule, start + Duration::minutes(20)));
}

#[test]
fn codex_only_a_prompt_replaces_a_wait_when_either_turn_id_is_missing() {
    for (rollout, prompt) in [(Some("t"), None), (None, Some("new")), (None, None)] {
        let f = Home::new();
        let rule = codex_sleep(&f, rollout, Utc::now() - Duration::minutes(20));
        let event = |name| f.event("codex", json!({"hook_event_name":name,"session_id":"chat","turn_id":prompt}));
        let later = |minutes| codex_on_battery(&f, &rule, Utc::now() + Duration::minutes(minutes));
        f.event("codex", json!({"hook_event_name":"PostToolUse","session_id":"chat","turn_id":"t"}));
        assert!(later(10), "a heartbeat alone cannot replace a wait");
        f.event("codex", json!({"hook_event_name":"Interrupt","session_id":"chat","turn_id":"t"}));
        event("UserPromptSubmit");
        event("PostToolUse");
        assert!(!later(10) && !later(16), "rollout={rollout:?}, prompt={prompt:?}");
    }
}

#[test]
fn codex_reconnect_accepts_new_turn_events_without_reopening_the_old_turn() {
    for name in ["PostToolUse", "Interrupt"] {
        let f = Home::new();
        let event = |name, turn| f.event("codex", json!({"hook_event_name":name,"session_id":"chat","turn_id":turn}));
        f.cli(&["integrate", "codex"]);
        event("Interrupt", "old");
        f.cli(&["integrate", "codex", "--remove"]);
        f.cli(&["integrate", "codex"]);
        event("PostToolUse", "old");
        assert!(read_valid(&f.runtime(), Utc::now(), 900).is_empty());
        let rule = codex_sleep(&f, Some("new"), Utc::now());
        event(name, "new");
        assert_eq!(f.state("codex").active, name == "PostToolUse");
        assert_eq!(codex_on_battery(&f, &rule, Utc::now() + Duration::minutes(10)), name == "PostToolUse");
    }
}

#[test]
fn codex_progress_after_reconnect_respects_the_prior_interrupt_without_a_rollout_turn_id() {
    let f = Home::new();
    let rule = codex_sleep(&f, None, Utc::now() - Duration::minutes(20));
    f.event("codex", json!({"hook_event_name":"Interrupt","session_id":"chat","turn_id":"t"}));
    f.cli(&["integrate", "codex", "--remove"]);
    f.cli(&["integrate", "codex"]);
    f.event("codex", json!({"hook_event_name":"PostToolUse","session_id":"chat","turn_id":"u"}));
    assert!(f.state("codex").active);
    for minutes in [10, 16] {
        assert!(!codex_on_battery(&f, &rule, Utc::now() + Duration::minutes(minutes)));
    }
}

#[test]
fn codex_expired_prompt_is_only_a_boundary_for_the_next_hook_writer() {
    let f = Home::new();
    let rule = old_sleep(&f);
    fs::remove_file(&rule.glob).unwrap();
    f.event("codex", json!({"hook_event_name":"UserPromptSubmit","session_id":"chat","turn_id":"t"}));
    assert!(!codex_on_battery(&f, &rule, Utc::now() + Duration::minutes(16)));
    f.event("codex", json!({"hook_event_name":"PostToolUse","session_id":"chat","turn_id":"u"}));
    assert_eq!(f.state("codex").turn_id.as_deref(), Some("u"));
}

#[test]
fn expired_or_disconnected_codex_prompt_only_blocks_waits_from_older_turns() {
    use emberd::{evidence::file::FileSource, hooks};
    let f = Home::new();
    let rule = old_sleep(&f);
    for disconnect in [false, true] {
        for (turn, waiting) in [("t", true), ("new", false)] {
            f.event("codex", json!({"hook_event_name":"UserPromptSubmit","session_id":"chat","turn_id":turn}));
            let at = if disconnect {
                f.cli(&["integrate", "codex", "--remove"]);
                Utc::now()
            } else {
                Utc::now() + Duration::minutes(16)
            };
            assert!(read_valid(&f.runtime(), at, 900).is_empty());
            for cutoff in [None, Some(at - Duration::minutes(5))] {
                let mut files = FileSource::new(vec![rule.clone()]);
                let events = hooks::read_for_activity(&f.runtime(), at, 900, &[], |e| files.pending_background_stop(at, e));
                let report = files.evaluate_with_cutoff(at, &events, cutoff);
                assert_eq!(report.working, waiting, "turn={turn}, disconnect={disconnect}");
                assert_eq!(report.agents, if waiting { vec![("Codex".into(), 1)] } else { vec![] });
                assert!(report.reasons.iter().all(|reason| reason.source == "file"));
            }
        }
    }
}

#[test]
fn disconnected_codex_stops_survive_housekeeping_only_until_the_timer_ends() {
    use emberd::{config::Config, evidence::file::FileSource, hooks};

    // Housekeeping resolves the preset from HOME. Isolate it from the developer's logs.
    if std::env::var_os("EMBER_TIMER_CLEANUP_TEST").is_none() {
        let home = Home::new();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "disconnected_codex_stops_survive_housekeeping_only_until_the_timer_ends"])
            .env("HOME", &home.0).env("CODEX_HOME", home.0.join(".codex"))
            .env("EMBER_TIMER_CLEANUP_TEST", "1").status().unwrap();
        assert!(status.success());
        return;
    }
    let f = Home::new();
    let mut rule = old_sleep(&f);
    let sessions = f.0.join(".codex/sessions");
    fs::write(sessions.join("ordinary.jsonl"), concat!(
        "{\"type\":\"session_meta\",\"payload\":{\"id\":\"ordinary\"}}\n",
        "{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n"
    )).unwrap();
    rule.glob = sessions.join("*.jsonl").display().to_string();
    for id in ["chat", "ordinary"] {
        f.event("codex", json!({"hook_event_name":"Interrupt","session_id":id,"turn_id":"t"}));
    }
    f.cli(&["integrate", "codex", "--remove"]);
    let now = Utc::now();
    let cfg = Config {
        disabled_presets: vec!["codex".into()],
        file_rules: vec![rule],
        ..Config::default()
    };
    hooks::prune_disabled(&f.runtime(), &cfg, now);
    let records = || fs::read_dir(f.runtime().join("hooks/codex")).unwrap().count();
    assert_eq!(records(), 1, "housekeeping must retain only the interrupted timer");
    for (minutes, pending) in [(0, true), (16, true), (21, false)] {
        let at = now + Duration::minutes(minutes);
        let cutoff = Some(at - Duration::minutes(5));
        let mut files = FileSource::new(cfg.file_rules.clone());
        assert_eq!(files.evaluate_with_cutoff(at, &[], cutoff).working, pending);
        let stops = hooks::read_for_activity(&f.runtime(), at, 900, &[], |stop| files.pending_background_stop(at, stop));
        assert_eq!(stops.len(), usize::from(pending));
        assert!(!files.evaluate_with_cutoff(at, &stops, cutoff).working);
    }
    assert_eq!(records(), 0, "the timer deadline releases its stop");
}

#[test]
fn housekeeping_prunes_disabled_sessions_but_keeps_live_task_guards() {
    if std::env::var_os("EMBER_HOOK_CLEANUP_TEST").is_none() {
        let home = Home::new();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "housekeeping_prunes_disabled_sessions_but_keeps_live_task_guards"])
            .env("HOME", &home.0).env("EMBER_HOOK_CLEANUP_TEST", "1").status().unwrap();
        assert!(status.success());
        return;
    }
    let f = Home::new();
    for id in ["old", "current"] {
        f.event("codex", json!({"hook_event_name":"Stop","session_id":id}));
    }
    f.event("antigravity", json!({"hookEventName":"Stop","conversationId":"guard","fullyIdle":true}));
    let now = Utc::now();
    for tool in ["codex", "antigravity"] {
        for entry in fs::read_dir(f.runtime().join("hooks").join(tool)).unwrap().flatten() {
            let path = entry.path();
            let mut record: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            if record["session_id"] != "current" {
                record["observed_at"] = json!(now - Duration::days(9));
                fs::write(path, record.to_string()).unwrap();
            }
        }
    }
    let brain = f.0.join(".gemini/antigravity/brain");
    let primary = brain.join("guard/.system_generated/logs/transcript.jsonl");
    fs::create_dir_all(primary.parent().unwrap()).unwrap();
    let prompt = json!({"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE","timestamp":now-Duration::days(10)});
    let task = json!({"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: guard/task-7"});
    fs::write(&primary, format!("{prompt}\n{task}\n")).unwrap();
    let cfg = emberd::config::Config {
        disabled_presets: vec!["codex".into(), "antigravity".into()],
        file_rules: vec![emberd::config::FileRule {
            glob: brain.join("*/.system_generated/logs/transcript.jsonl").display().to_string(),
            freshness_window_secs: 180,
        }],
        ..Default::default()
    };
    let count = |tool| fs::read_dir(f.runtime().join("hooks").join(tool)).unwrap().count();
    emberd::hooks::prune_disabled(&f.runtime(), &cfg, now);
    assert_eq!(count("codex"), 1);
    assert_eq!(count("antigravity"), 1);
    fs::remove_file(primary).unwrap();
    emberd::hooks::prune_disabled(&f.runtime(), &cfg, now);
    assert_eq!(count("antigravity"), 0);
}
