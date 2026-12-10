//! 从会话日志和工具事件判断任务状态。按会话合并两种信号，再按主对话计数。
use crate::config::FileRule;
use crate::evidence::{EvidenceSource, SourceReport};
use crate::hooks::HookState;
use super::history::{FileIndex, FileView, History, Rule, WorkingFiles};
use super::transcript::{Format, Transcripts};
use chrono::{DateTime, Utc};
use ember_proto::Reason;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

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
    if let Some(rest) = p.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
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
        Self { history, evaluated_revision: None, unreadable_revision: None, transcripts: Transcripts::default(), cached_agents: vec![], previous_sessions: BTreeSet::new(), working_files: WorkingFiles::new(), unpublished_files: BTreeSet::new(), superseded: BTreeMap::new(), cutoff_excluded: false, had_events: false, last_count_at: None }
    }

    pub fn cutoff_excluded_active(&self) -> bool { self.cutoff_excluded }

    /// Keep an expired Stop only while the configured transcript can still
    /// attribute output to that stopped turn. Lookup is by session identity.
    pub fn pending_background_stop(&mut self, now: DateTime<Utc>, stop: &HookState) -> bool {
        let format = match stop.tool.as_str() {
            "antigravity" => Format::Antigravity,
            "qoder" => Format::Qoder,
            _ => return false,
        };
        if stop.active { return false; }
        let index = self.history.read();
        let mut configured = false;
        for (primary, rule) in self.history.rules.iter().enumerate() {
            if rule.format != Some(format)
                || !(rule.lookup_sessions || super::background::is_antigravity_primary(rule)) { continue; }
            configured = true;
            if let Some(files) = index.get(primary) {
                if !files.complete { return true; }
                if format == Format::Qoder {
                    if qoder_pending_stop(&mut self.transcripts, rule, files, stop, now).unwrap_or(true) { return true; }
                } else {
                    let path = rule.base.join(&stop.session_id).join(".system_generated/logs/transcript.jsonl");
                    if let Some(meta) = files.metadata(&path) {
                        let Some(log) = self.transcripts.inspect(format, &path, meta, now) else { return true };
                        if log.id() == Some(stop.session_id.as_str()) && log.has_current_tasks() && !log.supersedes(stop) {
                            return true;
                        }
                    }
                }
            } else {
                return true; // Initial baseline is still being built.
            }
        }
        configured && self.history.revision().is_none()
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

// An expired stop can be deleted as soon as this check returns false. Read
// current metadata for this session's indexed paths before making that decision.
fn qoder_pending_stop(
    transcripts: &mut Transcripts, rule: &Rule, files: &FileIndex, stop: &HookState, now: DateTime<Utc>,
) -> Result<bool, ()> {
    let Some(base) = rule.qoder_projects() else { return Ok(false) };
    let mut parents = BTreeSet::new();
    let mut workers = Vec::new();
    for path in files.session_files(&stop.session_id).filter(|p| p.extension().is_some_and(|ext| ext == "jsonl")) {
        if let Some(parent) = super::qoder_receipts::sidechain_parent(base, path) {
            if rule.matches(&parent) {
                parents.insert(parent.clone());
                workers.push((path, parent));
            }
        } else if path.file_stem() == Some(stop.session_id.as_ref()) {
            parents.insert(path.clone());
        }
    }
    for parent in parents {
        let Some(log) = current_qoder_log(transcripts, base, &parent, now)? else { continue };
        if log.id() != Some(stop.session_id.as_str()) { continue; }
        if stop.last_qoder_hard_stop().is_some_and(|t| log.has_guarded_qoder_agents(t)) { return Ok(true); }
        if !log.supersedes(stop) && (log.has_current_tasks() || log.has_qoder_agents()
            || log.qoder_waits_for_agent(Some(now), None)) { return Ok(true); }
    }
    for (path, parent) in workers {
        let Some(log) = current_qoder_log(transcripts, base, path, now)? else { continue };
        if log.id() != Some(stop.session_id.as_str()) || !log.has_current_tasks() { continue; }
        let launches: Vec<_> = log.qoder_outputs().map(|(_, task)| log.qoder_launch_at(task)).collect();
        let Some(main) = current_qoder_log(transcripts, base, &parent, now)? else { continue };
        if main.id() == Some(stop.session_id.as_str()) && !main.supersedes(stop)
            && launches.into_iter().any(|launch| main.allows_qoder_child(launch)) { return Ok(true); }
    }
    Ok(false)
}

fn current_qoder_log<'a>(transcripts: &'a mut Transcripts, base: &Path, path: &Path, now: DateTime<Utc>)
    -> Result<Option<&'a super::transcript::Transcript>, ()>
{
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    if !super::qoder_receipts::owned_primary(base, path, &meta).map_err(|_| ())? { return Ok(None); }
    transcripts.inspect(Format::Qoder, path, &meta, now).map(Some).ok_or(())
}

