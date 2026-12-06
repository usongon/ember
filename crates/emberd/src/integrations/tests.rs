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
        home.run(tool, "install").unwrap();
        let installed = fs::read_to_string(&path).unwrap();
        assert!(installed.contains(r#"{"z": 12345678901234567890123456, "a": 1.0200}"#));
        assert_eq!(read(&path)["hooks"]["Stop"].as_array().unwrap().len(), 2);
        home.run(tool, "install").unwrap();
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
