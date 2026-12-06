//! file 源：glob + mtime 新鲜度。类型上无 Idle（无写入≠空闲，长网络等待是正常 working）。
use crate::config::FileRule;
use crate::evidence::{EvidenceSource, SourceReport};
use super::transcript::{Format, Transcripts};
use chrono::{DateTime, Utc};
use ember_proto::Reason;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 最小 glob 匹配：`*` 匹配非分隔符任意串，`**` 匹配含分隔符任意串。
// shortcut: 手写 glob 避免 regex/glob 依赖, 复杂 pattern（? []）不支持, 需要时加 glob crate
pub fn glob_match(pattern: &str, text: &str) -> bool {
    fn m(p: &[u8], t: &[u8]) -> bool {
        if p.is_empty() { return t.is_empty(); }
        if p.starts_with(b"**") {
            let rest = &p[2..];
            let rest = rest.strip_prefix(b"/").unwrap_or(rest);
            for i in 0..=t.len() {
                if m(rest, &t[i..]) { return true; }
            }
            return false;
        }
        if p[0] == b'*' {
            let rest = &p[1..];
            for i in 0..=t.len() {
                if t[..i].contains(&b'/') { break; }
                if m(rest, &t[i..]) { return true; }
            }
            return false;
        }
        if t.is_empty() { return false; }
        if p[0] == t[0] { return m(&p[1..], &t[1..]); }
        false
    }
    m(pattern.as_bytes(), text.as_bytes())
}

fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(p)
}

/// 取 glob 的静态前缀目录（首个通配符之前）。
fn static_prefix(pattern: &Path) -> PathBuf {
    let mut base = PathBuf::new();
    for comp in pattern.components() {
        let s = comp.as_os_str().to_string_lossy();
        if s.contains('*') { break; }
        base.push(comp.as_os_str());
    }
    base
}

fn walk_files(base: &Path, pattern: &str, out: &mut Vec<PathBuf>) {
    let recursive = pattern.contains("**");
    let (name, tail) = pattern.split_once('/').unwrap_or((pattern, ""));
    let mut visit = |path: PathBuf, kind: std::fs::FileType| {
        if kind.is_dir() && (recursive || !tail.is_empty()) {
            walk_files(&path, if recursive { "**" } else { tail }, out);
        } else if kind.is_file() && (recursive || tail.is_empty()) {
            out.push(path);
        }
    };
    // 固定目录和文件直接查找；只在通配符所在层枚举，避免扫描用户的 scratch 仓库。
    if !recursive && !name.contains('*') {
        if name.is_empty() || name == "." || name == ".." { return; }
        let path = base.join(name);
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            visit(path, meta.file_type());
        }
        return;
    }
    let Ok(entries) = std::fs::read_dir(base) else { return };
    for entry in entries.flatten() {
        if !recursive && !glob_match(name, &entry.file_name().to_string_lossy()) { continue; }
        if let Ok(kind) = entry.file_type() {
            visit(entry.path(), kind);
        }
    }
}

/// 会话计数降频间隔（秒）：working 每 tick 短路判定，计数低频全量，保节能。
const COUNT_INTERVAL_SECS: i64 = 10;

/// 从 glob 尾段提取扩展名（如 "*.jsonl" → ".jsonl"），walk 后先按扩展名剪枝再 stat。
fn glob_ext(glob: &str) -> Option<String> {
    let tail = glob.rsplit('/').next()?;
    tail.strip_prefix("*.").map(|e| format!(".{e}"))
}

pub struct FileSource {
    rules: Vec<FileRule>,
    transcripts: Transcripts,
    cached_agents: Vec<(String, usize)>,
    last_count_at: Option<DateTime<Utc>>,
}

impl FileSource {
    pub fn new(rules: Vec<FileRule>) -> Self {
        FileSource { rules, transcripts: Transcripts::default(), cached_agents: vec![], last_count_at: None }
    }
}

