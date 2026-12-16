use super::*;

fn status(f: &Home) -> Value {
    serde_json::from_str::<Value>(&f.cli(&["integrate", "status", "--json"])).unwrap()["codex"].clone()
}

fn install_legacy(f: &Home) {
    let result = f
        .command()
        .env("EMBER_TEST_LEGACY", "1")
        .args(["integrate", "codex"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
}

#[test]
fn migration_preserves_other_tools_approval_indices() {
    let f = Home::new();
    install_legacy(&f);
    let path = f.0.join(".codex/hooks.json");
    let mut shared: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let first = json!({"hooks":[{"type":"command","command":"first"}]});
    let last = json!({"hooks":[{"type":"command","command":"last"}]});
    let group = &shared["hooks"]["Stop"][0];
    shared["hooks"]["Stop"] = json!([group, first, group, last, group]);
    fs::write(&path, shared.to_string()).unwrap();
    install_legacy(&f); // Already configured on an older CLI.
    assert_eq!(status(&f)["actions"], json!(["update", "disconnect"]));
    f.cli(&["integrate", "codex"]);
    let migrated: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
        migrated,
        json!({"hooks":{"Stop":[{"hooks":[]},first,{"hooks":[]},last]}})
    );
    f.cli(&["integrate", "codex", "--remove"]);
    assert_eq!(
        serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap(),
        migrated
    );
}

#[test]
fn independent_sources_can_be_disconnected_when_the_other_is_unreadable_or_foreign() {
    for toml in [
        "[broken",
        "[marketplaces.ember-local]\nsource_type='local'\nsource='/foreign'\n",
    ] {
        let f = Home::new();
        install_legacy(&f);
        let config = f.0.join(".codex/config.toml");
        fs::write(&config, toml).unwrap();
        assert_eq!(status(&f)["actions"], json!(["disconnect"]));
        f.cli(&["integrate", "codex", "--remove"]);
        assert_eq!(fs::read_to_string(config).unwrap(), toml);
        assert!(
            !fs::read_to_string(f.0.join(".codex/hooks.json"))
                .unwrap()
                .contains("ember-lifecycle-v1")
        );
    }

    let f = Home::new();
    f.cli(&["integrate", "codex"]);
    let shared = f.0.join(".codex/hooks.json");
    fs::write(&shared, "{bad").unwrap();
    assert_eq!(status(&f)["installed"], true);
    assert_eq!(status(&f)["actions"], json!(["disconnect"]));
    f.cli(&["integrate", "codex", "--remove"]);
    assert_eq!(fs::read_to_string(shared).unwrap(), "{bad");
    assert!(!f.0.join(".codex/ember-marketplace").exists());
    assert!(
        !fs::read_to_string(f.0.join(".codex/config.toml"))
            .unwrap()
            .contains("ember-local")
    );
}

#[test]
fn disconnect_reports_unverified_plugin_after_removing_legacy_hooks() {
    let f = Home::new();
    install_legacy(&f);
    let shared = f.0.join(".codex/hooks.json");
    let legacy = fs::read(&shared).unwrap();
    f.cli(&["integrate", "codex"]);
    fs::write(&shared, legacy).unwrap();
    let config = f.0.join(".codex/config.toml");
    let original = fs::read_to_string(&config).unwrap();
    let broken = format!("{original}\n[broken");
    fs::write(&config, &broken).unwrap();
    let result = f
        .command()
        .args(["integrate", "codex", "--remove"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("config.toml"));
    assert_eq!(fs::read_to_string(&config).unwrap(), broken);
    assert!(!fs::read_to_string(shared).unwrap().contains("ember-lifecycle-v1"));
    fs::write(&config, original).unwrap();
    assert_eq!(status(&f)["installed"], true);
    f.cli(&["integrate", "codex", "--remove"]);
    assert_eq!(status(&f)["installed"], false);
}

#[test]
fn disconnect_reports_edited_shared_commands_left_behind() {
    let f = Home::new();
    install_legacy(&f);
    let shared = f.0.join(".codex/hooks.json");
    let mut edited: Value = serde_json::from_slice(&fs::read(&shared).unwrap()).unwrap();
    edited["hooks"]["Stop"][0]["hooks"][0]["timeout"] = json!(3);
    f.cli(&["integrate", "codex"]);
    fs::write(&shared, edited.to_string()).unwrap();
    let result = f
        .command()
        .args(["integrate", "codex", "--remove"])
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("hooks.json"));
    assert_eq!(fs::read_to_string(shared).unwrap(), edited.to_string());
    assert!(!f.0.join(".codex/ember-marketplace").exists());
}

#[test]
fn removing_from_codex_leaves_a_reusable_source_without_a_reinstall_warning() {
    let f = Home::new();
    f.cli(&["integrate", "codex"]);
    let root = f.0.join(".codex");
    let config = root.join("config.toml");
    fs::remove_dir_all(root.join("plugins/cache/ember-local")).unwrap();
    let contents = fs::read_to_string(&config).unwrap();
    for native in [contents.split("[plugins.").next().unwrap(), ""] {
        fs::write(&config, native).unwrap();
        let row = status(&f);
        assert_eq!(row["installed"], false);
        assert!(row["warning"].is_null(), "{row}");
        assert_eq!(row["actions"][0], "connect");
    }
    f.cli(&["integrate", "codex"]);
    assert_eq!(status(&f)["installed"], true);
}

#[test]
fn a_registered_plugin_defaults_to_enabled_and_can_be_repaired() {
    let f = Home::new();
    f.cli(&["integrate", "codex"]);
    let root = f.0.join(".codex");
    let config = root.join("config.toml");
    let implicit = fs::read_to_string(&config).unwrap().replace("enabled = true", "");
    fs::write(&config, implicit).unwrap();
    assert!(status(&f)["warning"].as_str().unwrap().contains("/hooks"));
    let hooks = root.join("plugins/cache/ember-local/ember/1.0.0/hooks/hooks.json");
    fs::remove_file(&hooks).unwrap();
    assert_eq!(status(&f)["actions"], json!(["repair", "disconnect"]));
    f.cli(&["integrate", "codex"]);
    assert!(hooks.is_file());
}

#[test]
fn a_repair_does_not_reenable_an_intentionally_disabled_plugin() {
    let f = Home::new();
    f.cli(&["integrate", "codex"]);
    let root = f.0.join(".codex");
    let config = root.join("config.toml");
    let disabled = fs::read_to_string(&config)
        .unwrap()
        .replace("enabled = true", "enabled = false");
    fs::write(&config, &disabled).unwrap();
    std::os::unix::fs::symlink(root.join("missing"), root.join("hooks.json")).unwrap();
    let result = f.command().args(["integrate", "codex"]).output().unwrap();
    assert!(!result.status.success());
    assert_eq!(fs::read_to_string(&config).unwrap(), disabled);
    assert_eq!(status(&f)["actions"], json!(["disconnect"]));
    f.cli(&["integrate", "codex", "--remove"]);
    assert!(root.join("hooks.json").is_symlink());
}

#[test]
fn migration_is_retryable_and_removes_only_embers_old_hooks() {
    let f = Home::new();
    let root = f.0.join(".codex");
    fs::create_dir_all(&root).unwrap();
    let shared = root.join("hooks.json");
    let other = json!({"hooks":{"Stop":[{"hooks":[{"type":"command","command":"true"}]}]}});
    fs::write(&shared, other.to_string()).unwrap();
    let install = || {
        let mut cmd = f.command();
        cmd.args(["integrate", "codex"]);
        cmd
    };
    assert!(
        install()
            .env("EMBER_TEST_LEGACY", "1")
            .output()
            .unwrap()
            .status
            .success()
    );
    let legacy = fs::read_to_string(&shared).unwrap();
    assert!(legacy.contains("ember-lifecycle-v1"));
    assert!(
        !install()
            .env("EMBER_TEST_PLUGIN_FAIL", "1")
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read_to_string(&shared).unwrap(), legacy);
    assert!(!root.join("ember-marketplace").exists());
    assert!(
        !fs::read_to_string(root.join("config.toml"))
            .unwrap_or_default()
            .contains("ember-local")
    );

    // A valid install in a profile with plugins disabled still cannot receive any events.
    fs::write(root.join("config.toml"), "[features]\nplugins = false\n").unwrap();
    assert!(!install().output().unwrap().status.success());
    assert_eq!(fs::read_to_string(&shared).unwrap(), legacy);
    fs::write(root.join("config.toml"), "[features]\nplugins = true\n").unwrap();

    for _ in 0..2 {
        f.cli(&["integrate", "codex"]);
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&shared).unwrap()).unwrap(),
            other
        );
        assert_eq!(status(&f)["installed"], true);
        assert_ne!(status(&f)["update_available"], true);
    }
    let market = root.join("ember-marketplace");
    let manifest = market.join(".agents/plugins/marketplace.json");
    let cached = root.join("plugins/cache/ember-local/ember/1.0.0/hooks/hooks.json");
    let json_file =
        |path: &std::path::Path| serde_json::from_slice::<Value>(&fs::read(path).unwrap()).unwrap();
    assert_eq!(json_file(&manifest)["name"], "ember-local");
    assert_eq!(
        json_file(&market.join("plugins/ember/.codex-plugin/plugin.json"))["name"],
        "ember"
    );
    let hooks = json_file(&cached);
    let groups = hooks["hooks"].as_object().unwrap();
    assert_eq!(groups.len(), 5);
    for group in groups.values() {
        assert_eq!(group.as_array().unwrap().len(), 1);
        assert_eq!(group[0]["hooks"].as_array().unwrap().len(), 1);
        assert!(
            group[0]["hooks"][0]["command"]
                .as_str()
                .unwrap()
                .contains("ember hook codex")
        );
    }
    let private_note = market.join("plugins/ember/notes");
    fs::write(&private_note, "keep this local").unwrap();
    assert!(!install().output().unwrap().status.success());
    assert!(!cached.parent().unwrap().parent().unwrap().join("notes").exists());
    fs::write(&shared, legacy).unwrap();
    assert_eq!(status(&f)["update_available"], true);
    fs::write(market.join("notes"), "keep").unwrap();
    for _ in 0..2 {
        f.cli(&["integrate", "codex", "--remove"]);
        assert_eq!(status(&f)["installed"], false);
        assert_eq!(json_file(&shared), other);
        assert!(!manifest.exists() && !cached.exists());
        assert_eq!(fs::read_to_string(market.join("notes")).unwrap(), "keep");
        assert_eq!(fs::read_to_string(&private_note).unwrap(), "keep this local");
        assert!(status(&f)["warning"].is_null());
    }
}

