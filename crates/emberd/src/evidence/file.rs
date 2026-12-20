//! 从会话日志和工具事件判断任务状态。按会话合并两种信号，再按主对话计数。
use crate::config::FileRule;
use crate::evidence::{EvidenceSource, SourceReport};
use crate::hooks::HookState;
use super::qoder_tree::{QoderTrees, qoder_agent_progress, qoder_pending_stop, qoder_worker_path};
use super::history::{FileIndex, History, Rule, WorkingFiles};
use super::transcript::{SCHEDULED_WAIT_LIMIT, Format, Transcript, Transcripts};
use chrono::{DateTime, Utc};
use ember_proto::Reason;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// 最小 glob 匹配：`*` 匹配非分隔符任意串，`**` 匹配含分隔符任意串。
// shortcut: 手写 glob 避免 regex/glob 依赖, 复杂 pattern（? []）不支持, 需要时加 glob crate
pub fn glob_match(pattern: &str, text: &str) -> bool {
    // The stock recursive rules scan long rollout names. A literal suffix
    // matches at any depth without trying each possible split of the path.
    if let Some(suffix) = pattern.strip_prefix("**/*")
        && !suffix.contains(['/', '*'])
    {
        return text.ends_with(suffix);
    }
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
            let end = t.iter().position(|ch| *ch == b'/').unwrap_or(t.len());
            for i in 0..=end {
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

pub(super) fn expand_home(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/") && let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(rest);
    }
    PathBuf::from(p)
}

/// 取 glob 的静态前缀目录（首个通配符之前）。
pub(super) fn static_prefix(pattern: &Path) -> PathBuf {
    let mut base = PathBuf::new();
    for comp in pattern.components() {
        let s = comp.as_os_str().to_string_lossy();
        if s.contains('*') { break; }
        base.push(comp.as_os_str());
    }
    if base == pattern {
        base.pop(); // An exact filename is a rule too.
    }
    base
}

pub(super) fn walk_files(base: &Path, pattern: &str, out: &mut Vec<PathBuf>) -> bool {
    let recursive = pattern.contains("**");
    let (name, tail) = pattern.split_once('/').unwrap_or((pattern, ""));
    let mut visit = |path: PathBuf, kind: std::fs::FileType| {
        if kind.is_dir() && (recursive || !tail.is_empty()) {
            return walk_files(&path, if recursive { "**" } else { tail }, out);
        }
        if kind.is_file() && (recursive || tail.is_empty()) {
            out.push(path);
        }
        true
    };
    // 固定目录和文件直接查找；只在通配符所在层枚举，避免扫描用户的 scratch 仓库。
    if !recursive && !name.contains('*') {
        if name.is_empty() || name == "." || name == ".." { return true; }
        let path = base.join(name);
        return match std::fs::symlink_metadata(&path) {
            Ok(meta) => visit(path, meta.file_type()),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound,
        };
    }
    let entries = match std::fs::read_dir(base) {
        Ok(entries) => entries,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    let mut complete = true;
    for entry in entries {
        let Ok(entry) = entry else { complete = false; continue };
        if !recursive && !glob_match(name, &entry.file_name().to_string_lossy()) { continue; }
        match entry.file_type() {
            Ok(kind) => complete &= visit(entry.path(), kind),
            Err(e) => complete &= e.kind() == std::io::ErrorKind::NotFound,
        }
    }
    complete
}

/// 会话计数降频间隔（秒）：working 每 tick 短路判定，计数低频全量，保节能。
const COUNT_INTERVAL_SECS: i64 = 10;

pub struct FileSource {
    history: History,
    evaluated_revision: Option<u64>,
    unreadable_revision: Option<u64>,
    transcripts: Transcripts,
    cached_agents: Vec<(String, usize)>,
    previous_sessions: BTreeSet<(String, String)>,
    working_files: WorkingFiles,
    shell_recovery: BTreeMap<usize, super::qoder_shell::ColdRecovery>,
    unpublished_files: BTreeSet<(usize, PathBuf)>,
    // Keep a superseded observation retired even after its transcript ages out.
    superseded: BTreeMap<(String, String), DateTime<Utc>>,
    cutoff_excluded: bool,
    had_events: bool,
    last_count_at: Option<DateTime<Utc>>,
}

impl FileSource {
    pub fn new(rules: Vec<FileRule>) -> Self {
        Self::with_history(History::new(rules, None))
    }

    pub fn watching(rules: Vec<FileRule>) -> Self {
        Self::watching_with_callback(rules, |_| {})
    }

    /// Wake the daemon after a publication (false) or an explicit sleep check (true).
    pub fn watching_with_callback(rules: Vec<FileRule>, changed: impl Fn(bool) + Send + 'static) -> Self {
        Self::with_history(History::new(rules, Some(Box::new(changed))))
    }

    fn with_history(history: History) -> Self {
        Self { history, evaluated_revision: None, unreadable_revision: None, transcripts: Transcripts::default(), cached_agents: vec![], previous_sessions: BTreeSet::new(), working_files: WorkingFiles::new(), shell_recovery: BTreeMap::new(), unpublished_files: BTreeSet::new(), superseded: BTreeMap::new(), cutoff_excluded: false, had_events: false, last_count_at: None }
    }

    pub fn cutoff_excluded_active(&self) -> bool { self.cutoff_excluded }

    /// Keep an expired Stop only while the configured transcript can still
    /// attribute output to that stopped turn. Lookup is by session identity.
    pub fn pending_background_stop(&mut self, now: DateTime<Utc>, stop: &HookState) -> bool {
        self.transcripts.track_qoder_failure(stop);
        let index = self.history.read();
        let sources = self.history.rules.iter().zip(index.iter());
        needs_stop(&mut self.transcripts, sources, self.history.revision().is_some(), stop, now)
    }

    pub fn reset_sleep_check(&mut self) { self.history.reset_sleep_check(); }

    /// A completed check stays complete until reset. Evaluate and call ready()
    /// afterward to reject updates racing the final decision.
    pub fn refresh_for_sleep(&mut self) -> bool { self.history.refresh_for_sleep() }

    pub fn sleep_check_failed(&self) -> bool {
        match self.history.sleep_check_result() {
            Some(false) => true,
            Some(true) => self.unreadable_revision.is_some() && self.unreadable_revision == self.history.revision(),
            None => false,
        }
    }

    /// Whether the most recent evaluation included a complete, current file index.
    pub fn ready(&self) -> bool {
        self.evaluated_revision.is_some() && self.evaluated_revision == self.history.revision()
    }
}

/// doctor 用：逐条 file 规则报告 base 是否存在、是否有新鲜命中（暴露用户自定义规则笔误）。
pub fn rule_status(rules: &[FileRule], now: DateTime<Utc>) -> Vec<ember_proto::RuleStatus> {
    let now_sys: SystemTime = now.into();
    rules.iter().map(|rule| {
        let spec = Rule::new(rule);
        let exists = spec.base.is_dir();
        let fresh = spec.scan().fresh(now_sys, spec.window).next().is_some();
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

fn stop_rule_applies(rule: &Rule, stop: &HookState) -> bool {
    if stop.active && !stop.codex_turn_boundary() { return false; }
    match stop.tool.as_str() {
        "qoder" => rule.lookup_sessions,
        "antigravity" => super::background::is_antigravity_primary(rule),
        "codex" => rule.format == Some(Format::Codex),
        _ => false,
    }
}

fn needs_stop<'a>(transcripts: &mut Transcripts, sources: impl Iterator<Item = (&'a Rule, &'a FileIndex)>,
                  ready: bool, stop: &HookState, now: DateTime<Utc>) -> bool {
    let mut sources = sources.filter(|(rule, _)| stop_rule_applies(rule, stop));
    if stop.tool == "codex" {
        return codex_needs_stop(transcripts, sources.map(|(_, files)| files), ready, stop, now);
    }
    sources.any(|(rule, files)| {
        if !ready || !files.complete { return true; }
        if rule.lookup_sessions {
            return qoder_pending_stop(transcripts, rule, files, stop, now).unwrap_or(true);
        }
        let path = rule.base.join(&stop.session_id).join(".system_generated/logs/transcript.jsonl");
        files.metadata(&path).is_some_and(|meta| {
            transcripts.inspect(Format::Antigravity, &path, meta, now).is_none_or(|log| {
                log.id() == Some(stop.session_id.as_str())
                    && (log.guards_wait(now, stop.observed_at) || (log.has_current_tasks() && !log.supersedes(stop)))
            })
        })
    })
}

fn codex_needs_stop<'a>(transcripts: &mut Transcripts, indexes: impl Iterator<Item = &'a FileIndex>,
                        ready: bool, stop: &HookState, now: DateTime<Utc>) -> bool {
    let at = SystemTime::from(now);
    if at.duration_since(stop.observed_at.into()).is_ok_and(|age| age > SCHEDULED_WAIT_LIMIT) {
        return false;
    }
    // A file may disappear during rotation. Only a complete, matching
    // rollout can confirm early cleanup, even with several search roots.
    let mut matched = false;
    for files in indexes {
        if !ready || !files.complete { return true; }
        for (path, meta, _) in files.fresh(at, SCHEDULED_WAIT_LIMIT) {
            if !path.extension().is_some_and(|ext| ext == "jsonl") { continue; }
            let Some(log) = transcripts.inspect(Format::Codex, path, meta, now) else { continue };
            if log.id() != Some(stop.session_id.as_str()) { continue; }
            matched = true;
            if log.needs_codex_boundary(at, stop) { return true; }
        }
    }
    !matched
}

/// During housekeeping, scan each disabled preset's primary paths at most once.
/// Its records never enter the activity evaluator.
pub(crate) fn disabled_stop_lookup(rules: &[FileRule], first: &HookState, now: DateTime<Utc>)
    -> impl FnMut(&HookState) -> bool + use<>
{
    let mut transcripts = Transcripts::default();
    let indexed: Vec<_> = rules.iter().map(Rule::new).filter_map(|mut rule| {
        rule.lookup_sessions = rule.format == Some(Format::Qoder);
        if !stop_rule_applies(&rule, first) { return None; }
        let files = rule.scan();
        Some((rule, files))
    }).collect();
    move |stop| needs_stop(&mut transcripts, indexed.iter().map(|(r, f)| (r, f)), true, stop, now)
}

impl EvidenceSource for FileSource {
    fn evaluate(&mut self, now: DateTime<Utc>) -> SourceReport {
        self.evaluate_with_events(now, &[])
    }
}

struct ActivityWindow<'a> {
    now: SystemTime,
    cutoff: Option<SystemTime>,
    closed_battery: bool,
    // Expired prompt observations can invalidate older waits but contribute
    // no activity themselves, even if the index was incomplete at hook read.
    codex_boundaries: BTreeMap<&'a str, &'a HookState>,
}

impl ActivityWindow<'_> {
    fn search_since(&self, rule: &Rule, hook_window: Option<Duration>) -> Option<SystemTime> {
        // Look back far enough to recover outstanding timers after a restart.
        let extra = match rule.format {
            Some(Format::Codex | Format::Antigravity | Format::Qoder) if rule.output_for.is_none() => SCHEDULED_WAIT_LIMIT,
            _ => hook_window.unwrap_or_default(),
        };
        self.now.checked_sub(rule.window.max(extra))
    }

    fn freshness(&self, rule: &Rule, mtime: SystemTime, log: Option<&Transcript>,
                 hook: Option<&HookState>) -> (bool, bool) {
        if let Some(log) = log.filter(|_| rule.format == Some(Format::Codex)) {
            let boundary = hook.or_else(|| self.codex_boundaries.get(log.id()?).copied());
            // Only scheduled waits qualify for the closed-battery exception.
            let ordinary = !self.closed_battery && self.cutoff.is_none();
            if log.codex_call_pending(self.now, boundary, ordinary) { return (true, true); }
        }
        let fresh = !self.now.duration_since(mtime).is_ok_and(|age| age > rule.window);
        let progress = self.cutoff.is_none_or(|cutoff| mtime >= cutoff);
        (fresh, progress)
    }
}

impl FileSource {
    pub fn evaluate_with_events(&mut self, now: DateTime<Utc>, events: &[HookState]) -> SourceReport {
        self.evaluate_with_cutoff(now, events, None)
    }

    pub fn evaluate_with_cutoff(&mut self, now: DateTime<Utc>, events: &[HookState], progress_since: Option<DateTime<Utc>>) -> SourceReport {
        self.evaluate_sample(now, events, progress_since, progress_since.is_some(), || now)
    }

    /// Preserve the tick's TTL/cutoff while admitting real writes that arrived
    /// during the daemon's power, process and file metadata reads.
    pub fn evaluate_live_with_cutoff(&mut self, now: DateTime<Utc>, events: &[HookState],
                                     progress_since: Option<DateTime<Utc>>, closed_battery: bool) -> SourceReport {
        self.evaluate_sample(now, events, progress_since, closed_battery, Utc::now)
    }

    fn evaluate_sample(&mut self, now: DateTime<Utc>, events: &[HookState], progress_since: Option<DateTime<Utc>>,
                       closed_battery: bool, sample_end: impl FnOnce() -> DateTime<Utc>) -> SourceReport {
        self.transcripts.track_qoder_failures(events);
        // Resolve evidence per conversation before counting chats or deciding to release sleep.
        let mut window = ActivityWindow {
            now: now.into(), cutoff: progress_since.map(Into::into), closed_battery,
            codex_boundaries: BTreeMap::new(),
        };
        let mut event_by_session = BTreeMap::new();
        for event in events {
            if event.codex_turn_boundary() {
                window.codex_boundaries.insert(event.session_id.as_str(), event);
                continue;
            }
            let label = match event.tool.as_str() {
                "antigravity" => "Antigravity",
                "codex" => "Codex",
                "qoder" => "Qoder",
                _ => continue,
            };
            event_by_session.insert((label, event.session_id.as_str()), event);
        }
        self.superseded.retain(|(name, id), observed| {
            event_by_session.get(&(name.as_str(), id.as_str())).is_some_and(|event| event.observed_at == *observed)
        });
        let mut ended = BTreeSet::new();
        let stale_hook_labels: BTreeSet<_> = event_by_session.iter().filter_map(|(&(label, _), event)| {
            (event.active && progress_since.is_some_and(|since| event.observed_at < since)).then_some(label)
        }).collect();
        let need_count = progress_since.is_some() || !event_by_session.is_empty() || self.had_events || self.cached_agents.is_empty() || self.last_count_at
            .map(|t| (now - t).num_seconds() >= COUNT_INTERVAL_SECS).unwrap_or(true);
        self.had_events = !event_by_session.is_empty();
        let mut sessions = BTreeSet::new();
        let mut qoder_trees: Vec<_> = self.history.rules.iter().map(|_| QoderTrees::default()).collect();
        let mut renewed_hooks = BTreeSet::new();
        let mut reasons = vec![];
        let mut working = false;
        let cached = self.history.read();
        let index = self.history.for_evaluation(&cached, &self.working_files, &mut self.unpublished_files,
            window.now, window.cutoff);
        let mut scan = self.transcripts.scan(sample_end());
        let mut working_files = WorkingFiles::new();
        let revision = self.history.revision();
        let complete = index.iter().all(|i| i.complete());
        self.evaluated_revision = revision.filter(|_| complete);
        self.unreadable_revision = revision.filter(|_| !complete);
        self.cutoff_excluded = false;
        let mut fresh_qoder_output = false;
        for (rule_index, (indexed_rule, files)) in self.history.rules.iter().zip(index.iter()).enumerate() {
            let rule = indexed_rule.output_for.map_or(indexed_rule, |i| &self.history.rules[i]);
            let qoder_projects = if indexed_rule.lookup_sessions { rule.qoder_projects() } else { None };
            // A current hook owns its own lifetime. Its background heartbeat
            // uses the stall window; standalone file evidence uses the rule's TTL.
            let hook_window = progress_since.filter(|_| indexed_rule.output_for.is_some()
                && stale_hook_labels.contains(agent_label(&rule.base.to_string_lossy())))
                .and_then(|since| (now - since).to_std().ok());
            let since = window.search_since(indexed_rule, hook_window);
            if let Some(i) = indexed_rule.output_for.filter(|_| rule.format == Some(Format::Qoder)) {
                let mut sample = super::qoder_shell::ShellSample {
                    known: scan.logs.known_qoder_owners(), reverse_failed: false,
                    history: &self.history, rule, primary: &index[i], outputs: files,
                    events: &event_by_session, scan: &mut scan, trees: &mut qoder_trees[i], cutoff: progress_since,
                };
                let recovery = self.shell_recovery.entry(rule_index).or_default();
                let shells = sample.collect(recovery, since, revision);
                fresh_qoder_output |= shells.uses_receipts;
                if shells.unreadable {
                    self.evaluated_revision = None;
                    self.unreadable_revision = revision;
                }
                for (path, shell) in shells.tasks {
                    let key = ("Qoder".to_owned(), shell.session);
                    if !shell.meets_cutoff {
                        self.cutoff_excluded |= self.previous_sessions.contains(&key);
                        continue;
                    }
                    working = true;
                    if reasons.is_empty() {
                        reasons.push(Reason { source: "file".into(), tool: key.0.clone(),
                            task: shell.owner.strip_prefix(&rule.base).unwrap_or(&shell.owner).display().to_string(),
                            detail: path.display().to_string() });
                    }
                    working_files.insert((rule_index, path), Some(shell.owner));
                    sessions.insert(key.clone());
                    renewed_hooks.insert(key);
                }
                continue;
            }
            for (evidence, evidence_meta, mtime) in files.fresh(since, scan.now.into()) {
                let (f, meta, output_task) = if let Some(i) = indexed_rule.output_for {
                    if evidence_meta.len() == 0 { continue; }
                    let Some((primary, task)) = super::background::primary_for(rule, evidence) else { continue };
                    let Some((f, meta)) = index[i].entry(&primary) else { continue };
                    (f, meta, Some(task))
                } else {
                    (evidence, evidence_meta, None)
                };
                let mut progress_at = mtime;
                let name = agent_label(&f.display().to_string()).to_string();
                let worker_root = qoder_projects.filter(|base| qoder_worker_path(base, f));
                let timer_only = output_task.is_none()
                    && matches!(rule.format, Some(Format::Qoder | Format::Antigravity))
                    && window.now.duration_since(mtime).is_ok_and(|age| age > rule.window);
                let mut session_id = None;
                if let Some(base) = worker_root {
                    // Only the primary transcript can own a scheduled Monitor.
                    if timer_only { continue; }
                    match qoder_agent_progress(&mut qoder_trees[rule_index], &mut scan, base, files, f, &event_by_session) {
                        Ok(Some((id, at))) => {
                            if at > scan.now { continue; }
                            progress_at = mtime.min(at.into());
                            session_id = Some(id);
                        }
                        Ok(None) => continue,
                        Err(()) => {
                            self.evaluated_revision = None;
                            self.unreadable_revision = revision;
                            continue;
                        }
                    }
                }
                let mut parsed = None;
                if worker_root.is_none() && let Some(format) = rule.format.filter(|_| f.extension().is_some_and(|ext| ext == "jsonl")) {
                    if need_count { scan.recent.insert(f.clone()); }
                    let Some(log) = scan.logs.inspect(format, f, meta, scan.now) else {
                        // Cold timer discovery is best effort. An unrelated archive
                        // must not block sleep. Keep checking a known active owner.
                        if timer_only && !self.working_files.contains_key(&(rule_index, f.clone())) { continue; }
                        self.evaluated_revision = None;
                        self.unreadable_revision = revision;
                        continue;
                    };
                    // Without an identity a partially written log cannot be
                    // reconciled with this tool's official session evidence.
                    if log.id().is_none() && event_by_session.keys().any(|(label, _)| *label == name) { continue; }
                    session_id = log.id().map(str::to_owned);
                    parsed = Some(log);
                }
                let output_progress = output_task.is_some_and(|task| parsed.is_some_and(|log| log.owns_output(task)));
                if output_task.is_some() && !output_progress { continue; }
                let session = session_id.unwrap_or_else(|| f.to_string_lossy().into_owned());
                let key = (name, session);
                let hook = event_by_session.get(&(key.0.as_str(), key.1.as_str())).copied();
                // A confirmed timer has its own lifetime, independent of the
                // foreground reply, file writes and the hook heartbeat.
                let waiting = output_task.is_none() && parsed.is_some_and(|log| log.waiting(window.now, hook));
                let (fresh, has_progress) = if waiting { (true, true) } else {
                    window.freshness(rule, progress_at, parsed, hook)
                };
                // Stale companion output can still renew a current hook. An
                // expired primary outside its own window cannot override one.
                if !fresh && !output_progress { continue; }
                let mut remember_file = || {
                    working_files.insert((rule_index, evidence.clone()), output_task.map(|_| f.clone()));
                };
                if waiting {
                    renewed_hooks.insert(key.clone());
                } else if worker_root.is_none() && let Some(event) = hook {
                    if let Some(log) = parsed {
                        if log.supersedes(event) { self.superseded.insert(key.clone(), event.observed_at); }
                        if !self.superseded.contains_key(&key) {
                            if event.active && (output_progress || log.active()) && has_progress {
                                remember_file();
                                renewed_hooks.insert(key);
                            }
                            continue;
                        }
                        if !output_progress && log.finished(event) { ended.insert(key); continue; }
                    } else {
                        continue;
                    }
                }
                if !fresh || (!waiting && !output_progress && parsed.is_some_and(|log| !log.active())) { continue; }
                if !has_progress {
                    self.cutoff_excluded |= self.previous_sessions.contains(&key);
                    continue;
                }
                working = true;
                remember_file();
                if reasons.is_empty() {
                    reasons.push(Reason { source: "file".into(), tool: key.0.clone(), task: f.strip_prefix(&rule.base).unwrap_or(f).display().to_string(), detail: evidence.display().to_string() });
                }
                if need_count {
                    sessions.insert(key);
                } else {
                    break; // 只需 working：短路
                }
            }
            if !need_count && working { break; }
        }
        if need_count && !fresh_qoder_output { self.history.suspend_qoder_receipts(); }
        for (&(label, id), event) in &event_by_session {
            let key = (label.to_owned(), id.to_owned());
            if self.superseded.contains_key(&key) { continue; }
            if event.active {
                if progress_since.is_some_and(|cutoff| event.observed_at < cutoff) && !renewed_hooks.contains(&key) {
                    self.cutoff_excluded |= self.previous_sessions.contains(&key);
                    continue;
                }
                working = true;
                sessions.insert(key);
                if reasons.is_empty() {
                    reasons.push(Reason { source: "hook".into(), tool: label.into(), task: id.into(), detail: "任务事件".into() });
                }
            } else {
                let ambiguous_end = event.qoder_turn_stop || event.qoder_failure_at == Some(event.observed_at);
                if !working && ambiguous_end && self.previous_sessions.contains(&key)
                    && super::qoder_tree::has_unfinished_work(event, &self.working_files, &self.history.rules,
                        &index, &mut qoder_trees, &mut scan).unwrap_or(true) {
                    ended.remove(&key);
                } else {
                    ended.insert(key);
                }
            }
        }
        let explicit_end = !working && !self.previous_sessions.is_empty() && self.previous_sessions.is_subset(&ended);
        if need_count {
            let active_ids = |tool: &'static str| {
                sessions.iter().filter_map(move |(name, id)| (name == tool).then_some(id.as_str()))
            };
            scan.logs.retain(&scan.recent, now, |path, id| {
                if event_by_session.contains_key(&(agent_label(&path.to_string_lossy()), id)) {
                    index.iter().find_map(|files| files.metadata(path))
                } else { None }
            });
            let parents = |format, tool| {
                let stale = self.history.rules.iter().zip(index.iter())
                    .filter(move |(rule, _)| rule.output_for.is_none() && rule.format == Some(format))
                    .flat_map(|(rule, files)| files.older(window.now, rule.window));
                self.transcripts.parents(format, stale, active_ids(tool))
            };
            let codex_parents = parents(Format::Codex, "Codex");
            let antigravity_parents = parents(Format::Antigravity, "Antigravity");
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
            self.previous_sessions = sessions;
            self.last_count_at = Some(now);
        } else if !working {
            self.cached_agents.clear();
            self.previous_sessions.clear();
        }
        if need_count || !working {
            self.working_files = working_files;
        } else {
            // Short-circuit evaluations only visited some of the active files.
            self.working_files.extend(working_files);
        }
        SourceReport { source_id: "activity".into(), working, explicit_end, reasons, warnings: vec![], agents: self.cached_agents.clone() }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn cutoff_requires_progress_in_the_same_session_and_respects_stops() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join(".qoder/projects");
        std::fs::create_dir_all(&dir).unwrap();
        let mut source = FileSource::new(vec![FileRule {
            glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: 600,
        }]);
        let now = Utc::now();
        let cutoff = now - chrono::Duration::seconds(30);
        let old = cutoff - chrono::Duration::seconds(1);
        let fresh = cutoff + chrono::Duration::seconds(1);
        let mut hook = HookState { codex_boundary_at: None, guard_only: false, qoder_turn_stop: false, qoder_hard_stop_at: None, qoder_failure_at: None, tool: "qoder".into(), session_id: "a".into(), active: true, turn_id: None, observed_at: old };
        let tick = |source: &mut FileSource, hook: &HookState| source.evaluate_with_cutoff(now, std::slice::from_ref(hook), Some(cutoff));
        assert!(!tick(&mut source, &hook).working, "expired hook alone");
        let write = |id, time: DateTime<Utc>| {
            let path = dir.join(format!("{id}.jsonl"));
            std::fs::write(&path, format!(r#"{{"type":"user","sessionId":"{id}","message":{{"role":"user"}}}}"#)).unwrap();
            std::fs::File::open(path).unwrap().set_modified(time.into()).unwrap();
        };
        write("b", fresh);
        assert_eq!(tick(&mut source, &hook).agents, [("Qoder".into(), 1)], "another log cannot renew this hook");
        write("b", old);
        write("a", fresh);
        assert_eq!(tick(&mut source, &hook).agents, [("Qoder".into(), 1)], "matching active log renews session");
        hook.active = false;
        hook.observed_at = now;
        assert!(!tick(&mut source, &hook).working, "Stop retires matching log");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_background_output_renews_only_its_linked_current_turn() {
        use serde_json::json;
        use std::fs;
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let now = Utc::now();
        let old = now - chrono::Duration::minutes(18);
        let cutoff = now - chrono::Duration::minutes(5);
        for app in ["antigravity-cli", "antigravity", "antigravity-ide"] {
            let brain = root.join(".gemini").join(app).join("brain");
            let generated = brain.join("chat/.system_generated");
            fs::create_dir_all(generated.join("logs")).unwrap();
            let tasks = generated.join("tasks");
            fs::create_dir(&tasks).unwrap();
            let primary = generated.join("logs/transcript.jsonl");
            let rule = FileRule {
                glob: format!("{}/*/.system_generated/logs/transcript.jsonl", brain.display()),
                freshness_window_secs: 180,
            };
            let prompt = json!({"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE"});
            let launch = json!({"type":"GENERIC","source":"MODEL","status":"RUNNING",
                "content":"Starting command\nTool is running as a background task with task id: chat/task-1461"});
            let write_primary = |rows: &[&serde_json::Value]| {
                let replacement = primary.with_extension("tmp");
                fs::write(&replacement, rows.iter().map(|r| format!("{r}\n")).collect::<String>()).unwrap();
                fs::File::open(&replacement).unwrap().set_modified(old.into()).unwrap();
                fs::rename(replacement, &primary).unwrap();
            };
            write_primary(&[&prompt, &launch]);
            let hook = HookState { codex_boundary_at: None, guard_only: false, qoder_turn_stop: false, qoder_hard_stop_at: None, qoder_failure_at: None, tool: "antigravity".into(), session_id: "chat".into(), active: true,
                turn_id: None, observed_at: now - chrono::Duration::minutes(6) };
            let mut source = FileSource::new(vec![rule.clone()]);
            let tick = |src: &mut FileSource, events: &[HookState]| src.evaluate_with_cutoff(now, events, Some(cutoff));
            let active = std::slice::from_ref(&hook);
            let output = tasks.join("task-1461.log");
            let write = |path: &Path, time: DateTime<Utc>| {
                fs::write(path, "Status: RUNNING 6m2s").unwrap();
                fs::File::open(path).unwrap().set_modified(time.into()).unwrap();
            };
            write(&tasks.join("task-87.log"), now);
            write(&tasks.join("debug.log"), now);
            let other = brain.join("other/.system_generated/tasks");
            fs::create_dir_all(&other).unwrap();
            write(&other.join("task-1461.log"), now);
            assert!(!tick(&mut source, active).working, "{app}: unrelated output or approval stall");
            symlink(other.join("task-1461.log"), &output).unwrap();
            assert!(!tick(&mut source, active).working, "{app}: symlink");
            fs::remove_file(&output).unwrap();
            write(&output, old);
            assert!(!tick(&mut source, active).working, "{app}: stale output");
            write(&output, now - chrono::Duration::minutes(4));
            assert!(tick(&mut source, active).working, "{app}: a valid hook uses the stall window");
            assert!(!tick(&mut source, &[]).working, "{app}: standalone output uses the preset window");
            write(&output, now);
            assert_eq!(tick(&mut source, active).agents, [("Antigravity".into(), 1)], "{app}: linked output");
            assert_eq!(tick(&mut FileSource::new(vec![rule.clone()]), &[]).agents,
                [("Antigravity".into(), 1)], "{app}: cold start after hook expiry");
            let stopped = HookState {active: false, observed_at: now, ..hook};
            assert!(!tick(&mut source, &[stopped]).working, "{app}: Stop");
            let saved = generated.join("saved");
            fs::rename(&tasks, &saved).unwrap();
            symlink(&other, &tasks).unwrap();
            assert!(!tick(&mut source, &[]).working, "{app}: symlinked task directory");
            fs::remove_file(&tasks).unwrap();
            fs::rename(&saved, &tasks).unwrap();
            write_primary(&[&prompt, &launch, &prompt]);
            assert!(!tick(&mut source, &[]).working, "{app}: prior turn's output");
            let callback = json!({"type":"SYSTEM_MESSAGE","source":"SYSTEM","status":"DONE",
                "content":"[Message] timestamp=now sender=chat/task-1461 priority=1 content=done"});
            write_primary(&[&prompt, &launch, &callback]);
            assert!(!tick(&mut source, &[]).working, "{app}: completed task");
            let generic = json!({"type":"GENERIC","source":"MODEL","status":"RUNNING",
                "content":"some log that mentions task id: chat/task-1461"});
            write_primary(&[&prompt, &generic]);
            assert!(!tick(&mut source, &[]).working, "{app}: no native launch receipt");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn final_sleep_check_observes_output_appended_after_an_idle_evaluation() {
        use std::fs;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let brain = root.join(".gemini/antigravity-cli/brain");
        let generated = brain.join("c/.system_generated");
        fs::create_dir_all(generated.join("logs")).unwrap();
        fs::create_dir(generated.join("tasks")).unwrap();
        let now = Utc::now();
        let cutoff = now - chrono::Duration::minutes(5);
        let old = now - chrono::Duration::minutes(20);
        let primary = generated.join("logs/transcript.jsonl");
        fs::write(&primary, r#"{"type":"GENERIC","source":"MODEL","status":"RUNNING","content":"Tool is running as a background task with task id: c/task-7"}"#).unwrap();
        fs::File::open(primary).unwrap().set_modified(old.into()).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let rule = FileRule { glob: brain.join("*/.system_generated/logs/transcript.jsonl").display().to_string(),
            freshness_window_secs: 180 };
        let mut source = FileSource::watching_with_callback(vec![rule], move |checked| {
            let _ = send.send(checked);
        });
        let timeout = Duration::from_secs(12);
        assert!(!receive.recv_timeout(timeout).unwrap());
        assert!(!source.evaluate_with_cutoff(now, &[], Some(cutoff)).working);
        let output = generated.join("tasks/task-7.log");
        fs::write(&output, "progress").unwrap();
        fs::File::open(output).unwrap().set_modified(now.into()).unwrap();
        assert!(!source.refresh_for_sleep());
        while !receive.recv_timeout(timeout).unwrap() {}
        assert!(source.refresh_for_sleep());
        assert!(source.evaluate_with_cutoff(now, &[], Some(cutoff)).working);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exact_custom_file_rule_protects_only_its_named_file() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("my-tool.log");
        let mut src = FileSource::new(vec![FileRule { glob: path.display().to_string(), freshness_window_secs: 60 }]);
        std::fs::write(dir.join("other.log"), "unrelated").unwrap();
        assert!(!src.evaluate(Utc::now()).working);
        std::fs::write(&path, "working").unwrap();
        assert!(src.evaluate(Utc::now()).working);
        std::fs::remove_dir_all(dir).unwrap();
    }

    fn codex_rollout() -> (PathBuf, FileRule, std::fs::File) {
        use std::io::Write;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join(".codex/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let rule = FileRule { glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: 180 };
        let mut log = std::fs::File::create(dir.join("chat.jsonl")).unwrap();
        writeln!(log, r#"{{"type":"session_meta","payload":{{"id":"chat"}}}}"#).unwrap();
        (root, rule, log)
    }

    fn codex_hook(turn: &str, observed_at: DateTime<Utc>) -> HookState {
        HookState {
            tool: "codex".into(), session_id: "chat".into(), turn_id: Some(turn.into()),
            active: true, observed_at, codex_boundary_at: None, guard_only: false, qoder_turn_stop: false,
            qoder_hard_stop_at: None, qoder_failure_at: None,
        }
    }

    #[test]
    fn codex_wait_cannot_renew_a_newer_hook_only_turn() {
        use serde_json::json;
        use std::io::Write;
        let (root, rule, mut log) = codex_rollout();
        let now = Utc::now();
        let ago = |minutes| now - chrono::Duration::minutes(minutes);
        writeln!(log, "{}", json!({"type":"event_msg","timestamp":ago(21),
            "payload":{"type":"task_started","turn_id":"a"}})).unwrap();
        writeln!(log, "{}", json!({"type":"response_item","timestamp":ago(20),"payload":{
            "type":"function_call","namespace":"clock","name":"sleep","call_id":"wait",
            "arguments":r#"{"duration_ms":1800000}"#}})).unwrap();
        log.set_modified(ago(20).into()).unwrap();
        let mut source = FileSource::new(vec![rule]);
        let mut tick = |turn, age| source.evaluate_live_with_cutoff(
            now, &[codex_hook(turn, ago(age))], Some(ago(5)), true).working;
        assert!(tick("a", 10), "later heartbeat in the same turn");
        assert!(tick("previous", 22), "rollout advanced past the hook");
        assert!(tick("b", 1), "new turn has its own fresh hook");
        assert!(!tick("b", 10), "a silent new turn has no timer of its own");
        assert!(source.cutoff_excluded_active());
        let later = now + chrono::Duration::minutes(6);
        let expired = |turn| HookState { guard_only: true, ..codex_hook(turn, ago(10)) };
        assert!(!source.pending_background_stop(later, &expired("a")));
        assert!(source.evaluate_with_events(later, &[expired("a")]).working, "same turn still waiting");
        assert!(source.pending_background_stop(later, &expired("b")));
        assert!(!source.evaluate_with_events(later, &[expired("b")]).working,
            "hook expiry cannot revive the old timer");
        writeln!(log, "{}", json!({"type":"event_msg","timestamp":ago(9),
            "payload":{"type":"turn_aborted","turn_id":"b"}})).unwrap();
        log.set_modified(ago(9).into()).unwrap();
        assert!(source.pending_background_stop(later, &expired("b")),
            "ending b does not make a current again");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_undated_parallel_calls_share_the_tail_write_until_their_own_results() {
        use serde_json::json;
        use std::io::Write;
        let (root, rule, mut log) = codex_rollout();
        let now = Utc::now();
        let item = |kind, id| json!({"type":"response_item","payload":{"type":kind,"call_id":id}});
        for row in [item("function_call", "a"), item("custom_tool_call", "b"), item("function_call_output", "a")] {
            writeln!(log, "{row}").unwrap();
        }
        let modified = now - chrono::Duration::minutes(4);
        log.set_modified(modified.into()).unwrap();
        let mut source = FileSource::new(vec![rule]);
        assert!(source.evaluate(now).working);
        assert!(!source.evaluate_with_cutoff(now, &[], Some(now - chrono::Duration::minutes(5))).working);
        writeln!(log, "{}", item("custom_tool_call_output", "b")).unwrap();
        log.set_modified(modified.into()).unwrap();
        assert!(!source.evaluate(now).working);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_undated_call_does_not_inherit_later_metadata_on_restart() {
        use std::io::Write;
        let (root, rule, mut log) = codex_rollout();
        let mut source = FileSource::new(vec![rule.clone()]);
        let now = Utc::now();
        let start = now - chrono::Duration::minutes(20);
        writeln!(log, r#"{{"type":"response_item","payload":{{"type":"function_call","call_id":"x"}}}}"#).unwrap();
        log.set_modified(start.into()).unwrap();
        assert!(source.evaluate(start + chrono::Duration::minutes(4)).working);
        writeln!(log, r#"{{"type":"event_msg","payload":{{"type":"token_count"}}}}"#).unwrap();
        log.set_modified((now - chrono::Duration::minutes(4)).into()).unwrap();
        assert!(!source.evaluate(now).working);
        assert!(!FileSource::new(vec![rule]).evaluate(now).working);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_interrupt_survives_a_transient_rollout_read_error_within_the_timer_limit() {
        let (root, rule, log) = codex_rollout();
        let now = Utc::now();
        log.set_modified((now - chrono::Duration::minutes(20)).into()).unwrap();
        let stop = HookState { active: false, ..codex_hook("a", now - chrono::Duration::minutes(18)) };
        let mut keep = disabled_stop_lookup(&[rule], &stop, now);
        let path = root.join(".codex/sessions/chat.jsonl");
        let moved = root.join("moved");
        std::fs::rename(&path, &moved).unwrap();
        assert!(keep(&stop), "rollout disappeared between indexing and open");
        assert!(!keep(&HookState { observed_at: now - chrono::Duration::minutes(61), ..stop.clone() }));
        std::fs::rename(moved, path).unwrap();
        assert!(!keep(&stop), "a readable rollout confirms no pending wait");
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_silent_call_expires_from_launch_even_when_metadata_is_appended() {
        use serde_json::json;
        use std::fs;
        use std::io::Write;

        let (root, rule, mut log) = codex_rollout();
        let launch = Utc::now() - chrono::Duration::minutes(15);
        let at = |secs| launch + chrono::Duration::seconds(secs);
        writeln!(log, "{}", json!({"type":"event_msg","payload":{"type":"task_started","turn_id":"t"}})).unwrap();
        writeln!(log, "{}", json!({"type":"response_item","timestamp":launch,
            "payload":{"type":"custom_tool_call","name":"exec","call_id":"one"}})).unwrap();
        log.set_modified(launch.into()).unwrap();

        let mut source = FileSource::new(vec![rule.clone()]);
        assert_eq!(source.evaluate(at(240)).agents, [("Codex".into(), 1)]);
        assert!(!FileSource::new(vec![rule.clone()]).evaluate(at(700)).working);
        for cutoff in [at(60), at(-60)] {
            assert!(!source.evaluate_with_cutoff(at(240), &[], Some(cutoff)).working);
        }
        let mut hook = codex_hook("t", at(1));
        let report = source.evaluate_with_events(at(240), std::slice::from_ref(&hook));
        assert_eq!(report.reasons[0].source, "hook");
        hook.active = false;
        let stopped = source.evaluate_with_events(at(240), std::slice::from_ref(&hook));
        assert!(!stopped.working && stopped.explicit_end);

        writeln!(log, "{}", json!({"type":"event_msg","timestamp":at(400),"payload":{"type":"token_count"}})).unwrap();
        log.set_modified(at(400).into()).unwrap();
        assert!(source.evaluate(at(600)).working);
        assert!(!source.evaluate(at(601)).working);
        assert!(!FileSource::new(vec![rule.clone()]).evaluate(at(601)).working);

        // Searching farther back for calls must not pull an expired terminal
        // record into reconciliation with an otherwise valid hook.
        writeln!(log, "{}", json!({"type":"event_msg","timestamp":at(405),
            "payload":{"type":"turn_complete","turn_id":"t"}})).unwrap();
        log.set_modified(at(405).into()).unwrap();
        hook.active = true;
        assert!(FileSource::new(vec![rule]).evaluate_with_events(at(601), &[hook]).working);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_clock_sleep_covers_only_its_session_until_the_scheduled_return() {
        use serde_json::json;
        use std::io::Write;

        let (root, rule, mut log) = codex_rollout();
        let start = Utc::now() - chrono::Duration::hours(2);
        let at = |secs| start + chrono::Duration::seconds(secs);
        let call = |duration_ms: u64| json!({"type":"response_item","timestamp":start,"payload":{
            "type":"function_call","namespace":"clock","name":"sleep","call_id":"wait",
            "arguments":json!({"duration_ms":duration_ms}).to_string()}});
        writeln!(log, "{}", call(663_000)).unwrap();
        log.set_modified(start.into()).unwrap();
        let hook = HookState {
            tool: "codex".into(), session_id: "chat".into(), turn_id: None, active: true,
            observed_at: start, codex_boundary_at: None, guard_only: false, qoder_turn_stop: false, qoder_hard_stop_at: None, qoder_failure_at: None,
        };
        let other = HookState { session_id: "other".into(), ..hook.clone() };
        let mut source = FileSource::new(vec![rule.clone()]);
        let battery = |src: &mut FileSource, secs: i64, events: &[HookState]| {
            src.evaluate_live_with_cutoff(at(secs), events, Some(at(secs - 300)), true)
        };
        assert!(source.evaluate(at(650)).working, "past the ordinary tool window");
        let report = battery(&mut source, 660, &[hook.clone(), other]);
        assert_eq!(report.agents, [("Codex".into(), 1)]);
        assert_eq!(report.reasons[0].task, "chat");
        assert!(!source.cutoff_excluded_active());
        assert!(battery(&mut FileSource::new(vec![rule.clone()]), 663, &[]).working);
        assert!(source.evaluate_live_with_cutoff(at(670), &[], None, true).working);
        let stopped = HookState { active: false, observed_at: at(671), ..hook.clone() };
        assert!(!battery(&mut source, 672, &[stopped]).working);

        // A later write is neither a new timer nor a reason to restart this countdown.
        writeln!(log, "{}", json!({"type":"event_msg","payload":{"type":"token_count"}})).unwrap();
        log.set_modified(at(400).into()).unwrap();
        assert!(battery(&mut source, 692, &[]).working);
        assert!(!battery(&mut source, 694, &[hook]).working);
        assert!(!source.evaluate(at(694)).working);

        // A short wait doesn't inherit the 10-minute fallback for ordinary tools.
        writeln!(log, "{}", json!({"type":"event_msg","payload":{"type":"turn_started"}})).unwrap();
        writeln!(log, "{}", call(210_000)).unwrap();
        log.set_modified(start.into()).unwrap();
        let mut short = FileSource::new(vec![rule.clone()]);
        assert!(short.evaluate(at(239)).working);
        assert!(!short.evaluate(at(241)).working);

        writeln!(log, "{}", json!({"type":"event_msg","payload":{"type":"turn_started"}})).unwrap();
        writeln!(log, "{}", call(u64::MAX)).unwrap();
        log.set_modified(at(400).into()).unwrap();
        assert!(battery(&mut FileSource::new(vec![rule]), 3_599, &[]).working);
        assert!(!source.evaluate(at(3_601)).working);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_clock_sleep_requires_an_unanswered_timed_call_in_the_current_turn() {
        use serde_json::json;
        use std::io::Write;

        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join(".codex/sessions");
        std::fs::create_dir_all(&dir).unwrap();
        let mut log = std::fs::File::create(dir.join("chat.jsonl")).unwrap();
        let mut source = FileSource::new(vec![FileRule {
            glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: 180,
        }]);
        let now = Utc::now();
        let start = now - chrono::Duration::seconds(650);
        let event = |kind, turn| json!({"type":"event_msg","payload":{"type":kind,"turn_id":turn}});
        let call = json!({"type":"response_item","timestamp":start,"payload":{"type":"function_call",
            "namespace":"clock","name":"sleep","call_id":"one","arguments":r#"{"duration_ms":663000}"#}});
        let output = |id| json!({"type":"response_item","payload":{"type":"function_call_output","call_id":id}});
        let mut append = |row, working| {
            writeln!(log, "{row}").unwrap();
            log.set_modified(start.into()).unwrap();
            let report = source.evaluate_with_cutoff(now, &[], Some(now - chrono::Duration::seconds(300)));
            assert_eq!(report.working, working, "{row}");
        };
        append(event("task_started", "current"), false);
        append(call.clone(), true);
        append(output("other"), true);
        append(event("turn_aborted", "old"), true);
        append(output("one"), false);
        for end in ["task_complete", "turn_complete", "turn_aborted"] {
            append(event("turn_started", "current"), false);
            append(call.clone(), true);
            append(event(end, "current"), false);
            append(call.clone(), false);
        }
        for (field, value) in [
            ("namespace", "other"), ("name", "exec"), ("type", "custom_tool_call"), ("call_id", ""),
            ("arguments", "bad JSON"), ("arguments", r#"{"duration_ms":-1}"#),
            ("arguments", r#"{"duration_ms":"663000"}"#),
        ] {
            let mut invalid = call.clone();
            invalid["payload"][field] = json!(value);
            append(event("task_started", "current"), false);
            append(invalid, false);
        }
        append(event("turn_started", "next"), false);
        let mut undated = call;
        undated["timestamp"] = json!(null);
        append(undated, false);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_only_unanswered_calls_in_the_current_turn_extend_the_file_window() {
        use serde_json::json;
        use std::fs;
        use std::io::Write;

        let (root, rule, mut log) = codex_rollout();
        let now = Utc::now();
        let mut source = FileSource::new(vec![rule]);
        let event = |kind, turn| json!({"type":"event_msg","payload":{"type":kind,"turn_id":turn}});
        let item = |kind, id| json!({"type":"response_item","payload":{"type":kind,"call_id":id}});
        let mut append = |row, working| {
            writeln!(log, "{row}").unwrap();
            log.set_modified((now - chrono::Duration::seconds(240)).into()).unwrap();
            assert_eq!(source.evaluate(now).working, working, "{row}");
        };
        append(event("task_started", "a"), false);
        append(item("custom_tool_call", ""), false);
        append(json!({"type":"response_item","payload":{"type":"function_call","turn_id":"old","call_id":"old"}}), false);
        append(item("function_call", "1"), true);
        append(item("custom_tool_call", "2"), true);
        append(item("function_call_output", "1"), true);
        append(event("user_message", "a"), true);
        append(event("turn_aborted", "other"), true);
        append(item("custom_tool_call_output", "2"), false);
        append(item("function_call", "3"), true);
        append(event("turn_started", "b"), false);
        append(item("function_call", "4"), true);
        append(event("task_started", "c"), false);
        for end in ["task_complete", "turn_complete", "turn_aborted"] {
            append(event("task_started", "current"), false);
            append(item("custom_tool_call", "5"), true);
            append(event(end, "current"), false);
            append(item("function_call", "late"), false);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn later_codex_turn_and_native_abort_supersede_only_the_matching_hook() {
        use std::fs;
        use std::io::Write;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join(".codex/sessions");
        fs::create_dir_all(&dir).unwrap();
        let mut log = fs::File::create(dir.join("chat.jsonl")).unwrap();
        let mut src = FileSource::new(vec![FileRule {
            glob: format!("{}/**/*.jsonl", dir.display()),
            freshness_window_secs: 180,
        }]);
        let now = Utc::now() + chrono::Duration::seconds(1);
        let mut hook = HookState {
            codex_boundary_at: None, guard_only: false, qoder_turn_stop: false,
            qoder_hard_stop_at: None,
            qoder_failure_at: None,
            tool: "codex".into(),
            session_id: "c".into(),
            turn_id: Some("first".into()),
            active: false,
            observed_at: now,
        };
        writeln!(log, r#"{{"type":"session_meta","payload":{{"id":"c"}}}}"#).unwrap();
        let row = |name, turn| serde_json::json!({"type":"event_msg","payload":{"type":name,"turn_id":turn}});
        writeln!(log, "{}", row("task_started", "first")).unwrap();
        let mut tick = |sec, event: &HookState| {
            src.evaluate_with_events(
                now + chrono::Duration::seconds(sec),
                std::slice::from_ref(event),
            )
        };
        assert!(!tick(1, &hook).working);
        writeln!(log, "{}", row("user_message", "first")).unwrap();
        assert!(!tick(2, &hook).working, "late row from interrupted turn");
        writeln!(log, "{}", row("task_started", "second")).unwrap();
        assert_eq!(tick(3, &hook).agents, [("Codex".into(), 1)]);
        hook.turn_id = Some("second".into());
        hook.observed_at = now + chrono::Duration::seconds(4);
        hook.active = true;
        assert!(tick(5, &hook).working);
        writeln!(log, "{}", row("turn_aborted", "first")).unwrap();
        assert!(tick(6, &hook).working, "late abort from another turn");
        writeln!(log, "{}", row("turn_aborted", "second")).unwrap();
        let ended = tick(7, &hook);
        assert!(!ended.working && ended.explicit_end);
        // B was visible in the rollout. C has only a hook start followed by a
        // native abort; the older B identity must not discard C's own abort.
        hook.turn_id = Some("third".into());
        hook.observed_at = now + chrono::Duration::seconds(8);
        assert!(tick(9, &hook).working);
        writeln!(log, "{}", row("turn_aborted", "third")).unwrap();
        let ended = tick(10, &hook);
        assert!(!ended.working && ended.explicit_end);
        assert!(
            !tick(300, &hook).working,
            "stale log must not resurrect the old hook"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn qoder_tool_results_and_titles_do_not_restart_a_stopped_conversation() {
        use std::fs;
        use std::io::Write;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join(".qoder/projects/repo");
        fs::create_dir_all(&dir).unwrap();
        let mut log = fs::File::create(dir.join("q.jsonl")).unwrap();
        let mut src = FileSource::new(vec![FileRule {
            glob: format!("{}/**/*.jsonl", dir.parent().unwrap().display()),
            freshness_window_secs: 180,
        }]);
        let now = Utc::now() + chrono::Duration::seconds(1);
        let mut hook = HookState {
            codex_boundary_at: None, guard_only: false, qoder_turn_stop: false,
            qoder_hard_stop_at: None,
            qoder_failure_at: None,
            tool: "qoder".into(),
            session_id: "q".into(),
            turn_id: None,
            active: false,
            observed_at: now,
        };
        let mut tick = |sec, event: &HookState| {
            src.evaluate_with_events(
                now + chrono::Duration::seconds(sec),
                std::slice::from_ref(event),
            )
        };
        writeln!(
            log,
            r#"{{"type":"user","sessionId":"q","message":{{"role":"user","content":"old"}}}}"#
        )
        .unwrap();
        assert!(!tick(1, &hook).working);
        writeln!(log, r#"{{"type":"user","sessionId":"q","message":{{"role":"user","content":[{{"type":"tool_result"}}]}}}}"#).unwrap();
        writeln!(log, r#"{{"type":"ai-title","sessionId":"q"}}"#).unwrap();
        assert!(!tick(2, &hook).working);
        writeln!(
            log,
            r#"{{"type":"user","sessionId":"q","message":{{"role":"user","content":"new"}}}}"#
        )
        .unwrap();
        assert_eq!(tick(3, &hook).agents, [("Qoder".into(), 1)]);
        hook.active = true;
        hook.observed_at = now + chrono::Duration::seconds(4);
        assert!(tick(5, &hook).working);
        writeln!(
            log,
            r#"{{"type":"result","subtype":"error_during_execution","sessionId":"q"}}"#
        )
        .unwrap();
        let ended = tick(6, &hook);
        assert!(!ended.working && ended.explicit_end);
        writeln!(log, r#"{{"type":"user","sessionId":"q","message":{{"content":[{{"type":"tool_result"}}]}}}}"#).unwrap();
        assert!(!tick(7, &hook).working);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn antigravity_new_prompt_after_a_quiet_period_and_background_reply() {
        use std::fs;
        use std::io::Write;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let brain = root.join(".gemini/antigravity/brain");
        let dir = brain.join("a/.system_generated/logs");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("transcript.jsonl");
        let mut log = fs::File::create(&path).unwrap();
        let mut src = FileSource::new(vec![FileRule {
            glob: format!(
                "{}/*/.system_generated/logs/transcript.jsonl",
                brain.display()
            ),
            freshness_window_secs: 180,
        }]);
        let now = Utc::now() + chrono::Duration::seconds(1);
        let mut hook = HookState {
            codex_boundary_at: None, guard_only: false, qoder_turn_stop: false,
            qoder_hard_stop_at: None,
            qoder_failure_at: None,
            tool: "antigravity".into(),
            session_id: "a".into(),
            turn_id: None,
            active: false,
            observed_at: now,
        };
        let mut tick = |sec, event: &HookState| {
            src.evaluate_with_events(
                now + chrono::Duration::seconds(sec),
                std::slice::from_ref(event),
            )
        };
        let prompt = r#"{"type":"USER_INPUT","source":"USER_EXPLICIT","status":"DONE"}"#;
        writeln!(log, "{prompt}").unwrap();
        assert!(!tick(1, &hook).working);
        assert!(!tick(200, &hook).working);
        writeln!(log, "{prompt}").unwrap();
        log.set_modified((now + chrono::Duration::seconds(201)).into())
            .unwrap();
        assert_eq!(tick(202, &hook).agents, [("Antigravity".into(), 1)]);
        hook.active = true; // Stop(fullyIdle:false)
        hook.observed_at = now + chrono::Duration::seconds(203);
        writeln!(
            log,
            r#"{{"type":"PLANNER_RESPONSE","source":"MODEL","status":"DONE"}}"#
        )
        .unwrap();
        log.set_modified((now + chrono::Duration::seconds(204)).into())
            .unwrap();
        assert_eq!(tick(205, &hook).agents, [("Antigravity".into(), 1)]);
        writeln!(
            log,
            r#"{{"type":"PLANNER_RESPONSE","source":"MODEL","status":"CANCELED"}}"#
        )
        .unwrap();
        log.set_modified((now + chrono::Duration::seconds(206)).into())
            .unwrap();
        let ended = tick(207, &hook);
        assert!(!ended.working && ended.explicit_end);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn cold_start_uses_semantic_row_time_instead_of_metadata_mtime() {
        use std::fs;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join(".qoder/projects");
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now() + chrono::Duration::seconds(1);
        let hook = HookState {
            codex_boundary_at: None, guard_only: false, qoder_turn_stop: false,
            qoder_hard_stop_at: None,
            qoder_failure_at: None,
            tool: "qoder".into(),
            session_id: "q".into(),
            turn_id: None,
            active: false,
            observed_at: now,
        };
        for (age, working) in [(-1, false), (1, true)] {
            let prompt = serde_json::json!({"type":"user","sessionId":"q","timestamp":now + chrono::Duration::seconds(age),
                "message":{"content":[{"type":"text","text":"hello"}]}});
            let title = serde_json::json!({"type":"ai-title","sessionId":"q","timestamp":now + chrono::Duration::seconds(2)});
            fs::write(dir.join("q.jsonl"), format!("{prompt}\n{title}\n")).unwrap();
            let mut src = FileSource::new(vec![FileRule {
                glob: format!("{}/**/*.jsonl", dir.display()),
                freshness_window_secs: 180,
            }]);
            assert_eq!(
                src.evaluate_with_events(
                    now + chrono::Duration::seconds(3),
                    std::slice::from_ref(&hook)
                )
                .working,
                working
            );
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn glob_double_star_recursive() {
        assert!(glob_match("**/*.jsonl", "a/b/c.jsonl"));
        assert!(glob_match("**/*.jsonl", "c.jsonl"));
        assert!(!glob_match("**/*.jsonl", "a/b/c.txt"));
        assert!(!glob_match("**/*.jsonl", "old.jsonl/会话.txt"));
        assert!(glob_match("**/task-*.log", "项目/jobs/task-1.log"));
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
        let mut source = FileSource::new(rules.clone());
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
            assert!(!rule_status(&rules, Utc::now()).iter().any(|r| r.fresh));

            let primary = logs.join("transcript.jsonl");
            fs::write(&primary, b"{\"type\":\"USER_INPUT\"}\n").unwrap();
            fs::create_dir(brain.join("alias")).unwrap();
            symlink(chat.join(".system_generated"), brain.join("alias/.system_generated")).unwrap();
            let now = Utc::now();
            let report = source.evaluate(now);
            assert!(report.working, "{app}: primary transcript");
            assert_eq!(report.agents, [("Antigravity".into(), 1)]);
            assert_eq!(rule_status(&rules, now).iter().filter(|r| r.fresh).count(), 1);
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
    fn codex_forked_worker_progress_survives_its_parents_stop_and_cutoff() {
        use std::fs;
        use std::io::Write;
        use serde_json::json;

        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join(".codex/sessions");
        fs::create_dir_all(&dir).unwrap();
        let now = Utc::now();
        let cutoff = now - chrono::Duration::minutes(5);
        let started = cutoff - chrono::Duration::minutes(2);
        let parent_header = json!({"type":"session_meta","payload":{"id":"parent","source":"cli"}});
        let turn = |kind: &str, id: &str, timestamp| json!({
            "type":"event_msg","timestamp":timestamp,"payload":{"type":kind,"turn_id":id}
        });
        let parent = dir.join("parent.jsonl");
        fs::write(&parent, format!("{parent_header}\n{}\n", turn("task_started", "p", started))).unwrap();
        fs::File::open(parent).unwrap().set_modified(started.into()).unwrap();
        let stop = HookState {
            codex_boundary_at: None, guard_only: false, qoder_turn_stop: false,
            qoder_hard_stop_at: None,
            qoder_failure_at: None,
            tool: "codex".into(), session_id: "parent".into(), turn_id: Some("p".into()),
            active: false, observed_at: cutoff - chrono::Duration::minutes(1),
        };
        let rule = FileRule { glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: 180 };
        for end in ["task_complete", "turn_aborted"] {
            let mut worker = fs::File::create(dir.join("worker.jsonl")).unwrap();
            let child_header = json!({"type":"session_meta","payload":{"id":"worker","forked_from_id":"parent",
                "source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent"}}}}});
            writeln!(worker, "{child_header}\n{parent_header}").unwrap();
            writeln!(worker, "{}", turn("task_started", "w", started)).unwrap();
            worker.set_modified(started.into()).unwrap();
            let mut source = FileSource::new(vec![rule.clone()]);
            let mut tick = || source.evaluate_with_cutoff(now, std::slice::from_ref(&stop), Some(cutoff));
            assert!(!tick().working, "a stale worker cannot protect the chat");

            writeln!(worker, "{}", json!({"type":"response_item","payload":{"type":"function_call_output",
                "call_id":"poll","output":"progress"}})).unwrap();
            worker.set_modified(now.into()).unwrap();
            let report = tick();
            assert!(report.working, "recent output belongs to the worker's own open turn");
            assert_eq!(report.agents, [("Codex".into(), 1)]);
            writeln!(worker, "{}", turn(end, "w", now)).unwrap();
            worker.set_modified(now.into()).unwrap();
            assert!(!tick().working, "the worker's own terminal event retires its progress");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn codex_paginated_fork_counts_only_its_own_turns() {
        use std::fs;
        use std::io::Write;
        use serde_json::json;

        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join(".codex/sessions");
        fs::create_dir_all(&dir).unwrap();
        let mut worker = fs::File::create(dir.join("worker.jsonl")).unwrap();
        let header = json!({"ordinal":0,"type":"session_meta","payload":{"id":"worker","history_mode":"paginated",
            "subagent_history_start_ordinal":3,"source":{"subagent":{"thread_spawn":{"parent_thread_id":"parent"}}}}});
        let parent = json!({"ordinal":1,"type":"session_meta","payload":{"id":"parent","source":"cli"}});
        let start = |ordinal, id| json!({"type":"event_msg","ordinal":ordinal,"payload":{"type":"task_started","turn_id":id}});
        writeln!(worker, "{header}\n{parent}\n{}", start(2, "parent-turn")).unwrap();
        let rule = FileRule { glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: 180 };
        let mut source = FileSource::new(vec![rule]);
        assert!(!source.evaluate(Utc::now()).working, "copied ancestry is not a live child turn");
        writeln!(worker, "{}", start(3, "child-turn")).unwrap();
        assert!(source.evaluate(Utc::now()).working);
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
        let rule = FileRule { glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: 180 };
        let mut source = FileSource::new(vec![rule.clone()]);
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
        let mut cold = FileSource::new(vec![rule]);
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