// A project named "subagents" may itself contain a primary transcript.
fn qoder_worker_path(projects: &Path, path: &Path) -> bool {
    path.parent().and_then(|p| p.strip_prefix(projects).ok())
        .is_some_and(|rel| rel.components().skip(1).any(|c| c.as_os_str() == "subagents"))
}

fn owned_qoder_log<'a>(
    transcripts: &'a mut Transcripts, base: &Path, files: &FileView<'_>, path: &Path,
    now: DateTime<Utc>, recent: &mut HashSet<PathBuf>,
) -> Result<Option<&'a super::transcript::Transcript>, ()> {
    let Some(meta) = files.metadata(path) else { return Ok(None) };
    if !super::qoder_receipts::owned_primary(base, path, meta).map_err(|_| ())? { return Ok(None); }
    recent.insert(path.to_owned());
    transcripts.inspect(Format::Qoder, path, meta, now).map(Some).ok_or(())
}

// A paused foreground requires an exact async receipt. While the foreground
// is still waiting for an Agent call, its worker can also supply progress.
fn qoder_agent_progress(
    transcripts: &mut Transcripts, base: &Path, files: &FileView<'_>, child: &Path,
    events: &BTreeMap<(&str, &str), &HookState>, now: DateTime<Utc>, recent: &mut HashSet<PathBuf>,
) -> Result<Option<(String, DateTime<Utc>)>, ()> {
    if child.extension().is_none_or(|ext| ext != "jsonl") { return Ok(None); }
    let Some(parent) = super::qoder_receipts::sidechain_parent(base, child) else { return Ok(None) };
    let Some(session) = parent.file_stem().and_then(|s| s.to_str()) else { return Ok(None) };
    let Some(agent) = child.file_stem().and_then(|s| s.to_str()).and_then(|s| s.strip_prefix("agent-"))
        .filter(|id| super::qoder_receipts::valid_agent_id(id)) else { return Ok(None) };
    let Some(worker) = owned_qoder_log(transcripts, base, files, child, now, recent)? else { return Ok(None) };
    if worker.id() != Some(session) { return Ok(None); }
    let Some(progress) = worker.qoder_child_progress() else { return Ok(None) };
    let started = worker.qoder_child_started_at();
    let Some(main) = owned_qoder_log(transcripts, base, files, &parent, now, recent)? else { return Ok(None) };
    if main.id() != Some(session) { return Ok(None); }
    let event = events.get(&("Qoder", session)).copied();
    let fence = event.and_then(HookState::last_qoder_hard_stop);
    let pending = main.owns_qoder_agent(agent, fence)
        || (event.is_none_or(|hook| hook.active || main.supersedes(hook)) && main.qoder_waits_for_agent(started, fence));
    Ok(pending.then(|| (session.to_owned(), progress)))
}

