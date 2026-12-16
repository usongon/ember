use super::configure_at;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let base = std::env::temp_dir().join(format!("ember-integration-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&base).unwrap();
        Self(base)
    }

    fn run(&self, tool: &str, action: &str) -> Result<String, String> {
        configure_at(tool, action, &self.0, None, None)
    }

    // Seed a build 12 profile independently of any Codex installed on the host.
    fn install_shared(&self, tool: &str) {
        if tool == "codex" {
            let path = self.0.join(".codex/hooks.json");
            let path = if path.is_symlink() { path.canonicalize().unwrap() } else { path };
            super::shared::configure(&path, tool, super::CODEX, super::Action::Install, |_, _| {}).unwrap();
        } else {
            self.run(tool, "install").unwrap();
        }
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn read(path: &Path) -> Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn shared_config_preserves_other_hooks_and_settings_across_retries() {
    for (tool, source) in [
        ("codex", ".codex/hooks.json"),
        ("qoder", ".qoder/settings.json"),
    ] {
        let home = Home::new();
        let path = home.0.join(source);
        home.run(tool, "status").unwrap();
        home.run(tool, "remove").unwrap();
        assert!(!path.parent().unwrap().exists());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{"config":{"z": 12345678901234567890123456, "a": 1.0200}, "hooks":{"Stop":[{"hooks":[{"type":"command","command":"my-command"}]}],"PreToolUse":[{"matcher":"*","hooks":[]}]}}"#;
        fs::write(&path, original).unwrap();
        home.install_shared(tool);
        let installed = fs::read_to_string(&path).unwrap();
        assert!(installed.contains(r#"{"z": 12345678901234567890123456, "a": 1.0200}"#));
        assert_eq!(read(&path)["hooks"]["Stop"].as_array().unwrap().len(), 2);
        home.install_shared(tool);
        assert_eq!(fs::read_to_string(&path).unwrap(), installed);
        home.run(tool, "remove").unwrap();
        assert_eq!(
            read(&path),
            serde_json::from_str::<Value>(original).unwrap()
        );
        let once = fs::read_to_string(&path).unwrap();
        home.run(tool, "remove").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), once);
    }
}

#[test]
fn malformed_and_ambiguous_shared_config_survives() {
    let home = Home::new();
    let path = home.0.join(".qoder/settings.json");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    for before in [
        "",
        "{broken",
        "null",
        r#"{"hooks":null}"#,
        r#"{"hooks":{"Stop":"oops"}}"#,
        r#"{"hooks":{"Stop":[null]}}"#,
        r#"{"hooks":{"Stop":[{"hooks":{"foo":1}}]}}"#,
        r#"{"hooks": {}, "hooks":{}}"#,
    ] {
        fs::write(&path, before).unwrap();
        for action in ["status", "install", "remove"] {
            assert!(home.run("qoder", action).is_err(), "{before} {action}");
            assert_eq!(fs::read_to_string(&path).unwrap(), before);
        }
    }
}

#[test]
fn native_plugin_events_and_foreign_files_survive_removal() {
    let home = Home::new();
    home.run("antigravity", "install").unwrap();
    let plugin = home.0.join(".gemini/config/plugins/ember");
    let events = read(&plugin.join("hooks.json"))["ember"].clone();
    assert_eq!(events.as_object().unwrap().len(), 4);
    for event in ["PreInvocation", "PostInvocation", "Stop"] {
        assert_eq!(events[event][0]["type"], "command");
    }
    assert_eq!(events["PostToolUse"][0]["matcher"], "*");
    assert_eq!(events["PostToolUse"][0]["hooks"][0]["type"], "command");
    home.run("antigravity", "remove").unwrap();
    assert!(!plugin.exists());
    home.run("antigravity", "install").unwrap();
    let notes = plugin.join("notes");
    fs::write(&notes, "keep").unwrap();
    home.run("antigravity", "remove").unwrap();
    assert_eq!(fs::read_to_string(&notes).unwrap(), "keep");
    assert!(!plugin.join("hooks.json").exists());
}

#[test]
fn user_changes_and_foreign_plugin_are_never_overwritten() {
    let home = Home::new();
    let plugin = home.0.join(".gemini/config/plugins/ember");
    fs::create_dir_all(&plugin).unwrap();
    let manifest = plugin.join("plugin.json");
    fs::write(&manifest, r#"{"name":"ember","description":"my plugin"}"#).unwrap();
    for action in ["install", "remove"] {
        assert!(home.run("antigravity", action).is_err());
        assert_eq!(read(&manifest)["description"], "my plugin");
    }

    home.run("qoder", "install").unwrap();
    let path = home.0.join(".qoder/settings.json");
    let mut config = read(&path);
    config["hooks"]["Stop"][0]["hooks"][0]["timeout"] = json!(60);
    fs::write(&path, config.to_string()).unwrap();
    assert!(home.run("qoder", "install").is_err());
    assert_eq!(read(&path), config);
    let _ = home.run("qoder", "remove");
    assert_eq!(read(&path)["hooks"]["Stop"][0]["hooks"][0]["timeout"], 60);
}

#[test]
fn concurrent_registration_repairs_partial_config_at_custom_linked_root() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let home = Home::new();
    let config_root = home.0.join("profile");
    fs::create_dir(&config_root).unwrap();
    let target = home.0.join("dotfile");
    fs::write(&target, r#"{"policy": {"enabled":false}}"#).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o640)).unwrap();
    let file = config_root.join("settings.json");
    symlink(&target, &file).unwrap();
    let install = || configure_at("qoder", "install", &home.0, None, Some(&config_root)).unwrap();
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(install);
        }
    });
    let mut config = read(&file);
    for event in super::QODER {
        assert_eq!(config["hooks"][event].as_array().unwrap().len(), 1);
    }
    config["hooks"]
        .as_object_mut()
        .unwrap()
        .remove("UserPromptSubmit");
    fs::write(&target, config.to_string()).unwrap();
    let status = configure_at("qoder", "status", &home.0, None, Some(&config_root)).unwrap();
    assert!(status.contains("5/6"));
    install();
    assert!(file.is_symlink());
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o777,
        0o640
    );
    assert!(!home.0.join(".qoder").exists());
    configure_at("qoder", "remove", &home.0, None, Some(&config_root)).unwrap();
    assert_eq!(read(&file), json!({"policy":{"enabled":false}}));
}