#[test]
fn plugin_uses_the_explicit_profile_and_detects_disable_or_cache_loss() {
    let f = Home::new();
    let profile = f.0.join("custom profile");
    let run = |args: &[&str], lang: &str| {
        let out = f
            .command()
            .env("CODEX_HOME", &profile)
            .env("EMBER_UI_LANGUAGE", lang)
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["integrate", "codex"], "en");
    assert!(!profile.join("hooks.json").exists());
    assert!(!f.0.join(".codex").exists());
    let config = profile.join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    fs::write(&config, text.replace("enabled = true", "enabled = false")).unwrap();
    assert!(run(&["doctor"], "en").contains("disabled"));
    assert!(run(&["doctor"], "zh-Hans").contains("停用"));
    fs::write(&config, text).unwrap();
    let path = profile.join("plugins/cache/ember-local/ember/1.0.0/hooks/hooks.json");
    fs::remove_file(&path).unwrap();
    let state: Value = serde_json::from_str(&run(&["integrate", "status", "--json"], "en")).unwrap();
    assert_eq!(state["codex"]["installed"], false);
    assert_eq!(state["codex"]["actions"], json!(["repair", "disconnect"]));
    assert!(state["codex"]["warning"].is_string());
    run(&["integrate", "codex"], "en");
    assert!(path.is_file());
    run(&["integrate", "codex", "--remove"], "en");
    assert!(!profile.join("ember-marketplace").exists());
}