impl EvidenceSource for FileSource {
    fn evaluate(&mut self, now: DateTime<Utc>) -> SourceReport {
        self.evaluate_with_events(now, &[])
    }
}

impl FileSource {
    pub fn evaluate_with_events(&mut self, now: DateTime<Utc>, events: &[HookState]) -> SourceReport {
        self.evaluate_with_cutoff(now, events, None)
    }

    pub fn evaluate_with_cutoff(&mut self, now: DateTime<Utc>, events: &[HookState], progress_since: Option<DateTime<Utc>>) -> SourceReport {
        self.evaluate_sample(now, events, progress_since, || now)
    }

    /// Preserve the tick's TTL/cutoff while admitting real writes that arrived
    /// during the daemon's power, process and file metadata reads.
    pub fn evaluate_live_with_cutoff(&mut self, now: DateTime<Utc>, events: &[HookState], progress_since: Option<DateTime<Utc>>) -> SourceReport {
        self.evaluate_sample(now, events, progress_since, Utc::now)
    }

    fn evaluate_sample(&mut self, now: DateTime<Utc>, events: &[HookState], progress_since: Option<DateTime<Utc>>,
                       sample_end: impl FnOnce() -> DateTime<Utc>) -> SourceReport {
        // Resolve evidence per conversation before counting chats or deciding to release sleep.
        let mut event_by_session = BTreeMap::new();
        for event in events {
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
        let now_sys: SystemTime = now.into();
        let stale_hook_labels: BTreeSet<_> = event_by_session.iter().filter_map(|(&(label, _), event)| {
            (event.active && progress_since.is_some_and(|since| event.observed_at < since)).then_some(label)
        }).collect();
        let need_count = progress_since.is_some() || !event_by_session.is_empty() || self.had_events || self.cached_agents.is_empty() || self.last_count_at
            .map(|t| (now - t).num_seconds() >= COUNT_INTERVAL_SECS).unwrap_or(true);
        self.had_events = !event_by_session.is_empty();
        let mut sessions = BTreeSet::new();
        let mut recent = HashSet::new();
        let mut renewed_hooks = BTreeSet::new();
        let mut reasons = vec![];
        let mut working = false;
        let cached = self.history.read();
        let index = self.history.for_evaluation(&cached, &self.working_files, &mut self.unpublished_files,
            now_sys, progress_since.map(Into::into));
        let observed_at = sample_end();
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
            let window = hook_window.map_or(rule.window, |w| w.max(rule.window));
            for (evidence, evidence_meta, mtime) in files.fresh(now_sys.checked_sub(window), observed_at.into()) {
                let (f, meta, output_task) = if let Some(i) = indexed_rule.output_for {
                    if evidence_meta.len() == 0 { continue; }
                    let direct = super::background::primary_for(rule, evidence);
                    let (primary, task) = if rule.format == Some(Format::Qoder) {
                        let Some(task) = evidence.file_stem().and_then(|id| id.to_str())
                            .filter(|id| super::cli_tasks::shell_task_id(id)) else { continue };
                        fresh_qoder_output = true;
                        let mut candidates = self.transcripts.known_qoder_owners(evidence);
                        candidates.extend(direct.map(|(p, _)| p));
                        let mut resolve = |paths| self.transcripts.qoder_owner(paths, &rule.base, &index[i], evidence, task, observed_at, &mut recent);
                        let owner = resolve(candidates).and_then(|owner| match owner {
                            Some(path) => Ok(Some(path)),
                            None => resolve(self.history.qoder_owners(rule, index[i].cached, evidence)?),
                        });
                        match owner {
                            Ok(Some(path)) => (path, task),
                            Ok(None) => continue,
                            Err(()) => {
                                self.evaluated_revision = None;
                                self.unreadable_revision = revision;
                                continue;
                            }
                        }
                    } else {
                        let Some(owner) = direct else { continue };
                        owner
                    };
                    let Some((f, meta)) = index[i].entry(&primary) else { continue };
                    (f, meta, Some(task))
                } else {
                    (evidence, evidence_meta, None)
                };
                let mut has_progress = progress_since.is_none_or(|cutoff| mtime >= SystemTime::from(cutoff));
                let name = agent_label(&f.display().to_string()).to_string();
                let worker_root = qoder_projects.filter(|base| qoder_worker_path(base, f));
                let mut session_id = None;
                if let Some(base) = worker_root {
                    match qoder_agent_progress(&mut self.transcripts, base, files, f, &event_by_session, observed_at, &mut recent) {
                        Ok(Some((id, at))) => {
                            if at > observed_at || now_sys.duration_since(at.into()).is_ok_and(|age| age > rule.window) { continue; }
                            has_progress &= progress_since.is_none_or(|cutoff| at >= cutoff);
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
                let output_parent = (output_task.is_some() && rule.format == Some(Format::Qoder))
                    .then(|| super::qoder_receipts::sidechain_parent(&rule.base, f)).flatten();
                let parent_restart = output_parent.as_deref().and_then(|parent| {
                    let id = parent.file_stem()?.to_str()?;
                    let hook = event_by_session.get(&("Qoder", id))?;
                    Some(!hook.active && self.transcripts.parent_supersedes(parent, hook))
                }).unwrap_or(false);
                let mut parsed = None;
                if worker_root.is_none() && let Some(format) = rule.format.filter(|_| f.extension().is_some_and(|ext| ext == "jsonl")) {
                    if need_count { recent.insert(f.clone()); }
                    let Some(log) = self.transcripts.inspect(format, f, meta, observed_at) else {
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
                let mut remember_file = || {
                    working_files.insert((rule_index, evidence.clone()), output_task.map(|_| f.clone()));
                };
                if worker_root.is_none() && let Some(event) = event_by_session.get(&(key.0.as_str(), key.1.as_str())) {
                    if let Some(log) = parsed {
                        if parent_restart || (output_parent.is_none() && log.supersedes(event)) { self.superseded.insert(key.clone(), event.observed_at); }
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
                if (!output_progress && parsed.is_some_and(|log| !log.active()))
                    || now_sys.duration_since(mtime).is_ok_and(|age| age > rule.window) { continue; }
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
            } else { ended.insert(key); }
        }
        let explicit_end = !working && !self.previous_sessions.is_empty() && self.previous_sessions.is_subset(&ended);
        if need_count {
            let active_ids = |tool: &'static str| {
                sessions.iter().filter_map(move |(name, id)| (name == tool).then_some(id.as_str()))
            };
            self.transcripts.retain(&recent, now, |path, id| {
                if event_by_session.contains_key(&(agent_label(&path.to_string_lossy()), id)) {
                    index.iter().find_map(|files| files.metadata(path))
                } else { None }
            });
            let parents = |format, tool| {
                let stale = self.history.rules.iter().zip(index.iter())
                    .filter(move |(rule, _)| rule.output_for.is_none() && rule.format == Some(format))
                    .flat_map(|(rule, files)| files.older(now_sys, rule.window));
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
        let mut hook = HookState { qoder_turn_stop: false, qoder_hard_stop_at: None, tool: "qoder".into(), session_id: "a".into(), active: true, turn_id: None, observed_at: old };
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
            let hook = HookState { qoder_turn_stop: false, qoder_hard_stop_at: None, tool: "antigravity".into(), session_id: "chat".into(), active: true,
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
            qoder_turn_stop: false,
            qoder_hard_stop_at: None,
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
            qoder_turn_stop: false,
            qoder_hard_stop_at: None,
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
            qoder_turn_stop: false,
            qoder_hard_stop_at: None,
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
            qoder_turn_stop: false,
            qoder_hard_stop_at: None,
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
            qoder_turn_stop: false,
            qoder_hard_stop_at: None,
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