#[test]
fn plugin_with_one_missing_file_can_be_repaired_and_removed() {
    let home = Home::new();
    let root = home.0.join(".gemini/config");
    fs::create_dir_all(&root).unwrap();
    let global_hooks = root.join("hooks.json");
    fs::write(&global_hooks, "unrelated existing file").unwrap();
    home.run("antigravity", "install").unwrap();
    let manifest = root.join("plugins/ember/plugin.json");
    let source = fs::read(&manifest).unwrap();
    fs::remove_file(&manifest).unwrap();
    assert!(home.run("antigravity", "status").unwrap().contains("1/2"));
    home.run("antigravity", "install").unwrap();
    assert_eq!(fs::read(&manifest).unwrap(), source);
    fs::remove_file(&manifest).unwrap();
    home.run("antigravity", "remove").unwrap();
    assert!(!root.join("plugins/ember").exists());
    assert_eq!(
        fs::read_to_string(global_hooks).unwrap(),
        "unrelated existing file"
    );
}

#[test]
fn registered_shell_commands_return_neutral_json_when_ember_is_missing_or_broken() {
    use std::{
        io::Write,
        os::unix::fs::PermissionsExt,
        process::{Command, Stdio},
    };
    let home = Home::new();
    let binary = home.0.join("fixture-ember");
    for binary_present in [false, true] {
        if binary_present {
            fs::write(
                &binary,
                "#!/bin/sh\n/bin/cat >/dev/null\nprintf 'bad output'\nexit 2\n",
            )
            .unwrap();
            fs::set_permissions(&binary, fs::Permissions::from_mode(0o700)).unwrap();
        }
        for (tool, event, output) in [
            ("codex", "Interrupt", "{}\n"),
            ("qoder", "Stop", "{}\n"),
            ("antigravity", "PostInvocation", "{}\n"),
            ("antigravity", "Stop", "{\"decision\":\"\"}\n"),
        ] {
            let handler = super::handler(tool, event);
            let command = handler["command"]
                .as_str()
                .unwrap()
                .replace("/usr/local/bin/ember", binary.to_str().unwrap());
            let mut child = Command::new("/bin/sh")
                .args(["-c", &command])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(b"{\"message\":\"private input\"}")
                .unwrap();
            let result = child.wait_with_output().unwrap();
            assert!(result.status.success());
            assert_eq!(result.stdout, output.as_bytes());
            assert!(result.stderr.is_empty());
        }
    }
}

