//! Codex and Qoder both accept an object of events under the top-level "hooks" key.
use crate::ui_language;
use super::{Action, MARKER, handler, read_file, read_status_file, write_atomic};
use serde::{
    Deserialize, Deserializer,
    de::{self, MapAccess, Visitor},
};
use serde_json::{Value, json, value::RawValue};
use std::{fmt, io, path::Path};

/// Keep the order and raw representation of settings and hooks owned by other tools.
#[derive(Default)]
struct Fields(Vec<(String, Box<RawValue>)>);

impl<'de> Deserialize<'de> for Fields {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct FieldsVisitor;
        impl<'de> Visitor<'de> for FieldsVisitor {
            type Value = Fields;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Fields, A::Error> {
                let mut fields = Fields::default();
                while let Some((key, value)) = map.next_entry::<String, Box<RawValue>>()? {
                    if fields.get(&key).is_some() {
                        return Err(de::Error::custom(ui_language::message!("duplicate key {key}", "重复的键 {key}")));
                    }
                    fields.0.push((key, value));
                }
                Ok(fields)
            }
        }
        deserializer.deserialize_map(FieldsVisitor)
    }
}

impl Fields {
    fn render(&self, indent: &str) -> serde_json::Result<String> {
        if self.0.is_empty() {
            return Ok("{}".into());
        }
        let fields = self
            .0
            .iter()
            .map(|(k, v)| {
                Ok(format!(
                    "{indent}  {}: {}",
                    serde_json::to_string(k)?,
                    v.get()
                ))
            })
            .collect::<serde_json::Result<Vec<_>>>()?;
        Ok(format!("{{\n{}\n{indent}}}", fields.join(",\n")))
    }
    fn get(&self, key: &str) -> Option<&RawValue> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_ref())
    }
    fn set(&mut self, key: &str, value: Box<RawValue>) {
        if let Some((_, old)) = self.0.iter_mut().find(|(k, _)| k == key) {
            *old = value;
        } else {
            self.0.push((key.to_owned(), value));
        }
    }
    fn remove(&mut self, key: &str) {
        self.0.retain(|(k, _)| k != key);
    }
}

fn owned_group(raw: &RawValue, event: &str, expected: &Value) -> io::Result<bool> {
    let group: Fields = serde_json::from_str(raw.get())?;
    let entries = group
        .get("hooks")
        .ok_or_else(|| io::Error::other(ui_language::message!("Missing hooks array in {event}", "{event} 缺少 hooks 数组")))?;
    let entries: Vec<Fields> = serde_json::from_str(entries.get())?;
    let marked = entries.iter().any(|entry| {
        entry
            .get("command")
            .and_then(|cmd| serde_json::from_str::<String>(cmd.get()).ok())
            .is_some_and(|cmd| cmd.contains(MARKER))
    });
    if !marked {
        return Ok(false);
    }
    if serde_json::from_str::<Value>(raw.get())? == *expected {
        return Ok(true);
    }
    Err(io::Error::other(ui_language::message!("The Ember hook for {event} has been edited. Check the configuration.", "{event} 中的 Ember hook 已被手工修改，请检查配置"
    )))
}

pub(super) fn configure(
    path: &Path,
    tool: &str,
    roster: &[&'static str],
    action: Action,
    mut registered: impl FnMut(&'static str, usize),
) -> io::Result<usize> {
    let before = if action == Action::Status && tool == "codex" { read_status_file(path)? } else { read_file(path)? };
    let mut root: Fields = serde_json::from_str(before.as_deref().unwrap_or("{}"))?;
    let mut events: Fields = serde_json::from_str(root.get("hooks").map_or("{}", RawValue::get))?;
    let mut found = 0;
    let mut changed = false;
    for &event in roster {
        let groups: Vec<Box<RawValue>> =
            serde_json::from_str(events.get(event).map_or("[]", RawValue::get))?;
        let expected = json!({"hooks":[handler(tool, event)]});
        let mut present = false;
        let mut kept = Vec::new();
        for (index, group) in groups.into_iter().enumerate() {
            if owned_group(&group, event, &expected)? {
                present = true;
                if action == Action::Remove {
                    continue;
                }
                registered(event, index);
            }
            // Codex keys approvals by group index. Fill only holes before a
            // surviving group; trailing Ember groups can disappear entirely.
            if tool == "codex" && action == Action::Remove {
                while kept.len() < index {
                    kept.push(RawValue::from_string(r#"{"hooks":[]}"#.into())?);
                }
            }
            kept.push(group);
        }
        match (action, present) {
            (Action::Install, false) => {
                let text = serde_json::to_string_pretty(&expected)?.replace('\n', "\n      ");
                registered(event, kept.len());
                kept.push(RawValue::from_string(text)?);
                found += 1;
            }
            (Action::Remove, true) => (),
            _ => {
                found += usize::from(present);
                continue;
            }
        }
        if kept.is_empty() {
            events.remove(event);
        } else {
            let items = kept
                .iter()
                .map(|g| g.get())
                .collect::<Vec<_>>()
                .join(",\n      ");
            events.set(
                event,
                RawValue::from_string(format!("[\n      {items}\n    ]"))?,
            );
        }
        changed = true;
    }
    if changed {
        if events.0.is_empty() {
            root.remove("hooks");
        } else {
            root.set("hooks", RawValue::from_string(events.render("  ")?)?);
        }
        let text = root.render("")? + "\n";
        write_atomic(path, before.as_deref(), &text)?;
    }
    Ok(found)
}