/// doctor 用：逐条 file 规则报告 base 是否存在、是否有新鲜命中（暴露用户自定义规则笔误）。
pub fn rule_status(rules: &[FileRule], now: DateTime<Utc>) -> Vec<ember_proto::RuleStatus> {
    let now_sys: SystemTime = now.into();
    rules.iter().map(|rule| {
        let full = expand_home(&rule.glob);
        let base = static_prefix(&full);
        let exists = base.exists();
        let mut fresh = false;
        if exists {
            let pattern = full.strip_prefix(&base).unwrap_or(Path::new("")).to_string_lossy().to_string();
            let mut files = vec![];
            walk_files(&base, &pattern, &mut files);
            let window = Duration::from_secs(rule.freshness_window_secs);
            for f in files {
                let rel = f.strip_prefix(&base).unwrap_or(&f).to_string_lossy().to_string();
                if !glob_match(&pattern, &rel) { continue; }
                if let Ok(m) = std::fs::metadata(&f).and_then(|m| m.modified()) {
                    if now_sys.duration_since(m).map(|d| d <= window).unwrap_or(false) { fresh = true; break; }
                }
            }
        }
        ember_proto::RuleStatus { glob: rule.glob.clone(), base_exists: exists, fresh }
    }).collect()
}

/// 从 transcript 路径推断 agent 名（让状态显示「哪个 agent 在干活」）。
fn agent_label(path: &str) -> &'static str {
    if path.contains(".claude") { "Claude Code" }
    else if path.contains(".codex") { "Codex" }
    else if path.contains(".qoder") { "Qoder" }
    else if path.contains(".codebuddy") { "WorkBuddy" }
    else if path.contains("QwenWorkCN") { "千问办公" }
    else if path.contains("antigravity") { "Antigravity" }
    else { "transcript" }
}

