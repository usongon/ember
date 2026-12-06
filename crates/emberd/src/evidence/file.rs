//! file 源：glob + mtime 新鲜度。类型上无 Idle（无写入≠空闲，长网络等待是正常 working）。
use crate::config::FileRule;
use crate::evidence::{EvidenceSource, SourceReport};
use chrono::{DateTime, Utc};
use ember_proto::Reason;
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

fn walk_files(base: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(base) else { return };
    for e in entries.flatten() {
        let p = e.path();
        // symlink_metadata 不跟随符号链接：跳过 symlink 防目录环栈溢出。
        let Ok(meta) = std::fs::symlink_metadata(&p) else { continue };
        if meta.file_type().is_symlink() { continue; }
        if meta.is_dir() {
            walk_files(&p, out);
        } else {
            out.push(p);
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
    cached_agents: Vec<(String, usize)>,
    last_count_at: Option<DateTime<Utc>>,
}

impl FileSource {
    pub fn new(rules: Vec<FileRule>) -> Self {
        FileSource { rules, cached_agents: vec![], last_count_at: None }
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
            walk_files(&base, &mut files);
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
        let need_count = self.last_count_at.map(|t| (now - t).num_seconds() >= COUNT_INTERVAL_SECS).unwrap_or(true);
        let mut counts: Vec<(String, usize)> = vec![];
        let mut reasons = vec![];
        let mut working = false;
        for rule in &self.rules {
            let full = expand_home(&rule.glob);
            let base = static_prefix(&full);
            if !base.exists() { continue; }
            let pattern = full.strip_prefix(&base).unwrap_or(Path::new("")).to_string_lossy().to_string();
            let ext = glob_ext(&rule.glob);
            let mut files = vec![];
            walk_files(&base, &mut files);
            let window = Duration::from_secs(rule.freshness_window_secs);
            for f in files {
                // 扩展名剪枝：无关文件不 stat（节能）。
                if let Some(e) = &ext { if !f.to_string_lossy().ends_with(e.as_str()) { continue; } }
                let rel = f.strip_prefix(&base).unwrap_or(&f).to_string_lossy().to_string();
                if !glob_match(&pattern, &rel) { continue; }
                let Ok(meta) = std::fs::metadata(&f) else { continue };
                let Ok(mtime) = meta.modified() else { continue };
                if now_sys.duration_since(mtime).map(|d| d <= window).unwrap_or(false) {
                    working = true;
                    let name = agent_label(&f.display().to_string()).to_string();
                    if reasons.is_empty() {
                        reasons.push(Reason { source: "file".into(), tool: name.clone(), task: rel, detail: f.display().to_string() });
                    }
                    if need_count {
                        match counts.iter_mut().find(|(n, _)| *n == name) {
                            Some((_, c)) => *c += 1,
                            None => counts.push((name, 1)),
                        }
                    } else {
                        break; // 只需 working：短路
                    }
                }
            }
            if !need_count && working { break; }
        }
        if need_count {
            self.cached_agents = counts;
            self.last_count_at = Some(now);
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
    fn missing_path_silent_unknown() {
        // 内置预设覆盖多 agent，未装 agent 路径不存在是常态 → 静默 Unknown，不告警。
        let rule = FileRule { glob: "/nonexistent/ember/path/**/*.jsonl".into(), freshness_window_secs: 120 };
        let mut src = FileSource::new(vec![rule]);
        let r = src.evaluate(Utc::now());
        assert!(!r.working);
        assert!(r.warnings.is_empty(), "缺失路径不应告警");
    }
}