//! P3：ps -axww 解析替代 sysctl/proc_pidinfo FFI。
//! 校准红线（真机实测 2026-12-06）：① 必须 -ww，否则 comm 按列宽截断（"/usr/libexec/Use"）；
//! ② %cpu 是最长一分钟的衰减平均，非瞬时——刚停的进程仍显示高值（与 grace 协同），刚起的偏低。
use crate::config::{Mode, ProcessRule};
use crate::error::{Error, Result};
use std::collections::HashSet;
use std::process::Command;

#[derive(Debug, Clone, PartialEq)]
pub struct ProcEntry {
    pub pid: u32,
    pub ppid: u32,
    pub pcpu: f64,
    pub comm: String,
}

pub fn basename(comm: &str) -> &str {
    comm.rsplit('/').next().unwrap_or(comm)
}

pub fn parse_ps(output: &str) -> Vec<ProcEntry> {
    let mut out = Vec::new();
    for line in output.lines() {
        let line = line.trim();
        if line.is_empty() { continue; }
        let mut it = line.split_whitespace();
        let (Some(pid), Some(ppid), Some(pcpu)) = (it.next(), it.next(), it.next()) else { continue };
        let (Ok(pid), Ok(ppid), Ok(pcpu)) = (pid.parse::<u32>(), ppid.parse::<u32>(), pcpu.parse::<f64>()) else { continue };
        // comm 是剩余部分（全路径，可能含空格）；split_whitespace 后以单空格重组。
        // shortcut: 多空格路径会被压缩为单空格, basename 匹配不受影响
        let comm = it.collect::<Vec<_>>().join(" ");
        if comm.is_empty() { continue; }
        out.push(ProcEntry { pid, ppid, pcpu, comm });
    }
    out
}

/// 子树 CPU 求和（单核百分比，可超 100）。visited 防 ppid 环。
pub fn subtree_cpu(entries: &[ProcEntry], root: u32) -> f64 {
    let mut sum = 0.0;
    let mut visited = HashSet::new();
    let mut stack = vec![root];
    while let Some(pid) = stack.pop() {
        if !visited.insert(pid) { continue; }
        for e in entries {
            if e.pid == pid { sum += e.pcpu; }
            if e.ppid == pid && !visited.contains(&e.pid) { stack.push(e.pid); }
        }
    }
    sum
}

/// 规则匹配：presence=存在即工作；cpu=子树 CPU 超阈值。返回 (working, 匹配描述)。
/// IDE 双保险（R5）：即使配置守卫被绕过，运行时也拒绝 IDE 宿主作证。
pub fn match_rule(entries: &[ProcEntry], rule: &ProcessRule) -> (bool, String) {
    let target = basename(&rule.match_);
    if crate::config::IDE_HOSTS.contains(&target) {
        return (false, String::new());
    }
    let roots: Vec<&ProcEntry> = entries.iter().filter(|e| basename(&e.comm) == target).collect();
    if roots.is_empty() { return (false, String::new()); }
    match rule.mode {
        Mode::Presence => (true, format!("{target} 存在（pid {}）", roots[0].pid)),
        Mode::Cpu => {
            let threshold = rule.threshold_percent.unwrap_or(0.0);
            let cpu: f64 = if rule.subtree {
                roots.iter().map(|r| subtree_cpu(entries, r.pid)).sum()
            } else {
                roots.iter().map(|r| r.pcpu).sum()
            };
            if cpu > threshold {
                (true, format!("{target} CPU {cpu:.1}% > {threshold}%"))
            } else {
                (false, String::new())
            }
        }
    }
}

