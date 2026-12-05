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

pub struct FileSource {
    rules: Vec<FileRule>,
    warned: bool,
}

impl FileSource {
    pub fn new(rules: Vec<FileRule>) -> Self { FileSource { rules, warned: false } }
}

impl EvidenceSource for FileSource {
    fn evaluate(&mut self, now: DateTime<Utc>) -> SourceReport {
        let now_sys: SystemTime = now.into();
        let mut working = false;
        let mut reasons = vec![];
        let mut warnings = vec![];
        for rule in &self.rules {
            let full = expand_home(&rule.glob);
            let base = static_prefix(&full);
            let pattern_rel = full.strip_prefix(&base).unwrap_or(Path::new(""));
            let pattern = pattern_rel.to_string_lossy().to_string();
            let mut files = vec![];
            if base.exists() {
                walk_files(&base, &mut files);
            } else if !self.warned {
                warnings.push(format!("[evidence] file 规则路径不存在：{}", base.display()));
            }
            let window = Duration::from_secs(rule.freshness_window_secs);
            for f in files {
                let rel = f.strip_prefix(&base).unwrap_or(&f).to_string_lossy().to_string();
                if !glob_match(&pattern, &rel) { continue; }
                let Ok(meta) = std::fs::metadata(&f) else { continue };
                let Ok(mtime) = meta.modified() else { continue };
                if now_sys.duration_since(mtime).map(|d| d <= window).unwrap_or(false) {
                    working = true;
                    reasons.push(Reason { source: "file".into(), tool: "transcript".into(), task: rel.clone(), detail: f.display().to_string() });
                }
            }
        }
        if !warnings.is_empty() { self.warned = true; }
        SourceReport { source_id: "file".into(), working, explicit_end: false, reasons, warnings }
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
    fn missing_path_warns_once() {
        let rule = FileRule { glob: "/nonexistent/ember/path/**/*.jsonl".into(), freshness_window_secs: 120 };
        let mut src = FileSource::new(vec![rule]);
        let r1 = src.evaluate(Utc::now());
        assert!(!r1.working);
        assert_eq!(r1.warnings.len(), 1);
        let r2 = src.evaluate(Utc::now());
        assert!(r2.warnings.is_empty(), "警告只首次，不每 tick spam");
    }
}