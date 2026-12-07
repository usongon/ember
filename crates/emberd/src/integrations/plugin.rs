//! Antigravity discovers a native plugin directory with a root manifest and hooks.json.
use crate::ui_language;
use super::{ANTIGRAVITY, Action, handler, read_file, write_atomic};
use serde_json::{Value, json};
use std::{fs, io, os::unix::fs::DirBuilderExt, path::Path};

fn definitions() -> [(&'static str, Value); 2] {
    let mut hooks = json!({});
    for &event in ANTIGRAVITY {
        let cmd = handler("antigravity", event);
        hooks[event] = if event == "PostToolUse" {
            json!([{"matcher":"*", "hooks":[cmd]}])
        } else {
            json!([cmd])
        };
    }
    // Publish hooks before the manifest so discovery sees a complete new installation.
    [
        ("hooks.json", json!({"ember":hooks})),
        (
            "plugin.json",
            json!({
                "name":"ember",
                "displayName":"Ember",
                "version":"1.0.0",
                "description":"Keep your Mac awake during active local Antigravity sessions.",
                "homepage":"https://github.com/usongon/ember",
                "repository":"https://github.com/usongon/ember"
            }),
        ),
    ]
}

fn publish_new(path: &Path, definitions: &[(&str, Value)]) -> io::Result<()> {
    let stage = path.with_file_name(format!(".ember-stage-{}", uuid::Uuid::new_v4()));
    fs::DirBuilder::new().mode(0o700).create(&stage)?;
    let result = (|| {
        for (name, expected) in definitions {
            let text = serde_json::to_string_pretty(expected)? + "\n";
            write_atomic(&stage.join(name), None, &text)?;
        }
        fs::rename(&stage, path)
    })();
    if result.is_err() {
        for (name, _) in definitions {
            let _ = fs::remove_file(stage.join(name));
        }
        let _ = fs::remove_dir(stage);
    }
    result
}

pub(super) fn configure(path: &Path, action: Action) -> io::Result<usize> {
    let definitions = definitions();
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => (),
        Ok(_) => return Err(io::Error::other(ui_language::text("The plugin path is not a regular directory", "插件路径不是普通目录"))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            if action == Action::Install {
                publish_new(path, &definitions)?;
                return Ok(definitions.len());
            }
            return Ok(0);
        }
        Err(e) => return Err(e),
    }

    // Validate both files before changing either. A locally edited plugin stays intact.
    let mut existing = Vec::new();
    for (name, expected) in &definitions {
        let source = read_file(&path.join(name))?;
        if let Some(text) = &source {
            let observed: Value = serde_json::from_str(text)?;
            if observed != *expected {
                return Err(io::Error::other(ui_language::message!("{name} was edited or belongs to another plugin. Check the configuration.", "{name} 已被手工修改或属于其他插件，请检查配置"
                )));
            }
        }
        existing.push(source);
    }
    let found = existing.iter().flatten().count();
    if found == 0 {
        if action == Action::Install {
            return Err(io::Error::other(ui_language::text("A directory with this name already exists and its owner could not be verified", "已有同名目录，无法确认归属")));
        }
        return Ok(0);
    }
    match action {
        Action::Status => Ok(found),
        Action::Install => {
            for ((name, expected), source) in definitions.iter().zip(&existing) {
                if source.is_none() {
                    let text = serde_json::to_string_pretty(expected)? + "\n";
                    write_atomic(&path.join(name), None, &text)?;
                }
            }
            Ok(definitions.len())
        }
        Action::Remove => {
            for ((name, _), source) in definitions.iter().zip(&existing).rev() {
                if let Some(before) = source {
                    let file = path.join(name);
                    if read_file(&file)?.as_ref() != Some(before) {
                        return Err(io::Error::other(ui_language::text("The plugin file changed. Try again.", "插件文件已更改，请重试")));
                    }
                    fs::remove_file(file)?;
                }
            }
            match fs::remove_dir(path) {
                Ok(()) => (),
                Err(e) if e.kind() == io::ErrorKind::DirectoryNotEmpty => (),
                Err(e) => return Err(e),
            }
            Ok(0)
        }
    }
}