pub fn read_ps() -> Result<Vec<ProcEntry>> {
    let out = Command::new("/bin/ps")
        .args(["-axww", "-o", "pid=,ppid=,pcpu=,comm="])
        .output()
        .map_err(|e| Error::Evidence(format!("ps 失败：{e}")))?;
    if !out.status.success() {
        return Err(Error::Evidence(format!(
            "ps 退出码 {:?}：{}", out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(parse_ps(&String::from_utf8_lossy(&out.stdout)))
}

use crate::evidence::{EvidenceSource, SourceReport};
use ember_proto::Reason;

pub struct ProcessSource {
    rules: Vec<ProcessRule>,
}

impl ProcessSource {
    pub fn new(rules: Vec<ProcessRule>) -> Self { ProcessSource { rules } }
}

impl EvidenceSource for ProcessSource {
    fn evaluate(&mut self, _now: chrono::DateTime<chrono::Utc>) -> SourceReport {
        self.evaluate_rules(false)
    }
}

impl ProcessSource {
    pub fn evaluate_rules(&self, require_progress: bool) -> SourceReport {
        let mut rules = self.rules.iter().filter(|r| !require_progress || r.mode == Mode::Cpu).peekable();
        // 节能：无规则不 spawn ps。
        if rules.peek().is_none() {
            return SourceReport { source_id: "process".into(), working: false, explicit_end: false, reasons: vec![], warnings: vec![], agents: vec![] };
        }
        // 故障隔离：ps 失败 → Unknown + warning，不杀求值。
        let entries = match read_ps() {
            Ok(e) => e,
            Err(e) => {
                return SourceReport { source_id: "process".into(), working: false, explicit_end: false, reasons: vec![], warnings: vec![e.to_string()], agents: vec![] };
            }
        };
        let mut working = false;
        let mut reasons = vec![];
        for r in rules {
            let (w, detail) = match_rule(&entries, r);
            if w {
                working = true;
                reasons.push(Reason { source: "process".into(), tool: basename(&r.match_).to_string(), task: detail.clone(), detail });
            }
        }
        // R2 类型约束：process 源只能 Working/Unknown，类型上无 Idle。
        let verdict = if working { ember_proto::ProcessVerdict::Working } else { ember_proto::ProcessVerdict::Unknown };
        SourceReport { source_id: "process".into(), working: matches!(verdict, ember_proto::ProcessVerdict::Working), explicit_end: false, reasons, warnings: vec![], agents: vec![] }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // 真机 fixture（-ww 全路径，2026-12-06 Mac mini）
    const SAMPLE: &str = "    1     0   0.5 /sbin/launchd\n  344     1   0.0 /usr/libexec/UserEventAgent\n 1059   693   3.6 /Applications/Qoder.app/Contents/MacOS/Qoder\n 20478  1059   1.2 /Applications/Qoder.app/Contents/Frameworks/Qoder Helper\n";

    #[test]
    fn parse_ps_full_comm_with_ww() {
        let e = parse_ps(SAMPLE);
        assert_eq!(e.len(), 4);
        // 回归锁：comm 必须是全路径（无 -ww 会截断为 "/usr/libexec/Use"）
        assert_eq!(e[1].comm, "/usr/libexec/UserEventAgent");
        assert_eq!(basename(&e[2].comm), "Qoder");
        assert_eq!(e[2].pcpu, 3.6);
        assert_eq!(e[3].ppid, 1059);
    }
    #[test]
    fn parse_ps_skips_header_and_garbage() {
        let e = parse_ps("  PID  PPID  %CPU COMM\n  not a number line\n");
        assert!(e.is_empty());
    }
    #[test]
    fn subtree_cpu_sums_children() {
        let e = parse_ps(SAMPLE);
        // Qoder 子树 = 3.6 + 1.2
        assert!((subtree_cpu(&e, 1059) - 4.8).abs() < 1e-9);
        assert!((subtree_cpu(&e, 1) - 0.5).abs() < 1e-9); // launchd 子树含 344(0.0)+1059? 1059 ppid=693 非 1
    }
    #[test]
    fn subtree_cpu_cycle_safe() {
        let e = vec![
            ProcEntry { pid: 1, ppid: 2, pcpu: 1.0, comm: "a".into() },
            ProcEntry { pid: 2, ppid: 1, pcpu: 2.0, comm: "b".into() },
        ];
        assert!((subtree_cpu(&e, 1) - 3.0).abs() < 1e-9); // 不死循环
    }
    #[test]
    fn presence_rule_matches_basename() {
        let e = parse_ps(SAMPLE);
        let r = ProcessRule { match_: "UserEventAgent".into(), mode: Mode::Presence, threshold_percent: None, subtree: true };
        assert!(match_rule(&e, &r).0);
        let r2 = ProcessRule { match_: "nonexistent".into(), mode: Mode::Presence, threshold_percent: None, subtree: true };
        assert!(!match_rule(&e, &r2).0);
    }
    #[test]
    fn ide_host_runtime_double_guard() {
        // R5 双保险：即使 IDE 规则漏过配置守卫，运行时 match_rule 也拒绝作证。
        let e = parse_ps(SAMPLE);
        let r = ProcessRule { match_: "Qoder".into(), mode: Mode::Presence, threshold_percent: None, subtree: true };
        assert!(!match_rule(&e, &r).0, "IDE 宿主运行时不得报 Working");
    }
    #[test]
    fn cpu_rule_threshold() {
        // 用非 IDE 进程（ffmpeg）：Qoder 等 IDE 宿主已被双保险拒绝。
        let e = parse_ps(" 100 1 8.0 /usr/bin/ffmpeg\n");
        let r = ProcessRule { match_: "ffmpeg".into(), mode: Mode::Cpu, threshold_percent: Some(5.0), subtree: true };
        assert!(match_rule(&e, &r).0); // 8.0 > 5.0
        let r2 = ProcessRule { match_: "ffmpeg".into(), mode: Mode::Cpu, threshold_percent: Some(9.0), subtree: true };
        assert!(!match_rule(&e, &r2).0); // 8.0 < 9.0
    }
}