impl EvidenceSource for FileSource {
    fn evaluate(&mut self, now: DateTime<Utc>) -> SourceReport {
        let now_sys: SystemTime = now.into();
        let need_count = self.cached_agents.is_empty() || self.last_count_at
            .map(|t| (now - t).num_seconds() >= COUNT_INTERVAL_SECS).unwrap_or(true);
        let mut sessions = Vec::new();
        let mut recent = HashSet::new();
        let mut older_codex_files = Vec::new();
        let mut older_antigravity_files = Vec::new();
        let mut reasons = vec![];
        let mut working = false;
        for rule in &self.rules {
            let full = expand_home(&rule.glob);
            let base = static_prefix(&full);
            if !base.exists() { continue; }
            let pattern = full.strip_prefix(&base).unwrap_or(Path::new("")).to_string_lossy().to_string();
            let ext = glob_ext(&rule.glob);
            let format = Format::for_directory(&base);
            let mut files = vec![];
            walk_files(&base, &pattern, &mut files);
            let window = Duration::from_secs(rule.freshness_window_secs);
            for f in files {
                // 扩展名剪枝：无关文件不 stat（节能）。
                if let Some(e) = &ext { if !f.to_string_lossy().ends_with(e.as_str()) { continue; } }
                let rel = f.strip_prefix(&base).unwrap_or(&f).to_string_lossy().to_string();
                if !glob_match(&pattern, &rel) { continue; }
                let Ok(meta) = std::fs::metadata(&f) else { continue };
                let Ok(mtime) = meta.modified() else { continue };
                if now_sys.duration_since(mtime).map(|d| d <= window).unwrap_or(false) {
                    let session = match format.filter(|_| f.extension().is_some_and(|ext| ext == "jsonl")) {
                        Some(format) => {
                            if need_count { recent.insert(f.clone()); }
                            let Some(id) = self.transcripts.active_session(format, &f, &meta) else { continue };
                            id
                        }
                        None => f.to_string_lossy().into_owned(),
                    };
                    working = true;
                    let name = agent_label(&f.display().to_string()).to_string();
                    if reasons.is_empty() {
                        reasons.push(Reason { source: "file".into(), tool: name.clone(), task: rel, detail: f.display().to_string() });
                    }
                    if need_count {
                        sessions.push((name, session));
                    } else {
                        break; // 只需 working：短路
                    }
                } else if need_count {
                    match format {
                        Some(Format::Codex) => older_codex_files.push(f),
                        Some(Format::Antigravity) => older_antigravity_files.push(f),
                        _ => {}
                    }
                }
            }
            if !need_count && working { break; }
        }
        if need_count {
            let codex_parents = self.transcripts.parents(Format::Codex, &older_codex_files);
            let antigravity_parents = self.transcripts.parents(Format::Antigravity, &older_antigravity_files);
            let mut chats: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for (name, session) in &sessions {
                let mut root = session.as_str();
                let parents = match name.as_str() {
                    "Codex" => Some(&codex_parents),
                    "Antigravity" => Some(&antigravity_parents),
                    _ => None,
                };
                if let Some(parents) = parents {
                    for _ in 0..parents.len() {
                        let Some(parent) = parents.get(root) else { break };
                        root = parent;
                    }
                }
                chats.entry(name.clone()).or_default().insert(root.to_owned());
            }
            self.cached_agents = chats.into_iter().map(|(name, ids)| (name, ids.len())).collect();
            self.transcripts.retain(&recent);
            self.last_count_at = Some(now);
        } else if !working {
            self.cached_agents.clear();
        }
        // R2 类型约束：file 源只能 Working/Unknown，类型上无 Idle。
        let verdict = if working { ember_proto::FileVerdict::Working } else { ember_proto::FileVerdict::Unknown };
        SourceReport { source_id: "file".into(), working: matches!(verdict, ember_proto::FileVerdict::Working), explicit_end: false, reasons, warnings: vec![], agents: self.cached_agents.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn glob_double_star_recursive() {
        assert!(glob_match("**/*.jsonl", "a/b/c.jsonl"));
        assert!(glob_match("**/*.jsonl", "c.jsonl"));
        assert!(!glob_match("**/*.jsonl", "a/b/c.txt"));
    }
    #[test]
    fn glob_single_star_no_separator() {
        assert!(glob_match("*.jsonl", "c.jsonl"));
        assert!(!glob_match("*.jsonl", "a/c.jsonl"));
    }
    #[test]
    fn static_prefix_stops_at_wildcard() {
        let p = Path::new("/home/u/.claude/projects/**/*.jsonl");
        assert_eq!(static_prefix(p), Path::new("/home/u/.claude/projects"));
    }
    #[test]
    fn fresh_file_working_stale_unknown() {
        let d = std::env::temp_dir().join(format!("ember-file-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(d.join("sub")).unwrap();
        let f = d.join("sub/a.jsonl");
        std::fs::write(&f, b"x").unwrap();
        let rule = FileRule { glob: format!("{}/**/*.jsonl", d.display()), freshness_window_secs: 120 };
        let mut src = FileSource::new(vec![rule]);
        let now = Utc::now();
        let r = src.evaluate(now);
        assert!(r.working, "刚写的文件应 Working");
        assert!(!r.explicit_end);
        // 窗口外 → Unknown（非 Idle）
        let later = now + chrono::Duration::seconds(200);
        let r2 = src.evaluate(later);
        assert!(!r2.working);
        std::fs::remove_dir_all(&d).unwrap();
    }
    #[test]
    fn agent_label_inferred_from_path() {
        assert_eq!(agent_label("/Users/x/.claude/projects/a.jsonl"), "Claude Code");
        assert_eq!(agent_label("/Users/x/.qoder/projects/a.jsonl"), "Qoder");
        assert_eq!(agent_label("/Users/x/.codebuddy/projects/a.jsonl"), "WorkBuddy");
        assert_eq!(agent_label("/other/path.jsonl"), "transcript");
    }

    #[test]
    fn antigravity_counts_only_primary_conversation_logs() {
        use std::fs;
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let mut rules = crate::presets::builtin_file_rules(&[], 180);
        for rule in &mut rules {
            rule.glob = root.join(rule.glob.strip_prefix("~/").unwrap()).display().to_string();
        }
        let mut source = FileSource::new(rules);
        for app in ["antigravity", "antigravity-cli", "antigravity-ide"] {
            let brain = root.join(".gemini").join(app).join("brain");
            let chat = brain.join("chat-1");
            let logs = chat.join(".system_generated/logs");
            fs::create_dir_all(logs.join("chunks/transcript")).unwrap();
            fs::create_dir_all(chat.join("scratch/repo")).unwrap();
            for path in [
                chat.join("scratch/repo/README.md"),
                chat.join("scratch/repo/README.en.md"),
                logs.join("transcript_full.jsonl"),
                logs.join("chunks/transcript/0.jsonl"),
            ] {
                fs::write(path, b"test").unwrap();
            }
            assert!(!source.evaluate(Utc::now()).working, "{app}: unrelated files");
            assert!(!rule_status(&source.rules, Utc::now()).iter().any(|r| r.fresh));

            let primary = logs.join("transcript.jsonl");
            fs::write(&primary, b"{\"type\":\"USER_INPUT\"}\n").unwrap();
            fs::create_dir(brain.join("alias")).unwrap();
            symlink(chat.join(".system_generated"), brain.join("alias/.system_generated")).unwrap();
            let now = Utc::now();
            let report = source.evaluate(now);
            assert!(report.working, "{app}: primary transcript");
            assert_eq!(report.agents, [("Antigravity".into(), 1)]);
            assert_eq!(rule_status(&source.rules, now).iter().filter(|r| r.fresh).count(), 1);
            let other = brain.join("chat-2/.system_generated/logs");
            fs::create_dir_all(&other).unwrap();
            fs::copy(&primary, other.join("transcript.jsonl")).unwrap();
            assert_eq!(source.evaluate(now + chrono::Duration::seconds(11)).agents, [("Antigravity".into(), 2)]);
            assert!(!source.evaluate(now + chrono::Duration::seconds(181)).working);
            fs::remove_dir_all(brain).unwrap();
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_turns_background_tasks_and_expiration() {
        use serde_json::json;
        use std::fs;
        use std::io::Write;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let brain = root.join(".gemini/antigravity-cli/brain");
        let logs = brain.join("c1/.system_generated/logs");
        fs::create_dir_all(&logs).unwrap();
        let mut log = fs::File::create(logs.join("transcript.jsonl")).unwrap();
        let mut src = FileSource::new(vec![FileRule {
            glob: format!("{}/*/.system_generated/logs/transcript.jsonl", brain.display()),
            freshness_window_secs: 180,
        }]);
        let mut check = |row: serde_json::Value, working| {
            writeln!(log, "{row}").unwrap();
            let report = src.evaluate(log.metadata().unwrap().modified().unwrap().into());
            assert_eq!(report.working, working, "{row}");
            assert_eq!(report.agents.len(), usize::from(working), "{row}");
        };
        let sdk = json!({"type":"SYSTEM_MESSAGE","source":"SYSTEM_SDK","status":"DONE"});
        let checkpoint = json!({"type":"CHECKPOINT","source":"SYSTEM","status":"DONE"});
        let input = json!({"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE"});
        let done = json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE",
                          "content":"Final answer\n\"quoted\""});
        let running = |id: &str| json!({"type":"GENERIC","source":"MODEL","status":"RUNNING",
            "content":format!("Starting \"test\"\nTool is running as a background task with task id: {id}")});
        let wake = |id: &str| json!({"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE",
            "content":format!("[Message] timestamp=now sender={id} priority=1 content=done")});
        check(checkpoint.clone(), false);
        check(sdk.clone(), false);
        check(input.clone(), true);
        check(sdk, true);
        check(json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE",
                     "tool_calls":[{"name":"run_command"}]}), true);
        for status in ["DONE", "ERROR"] {
            check(json!({"type":"GENERIC","source":"MODEL","status":status}), true);
        }
        check(done.clone(), false);
        check(checkpoint, false);
        check(input.clone(), true);
        check(running("c1/task-87"), true);
        check(running("c1/task-88"), true);
        check(done.clone(), true);
        check(wake("c1/task-8"), true);
        check(wake("c1/task-87"), true);
        check(done.clone(), true);
        check(wake("c1/task-88"), true);
        check(json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE","tool_calls":[]}), false);
        check(wake("c1/task-99"), true);
        check(running("c1/task-1"), true);
        check(json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"CANCELED"}), false);
        check(input.clone(), true);
        check(done.clone(), false);
        check(input.clone(), true);
        check(running("c1/task-2"), true);
        check(input, true);
        check(json!({"type":"PLANNER_RESPONSE","source":"MODEL","status":"ERROR"}), true);
        check(json!({"type":"ERROR_MESSAGE","source":"SYSTEM","status":"DONE"}), true);
        check(done.clone(), true);
        check(wake("c1/task-2"), true);
        check(done.clone(), false);
        check(running("c1/task-3"), true);
        check(done, true);
        let last_write: DateTime<Utc> = log.metadata().unwrap().modified().unwrap().into();
        let expired = src.evaluate(last_write + chrono::Duration::seconds(181));
        assert!(!expired.working);
        assert!(expired.agents.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_groups_workers_under_the_launching_conversation() {
        use std::fs;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let brain = root.join(".gemini/antigravity-ide/brain");
        let write_log = |id: &str, rows: &[&str]| {
            let logs = brain.join(id).join(".system_generated/logs");
            fs::create_dir_all(&logs).unwrap();
            let path = logs.join("transcript.jsonl");
            fs::write(&path, rows.join("\n") + "\n").unwrap();
            path
        };
        let input = r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE"}"#;
        let done = r#"{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE"}"#;
        let sdk = r#"{"type":"SYSTEM_MESSAGE","source":"SYSTEM_SDK","status":"DONE","step_index":0}"#;
        let message = |sender: &str, step| serde_json::json!({"type":"SYSTEM_MESSAGE",
            "source":"SYSTEM","status":"DONE","step_index":step,"content":format!(
                "[Message] timestamp=now sender={sender} priority=2 content=perform task")}).to_string();
        let main = write_log("c1", &[input, &message("other-chat", 9)]);
        let worker = write_log("worker", &[sdk, &message("c1", 1), &message("unrelated", 5), done]);
        write_log("nested", &[&message("worker", 1)]);
        write_log("worker2", &[&message("c1", 1)]);
        write_log("another", &[&message("c1/task-8", 1)]);
        let rule = FileRule {
            glob: format!("{}/*/.system_generated/logs/transcript.jsonl", brain.display()),
            freshness_window_secs: 180,
        };
        let now = Utc::now() + chrono::Duration::seconds(1);
        let report = FileSource::new(vec![rule.clone()]).evaluate(now);
        assert_eq!(report.agents, [("Antigravity".into(), 2)]);
        // A stale intermediate worker still links the active grandchild to its root on cold start.
        for path in [main, worker] {
            fs::File::options().write(true).open(path).unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(300)).unwrap();
        }
        let report = FileSource::new(vec![rule]).evaluate(now);
        assert!(report.working);
        assert_eq!(report.agents, [("Antigravity".into(), 2)]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_counts_running_chats_instead_of_recent_rollout_files() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()).join(".codex/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let write_turn = |id: &str, parent: Option<&str>, end: Option<&str>| {
            let mut meta = serde_json::json!({"id": id, "source": "vscode"});
            if let Some(parent) = parent {
                meta["source"] = serde_json::json!({"subagent": {"thread_spawn": {"parent_thread_id": parent}}});
                meta["parent_thread_id"] = parent.into();
            }
            let mut rows = vec![serde_json::json!({"type":"session_meta", "payload":meta}),
                                serde_json::json!({"type":"event_msg","payload":{"type":"task_started"}})];
            if let Some(end) = end {
                rows.push(serde_json::json!({"type":"event_msg","payload":{"type":end}}));
            }
            let log = rows.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
            std::fs::write(dir.join(format!("{id}.jsonl")), log + "\n").unwrap();
        };
        write_turn("chat-a", None, None);
        write_turn("worker", Some("chat-a"), None);
        write_turn("nested", Some("worker"), None);
        write_turn("review", Some("chat-a"), Some("task_complete"));
        write_turn("aborted", None, Some("turn_aborted"));
        write_turn("chat-b", None, None);
        let mut source = FileSource::new(vec![FileRule {
            glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: 180,
        }]);
        let report = source.evaluate(Utc::now());
        assert!(report.working);
        assert_eq!(report.agents, [("Codex".into(), 2)]);
        // An active nested worker still protects its parent chat after the parent turn ends.
        write_turn("chat-a", None, Some("task_complete"));
        write_turn("worker", Some("chat-a"), Some("task_complete"));
        write_turn("chat-b", None, Some("task_complete"));
        let report = source.evaluate(Utc::now() + chrono::Duration::seconds(11));
        assert!(report.working);
        assert_eq!(report.agents, [("Codex".into(), 1)]);
        // A cold start can also see an active grandchild whose intermediate log is already stale.
        write_turn("chat-a", None, None);
        let worker = std::fs::File::options().write(true).open(dir.join("worker.jsonl")).unwrap();
        worker.set_modified(SystemTime::now() - Duration::from_secs(300)).unwrap();
        let mut cold = FileSource::new(source.rules.clone());
        assert_eq!(cold.evaluate(Utc::now()).agents, [("Codex".into(), 1)]);
        std::fs::remove_dir_all(dir.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn qoder_end_turn_drops_session_even_while_log_is_fresh() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()).join(".qoder/projects");
        std::fs::create_dir_all(&dir).unwrap();
        let mut log = std::fs::File::create(dir.join("chat.jsonl")).unwrap();
        let mut source = FileSource::new(vec![FileRule {
            glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: 180,
        }]);
        let append = |log: &mut std::fs::File, record: serde_json::Value| writeln!(log, "{record}").unwrap();
        append(&mut log, serde_json::json!({"sessionId":"chat","type":"assistant","message":{"stop_reason":"tool_use"}}));
        assert!(source.evaluate(Utc::now()).working);
        append(&mut log, serde_json::json!({"sessionId":"chat","type":"assistant","message":{"stop_reason":"end_turn"}}));
        append(&mut log, serde_json::json!({"sessionId":"chat","type":"active-leaf"}));
        let report = source.evaluate(Utc::now());
        assert!(!report.working);
        assert!(report.agents.is_empty());
        log.write_all(br#"{"sessionId":"chat","type":"us"#).unwrap();
        assert!(!source.evaluate(Utc::now()).working);
        log.write_all(b"er\",\"message\":{}}\n").unwrap();
        assert!(source.evaluate(Utc::now()).working);
        // A replaced or truncated transcript must discard its previous cursor.
        drop(log);
        let mut log = std::fs::File::create(dir.join("chat.jsonl")).unwrap();
        append(&mut log, serde_json::json!({"sessionId":"chat","type":"user","message":{"role":"user"}}));
        let report = source.evaluate(Utc::now() + chrono::Duration::seconds(11));
        assert_eq!(report.agents, [("Qoder".into(), 1)]);
        std::fs::remove_dir_all(dir.parent().unwrap().parent().unwrap()).unwrap();
    }

    #[test]
    fn opening_or_renaming_a_chat_without_a_turn_is_not_activity() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let cases = [
            (".codex/sessions", r#"{"type":"session_meta","payload":{"id":"new","source":"vscode"}}"#),
            (".qoder/projects", r#"{"type":"active-leaf","sessionId":"new"}"#),
        ];
        for (subdir, metadata) in cases {
            let dir = root.join(subdir);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("new.jsonl"), metadata).unwrap();
            let mut source = FileSource::new(vec![FileRule {
                glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: 180,
            }]);
            let report = source.evaluate(Utc::now());
            assert!(!report.working, "{subdir}");
            assert!(report.agents.is_empty());
        }
        std::fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn missing_path_silent_unknown() {
        // 内置预设覆盖多 agent，未装 agent 路径不存在是常态 → 静默 Unknown，不告警。
        let rule = FileRule { glob: "/nonexistent/ember/path/**/*.jsonl".into(), freshness_window_secs: 120 };
        let mut src = FileSource::new(vec![rule]);
        let r = src.evaluate(Utc::now());
        assert!(!r.working);
        assert!(r.warnings.is_empty(), "缺失路径不应告警");
    }
}