#[test]
fn codex_default_and_explicit_home_use_native_keys_even_for_linked_dotfiles() {
    use std::os::unix::fs::symlink;
    let f = Home::new();
    let root = f.0.join("actual");
    let alias = f.0.join(".codex");
    fs::create_dir(&root).unwrap();
    symlink(&root, &alias).unwrap();
    let target = f.0.join("user-hooks");
    fs::write(&target, "{}").unwrap();
    symlink(&target, root.join("hooks.json")).unwrap();
    f.install_shared("codex");
    // Keep one registration to isolate the effect of its key. Diagnostics still report 1/5.
    let mut hooks = read(&target);
    hooks["hooks"].as_object_mut().unwrap().retain(|name, _| name == "Stop");
    fs::write(&target, hooks.to_string()).unwrap();
    let config = root.join("config.toml");
    for (explicit, native_home) in [(None, alias.clone()), (Some(alias.as_path()), root.canonicalize().unwrap())] {
        let key = native_home.join("hooks.json");
        let text = format!("[hooks.state.\"{}:stop:0:0\"]\ntrusted_hash = \"sha256:aa6e0aabe4e3f83a9c86bc57539dafc5f2d4b435e1dba4c1229866c569291d3b\"\n", key.display());
        fs::write(&config, &text).unwrap();
        let s = super::run("codex", super::Action::Status, &f.0, explicit, None).unwrap();
        let warning = s.warning.unwrap();
        assert!(warning.contains("1/5") && !warning.contains("/hooks"), "{warning}");
        assert_eq!(fs::read_to_string(&config).unwrap(), text);
    }
}

#[test]
fn codex_snapshot_tracks_changes_without_waiting_for_the_configuration_writer() {
    use std::time::{Duration, Instant};
    let f = Home::new();
    let root = f.0.join(".codex");
    let hooks = root.join("hooks.json");
    let config = root.join("config.toml");
    let now = Instant::now();
    let mut cache = super::CodexWarning::default();
    let mut check = |sec| cache.refresh_at(&f.0, None, now + Duration::from_secs(sec));
    assert!(check(0).is_none());
    fs::create_dir(&root).unwrap();
    fs::write(&hooks, "{malformed third-party hook").unwrap();
    assert!(check(60).is_none());
    fs::write(&hooks, "{}").unwrap();
    f.install_shared("codex");
    let lock = fs::File::open(&root).unwrap();
    lock.lock().unwrap();
    let message = std::thread::scope(|scope| {
        let (sender, receiver) = std::sync::mpsc::channel();
        let check = &mut check;
        scope.spawn(move || { let _ = sender.send(check(120)); });
        let result = receiver.recv_timeout(Duration::from_secs(2));
        drop(lock); // Unblock a regressed reader before failing the test.
        result.expect("the daemon waited on the Codex configuration writer").unwrap()
    });
    assert!(message.starts_with(super::CODEX_WARNING_PREFIX) && message.contains("/hooks"));
    fs::write(&config, "[features]\nhooks = false\n").unwrap();
    assert_eq!(check(150).as_deref(), Some(message.as_str()));
    let disabled = check(180).unwrap();
    assert_ne!(disabled, message);
    fs::write(&config, "[feature").unwrap();
    assert!(check(240).unwrap().contains("config.toml"));
    fs::write(&hooks, "{malformed secret-hook-arguments").unwrap();
    let malformed = check(300).unwrap();
    assert!(malformed.contains("hooks.json") && !malformed.contains("secret"));
    fs::remove_file(&hooks).unwrap();
    assert!(check(360).is_none());
}

#[test]
fn passive_codex_configuration_reads_are_bounded_and_reject_named_pipes() {
    let f = Home::new();
    let path = f.0.join("config.toml");
    fs::File::create(&path).unwrap().set_len(5 * 1024 * 1024).unwrap();
    assert!(super::read_status_file(&path).is_err());
    fs::remove_file(&path).unwrap();
    let created = std::process::Command::new("mkfifo").arg(&path).status().unwrap();
    assert!(created.success());
    assert!(super::read_status_file(&path).is_err());
}

#[test]
fn codex_reference_approvals_apply_to_the_native_v1_commands_only() {
    // When changing these definitions, obtain the new reference values via Codex
    // hooks/list on an isolated, untrusted installation before updating this fixture.
    let command = r#"/bin/sh -c 'if [ -x /usr/local/bin/ember ]; then /usr/local/bin/ember hook codex >/dev/null 2>&1; else /bin/cat >/dev/null; fi; printf "%s\n" "$1"' ember-lifecycle-v1 '{}'"#;
    for &event in super::CODEX {
        assert_eq!(
            super::handler("codex", event),
            json!({"type":"command", "command":command, "timeout":if event == "Interrupt" { 1 } else { 2 }}),
        );
    }
}