#[test]
fn a_foreign_marketplace_cannot_be_replaced_or_uninstalled() {
    let f = Home::new();
    let root = f.0.join(".codex");
    fs::create_dir_all(&root).unwrap();
    let config = root.join("config.toml");
    let foreign = "[marketplaces.ember-local]\nsource_type='local'\nsource='/foreign'\n[plugins.'ember@ember-local']\nenabled=true\n";
    fs::write(&config, foreign).unwrap();
    for action in [vec!["integrate", "codex"], vec!["integrate", "codex", "--remove"]] {
        assert!(!f.command().args(action).output().unwrap().status.success());
        assert_eq!(fs::read_to_string(&config).unwrap(), foreign);
        assert!(!root.join("ember-marketplace").exists());
    }
}

#[test]
fn missing_marketplace_can_be_repaired_or_disconnected_with_the_owned_cache() {
    let f = Home::new();
    let root = f.0.join(".codex");
    let config = root.join("config.toml");
    f.cli(&["integrate", "codex"]);
    for remove in [false, true] {
        fs::write(&config, "[plugins.\"ember@ember-local\"]\nenabled=true\n").unwrap();
        if remove {
            f.cli(&["integrate", "codex", "--remove"]);
            assert!(!root.join("ember-marketplace").exists());
            assert_eq!(status(&f)["installed"], false);
        } else {
            f.cli(&["integrate", "codex"]);
            assert!(
                fs::read_to_string(&config)
                    .unwrap()
                    .contains("[marketplaces.ember-local]")
            );
            assert_eq!(status(&f)["installed"], true);
        }
    }
}
