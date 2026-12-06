use serde_json::{Value, json};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{Duration, Instant};

struct Fixture(PathBuf);

impl Fixture {
    fn new() -> Self {
        // Short path so the isolated socket fits in sockaddr_un.sun_path.
        let home = PathBuf::from("/tmp").join(format!("ember-{}", uuid::Uuid::new_v4().simple()));
        fs::create_dir(&home).unwrap();
        Self(home)
    }

    fn dir(&self) -> PathBuf {
        self.0.join("Library/Application Support/ember")
    }

    fn config(&self) -> PathBuf {
        self.dir().join("config.toml")
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_ember"));
        cmd.env("HOME", &self.0);
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command().args(args).output().unwrap()
    }

    fn get(&self) -> Value {
        let output = self.run(&["config", "get"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn set(&self, patch: &str) -> Output {
        self.run(&["config", "set", "--json", patch])
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn exchange(
    f: &Fixture,
    listener: &UnixListener,
    args: &[&str],
    response: Value,
) -> (Value, Output) {
    let mut child = f
        .command()
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    listener.set_nonblocking(true).unwrap();
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut stream = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(
                    child.try_wait().unwrap().is_none(),
                    "CLI exited without sending {args:?}"
                );
                assert!(
                    Instant::now() < deadline,
                    "CLI did not connect for {args:?}"
                );
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("{e}"),
        }
    };
    stream.set_nonblocking(false).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    let mut line = String::new();
    BufReader::new(&stream).read_line(&mut line).unwrap();
    writeln!(stream, "{response}").unwrap();
    (
        serde_json::from_str(&line).unwrap(),
        child.wait_with_output().unwrap(),
    )
}

#[test]
fn missing_config_defaults_and_can_be_created() {
    let f = Fixture::new();
    let cfg = f.get();
    assert_eq!(cfg["keep_awake_on_battery"], true);
    assert_eq!(cfg["keep_awake_with_lid_closed"], true);
    assert!(!f.config().exists());
    assert!(f.set(r#"{"keep_awake_on_battery":false}"#).status.success());
    assert_eq!(f.get()["keep_awake_on_battery"], false);
}

#[test]
fn invalid_existing_file_is_never_replaced() {
    let f = Fixture::new();
    fs::create_dir_all(f.dir()).unwrap();
    for original in [
        b"[broken".as_slice(),
        b"unknown_key = 1",
        b"tick_secs = 0",
        b"\xff\xff",
    ] {
        fs::write(f.config(), original).unwrap();
        let get = f.run(&["config", "get"]);
        let set = f.set(r#"{"tick_secs":3}"#);
        assert!(!get.status.success() && get.stdout.is_empty() && !get.stderr.is_empty());
        assert!(!set.status.success() && !set.stderr.is_empty());
        assert_eq!(fs::read(f.config()).unwrap(), original);
    }
    fs::remove_file(f.config()).unwrap();
    fs::create_dir(f.config()).unwrap();
    assert!(!f.run(&["config", "get"]).status.success());
    assert!(!f.set(r#"{"notify":false}"#).status.success());
    assert!(f.config().is_dir());
}

#[test]
fn linked_config_retains_its_target_and_permissions() {
    let f = Fixture::new();
    fs::create_dir_all(f.dir()).unwrap();
    let target = f.0.join("my-config.toml");
    symlink(&target, f.config()).unwrap();
    assert!(!f.run(&["config", "get"]).status.success());
    assert!(!f.set(r#"{"notify":false}"#).status.success());
    assert!(!target.exists());
    fs::write(&target, "notify = true\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    assert!(f.set(r#"{"notify":false}"#).status.success());
    assert_eq!(fs::read_link(f.config()).unwrap(), target);
    assert_eq!(fs::read_to_string(&target).unwrap(), "notify = false\n");
    assert_eq!(
        fs::metadata(target).unwrap().permissions().mode() & 0o777,
        0o640
    );
}

#[test]
fn invalid_patches_leave_bytes_unchanged() {
    let f = Fixture::new();
    fs::create_dir_all(f.dir()).unwrap();
    let original = b"# custom settings\nbattery_threshold = 99\n";
    fs::write(f.config(), original).unwrap();
    for patch in [
        "null",
        "[]",
        "false",
        "{",
        r#"{"grace_secs":-1}"#,
        r#"{"battery_threshold":100}"#,
        r#"{"battery_threshold":0}"#,
        r#"{"notify":null}"#,
        r#"{"unknown":true}"#,
    ] {
        assert!(
            !f.set(patch).status.success(),
            "unexpected success: {patch}"
        );
        assert_eq!(fs::read(f.config()).unwrap(), original);
    }
}

#[test]
fn process_rules_from_config_get_can_be_set_again() {
    let f = Fixture::new();
    fs::create_dir_all(f.dir()).unwrap();
    let original = "# My converter\n[[process_rules]]\nmatch = 'ffmpeg'\n";
    fs::write(f.config(), original).unwrap();
    let rules = f.get()["process_rules"].clone();
    assert_eq!(rules[0]["threshold_percent"], Value::Null);
    assert!(
        f.set(&json!({"process_rules":rules,"notify":false}).to_string())
            .status
            .success()
    );
    assert_eq!(f.get()["process_rules"], rules);
    assert!(fs::read_to_string(f.config()).unwrap().contains(original));
}

#[test]
fn independent_updates_preserve_latest_values_rules_and_comments() {
    let f = Fixture::new();
    fs::create_dir_all(f.dir()).unwrap();
    let rules = "# User rules\n[[process_rules]]\nmatch = 'ffmpeg'\nmode = 'cpu'\nthreshold_percent = 1.5\n\n[[file_rules]]\nglob = '~/work/*.log'\nfreshness_window_secs = 9\n";
    fs::write(
        f.config(),
        format!("# Power\nbattery_threshold = 99 # hand edited\ngrace_secs = 2700\n\n{rules}"),
    )
    .unwrap();
    let patches = [
        json!({"tick_secs":9}),
        json!({"battery_hysteresis":12}),
        json!({"notify":false}),
        json!({"keep_awake_with_lid_closed":false}),
        json!({"preset_freshness_secs":900}),
        json!({"disabled_presets":["codex"]}),
        json!({"lease_default_ttl_secs":33}),
    ];
    let mut jobs: Vec<_> = patches
        .iter()
        .map(|v| {
            f.command()
                .args(["config", "set", "--json", &v.to_string()])
                .stdout(std::process::Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    for job in &mut jobs {
        assert!(job.wait().unwrap().success());
    }
    let cfg = f.get();
    for patch in patches {
        for (key, value) in patch.as_object().unwrap() {
            assert_eq!(&cfg[key], value, "{key}");
        }
    }
    assert_eq!(cfg["battery_threshold"], 99);
    assert_eq!(cfg["grace_secs"], 2700);
    assert_eq!(cfg["process_rules"][0]["threshold_percent"], 1.5);
    assert_eq!(cfg["file_rules"][0]["freshness_window_secs"], 9);
    assert!(f.set(r#"{"battery_threshold":1}"#).status.success());
    let text = fs::read_to_string(f.config()).unwrap();
    assert!(text.contains("# Power\nbattery_threshold = 1 # hand edited"));
    assert!(text.contains(rules));
}

#[test]
fn live_status_ignores_even_a_readable_cache() {
    let f = Fixture::new();
    fs::create_dir_all(f.dir()).unwrap();
    fs::write(f.dir().join("state.json"), r#"{"cached":true}"#).unwrap();
    let live = f.run(&["status", "--live", "--json"]);
    assert!(!live.status.success());
    assert!(live.stdout.is_empty());
    assert!(!live.stderr.is_empty());
    let cached = f.run(&["status", "--json"]);
    assert!(cached.status.success());
    assert_eq!(
        serde_json::from_slice::<Value>(&cached.stdout).unwrap(),
        json!({"cached":true})
    );
}

#[test]
fn live_json_is_a_state_payload_and_daemon_failure_returns_an_error() {
    let f = Fixture::new();
    fs::create_dir_all(f.dir()).unwrap();
    let listener = UnixListener::bind(f.dir().join("ember.sock")).unwrap();
    let live = json!({
        "type":"state", "tick_at":"2026-12-06T12:00:00Z", "daemon_version":"fixture-daemon",
        "idle_protected":true, "status":"holding", "hold":true, "reasons":[], "agents":[],
        "manual":"on", "manual_until":"2026-12-06T13:00:00Z", "desired_disablesleep":false,
        "battery":{"percent":null, "charging":true, "present":false, "veto":false, "stale":false},
        "helper":{"connected":false, "version":null, "actual":null}, "warnings":[]
    });
    let args = &["status", "--live", "--json"];
    let (request, output) = exchange(&f, &listener, args, live);
    assert_eq!(request, json!({"type":"status"}));
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let state: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(state.get("type").is_none());
    assert_eq!(state["daemon_version"], "fixture-daemon");
    assert_eq!(state["manual_until"], "2026-12-06T13:00:00Z");
    assert_eq!(state["battery"]["present"], false);
    let (_, error) = exchange(
        &f,
        &listener,
        args,
        json!({"type":"err","code":"busy","message":"busy"}),
    );
    assert!(!error.status.success() && error.stdout.is_empty());
}

#[test]
fn mode_commands_send_distinct_requests() {
    let f = Fixture::new();
    fs::create_dir_all(f.dir()).unwrap();
    let listener = UnixListener::bind(f.dir().join("ember.sock")).unwrap();
    for (args, request) in [
        (&["on", "--for", "1h"][..], "on_for_hour"),
        (&["on"], "on"),
        (&["off"], "off"),
        (&["auto"], "auto"),
    ] {
        let (sent, output) = exchange(&f, &listener, args, json!({"type":"ok"}));
        assert!(output.status.success());
        assert_eq!(sent["type"], request);
    }
    assert!(!f.run(&["on", "--for", "2h"]).status.success());
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}
