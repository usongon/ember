//! Resolve a Qoder worker through native dispatch receipts in the same project
//! and session. Cache indirect edges for one evaluation of one configured rule.
use super::history::{FileIndex, FileView, Rule, WorkingFiles};
use super::qoder_receipts::{sidechain_parent, valid_agent_id};
use super::transcript::{Format, Transcripts};
use crate::hooks::HookState;
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct QoderTrees(HashMap<(PathBuf, Option<DateTime<Utc>>), HashSet<String>>);

pub(super) fn worker_agent(path: &Path) -> Option<&str> {
    if path.extension()? != "jsonl" {
        return None;
    }
    path.file_stem()?
        .to_str()?
        .strip_prefix("agent-")
        .filter(|id| valid_agent_id(id))
}

pub(super) enum WorkerCheck<'a> {
    Progress(Option<&'a HookState>),
    // An unscoped API failure pauses progress, but is not proof that this
    // previously confirmed, asynchronous child also ended.
    GraceAfterFailure(&'a HookState),
}

pub(super) fn qoder_agent_authorized(
    trees: &mut QoderTrees,
    transcripts: &mut Transcripts,
    base: &Path,
    files: &FileView<'_>,
    child: &Path,
    check: WorkerCheck,
    now: DateTime<Utc>,
    recent: &mut HashSet<PathBuf>,
) -> Result<bool, ()> {
    let Some(agent) = worker_agent(child) else {
        return Ok(false);
    };
    let Some(parent) = sidechain_parent(base, child) else {
        return Ok(false);
    };
    let Some(session) = parent.file_stem().and_then(|stem| stem.to_str()) else {
        return Ok(false);
    };
    let Some(worker) = owned_qoder_log(transcripts, base, files, child, now, recent)? else {
        return Ok(false);
    };
    if worker.id() != Some(session) {
        return Ok(false);
    }
    let started = worker.qoder_child_started_at();
    let work = worker.qoder_assistant_work();
    let Some(main) = owned_qoder_log(transcripts, base, files, &parent, now, recent)? else {
        return Ok(false);
    };
    if main.id() != Some(session) {
        return Ok(false);
    }
    let (fence, foreground) = match check {
        WorkerCheck::Progress(event) => (
            event.and_then(|hook| main.qoder_worker_fence(hook, work)),
            event.is_none_or(|hook| hook.active || main.supersedes(hook)),
        ),
        WorkerCheck::GraceAfterFailure(event) => (event.last_qoder_hard_stop(), false),
    };
    if main.owns_qoder_agent(agent, fence)
        || (foreground && main.qoder_waits_for_agent(started, fence))
    {
        return Ok(true);
    }
    let tree = (parent.clone(), fence);
    if let Some(agents) = trees.0.get(&tree) {
        return Ok(agents.contains(agent));
    }

    // Most workers have direct receipts. Only traverse delegated agents when
    // evaluating an indirect worker, following each reachable launch at most once.
    let mut pending: Vec<_> = main.qoder_agents(fence).map(str::to_owned).collect();
    let mut reachable = HashSet::new();
    let workers = child.parent().ok_or(())?;
    while let Some(id) = pending.pop() {
        if !reachable.insert(id.clone()) {
            continue;
        }
        let path = workers.join(format!("agent-{id}.jsonl"));
        if files.metadata(&path).is_none() {
            continue;
        }
        let Some(worker) = current_qoder_log(transcripts, base, &path, now)? else {
            continue;
        };
        if worker.id() != Some(session) {
            continue;
        }
        recent.insert(path);
        pending.extend(worker.qoder_agents(fence).map(str::to_owned));
    }
    let owned = reachable.contains(agent);
    trees.0.insert(tree, reachable);
    Ok(owned)
}

// The ordinary Stop concerns only the foreground. To skip grace we also need
// to know that every background source which previously held this session ended.
pub(super) fn has_unfinished_work(
    event: &HookState,
    previous: &WorkingFiles,
    rules: &[Rule],
    views: &[FileView<'_>],
    trees: &mut [QoderTrees],
    transcripts: &mut Transcripts,
    now: DateTime<Utc>,
    recent: &mut HashSet<PathBuf>,
) -> Result<bool, ()> {
    for ((rule_index, path), owner) in previous {
        let i = rules[*rule_index].output_for.unwrap_or(*rule_index);
        let Some(base) = rules[i].qoder_projects() else {
            continue;
        };
        let log_path = owner.as_ref().unwrap_or(path);
        let root = sidechain_parent(base, log_path);
        let primary = root.as_ref().unwrap_or(log_path);
        if primary.file_stem().and_then(|stem| stem.to_str()) != Some(&event.session_id) {
            continue;
        }
        let worker = root.is_some();
        if let Some(log) = owned_qoder_log(transcripts, base, &views[i], log_path, now, recent)? {
            let pending = if owner.is_some() {
                path.file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|task| {
                        log.owns_output_path(Format::Qoder, task, path)
                            && (worker
                                || log
                                    .qoder_fence(event)
                                    .is_none_or(|fence| log.qoder_shell_after(task, fence)))
                    })
            } else {
                worker && log.qoder_child_progress().is_some()
            };
            if !pending {
                continue;
            }
            if !worker
                || qoder_agent_authorized(
                    &mut trees[i],
                    transcripts,
                    base,
                    &views[i],
                    log_path,
                    if event.qoder_failure_at == Some(event.observed_at) {
                        WorkerCheck::GraceAfterFailure(event)
                    } else {
                        WorkerCheck::Progress(Some(event))
                    },
                    now,
                    recent,
                )?
            {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// An expired stop can be deleted as soon as this check returns false. Read
// current metadata for this session's indexed paths before making that decision.
pub(super) fn qoder_pending_stop(
    transcripts: &mut Transcripts,
    rule: &Rule,
    files: &FileIndex,
    stop: &HookState,
    now: DateTime<Utc>,
) -> Result<bool, ()> {
    let Some(base) = rule.qoder_projects() else {
        return Ok(false);
    };
    let mut parents = BTreeSet::new();
    let mut workers = Vec::new();
    for path in files
        .session_files(&stop.session_id)
        .filter(|p| p.extension().is_some_and(|ext| ext == "jsonl"))
    {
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
        let Some(log) = current_qoder_log(transcripts, base, &parent, now)? else {
            continue;
        };
        if log.id() != Some(stop.session_id.as_str()) {
            continue;
        }
        if log
            .qoder_fence(stop)
            .is_some_and(|t| log.has_guarded_qoder_agents(t))
        {
            return Ok(true);
        }
        if !log.supersedes(stop)
            && (log.has_current_tasks()
                || log.has_qoder_agents()
                || log.qoder_waits_for_agent(Some(now), None))
        {
            return Ok(true);
        }
    }
    for (path, parent) in workers {
        let Some(log) = current_qoder_log(transcripts, base, path, now)? else {
            continue;
        };
        if log.id() != Some(stop.session_id.as_str()) || !log.has_current_tasks() {
            continue;
        }
        let launches: Vec<_> = log
            .qoder_outputs()
            .map(|(_, task)| log.qoder_launch_at(task))
            .collect();
        let Some(main) = current_qoder_log(transcripts, base, &parent, now)? else {
            continue;
        };
        if main.id() == Some(stop.session_id.as_str())
            && !main.supersedes(stop)
            && launches
                .into_iter()
                .any(|launch| main.allows_qoder_child(launch))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn current_qoder_log<'a>(
    transcripts: &'a mut Transcripts,
    base: &Path,
    path: &Path,
    now: DateTime<Utc>,
) -> Result<Option<&'a super::transcript::Transcript>, ()> {
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(()),
    };
    if !super::qoder_receipts::owned_primary(base, path, &meta).map_err(|_| ())? {
        return Ok(None);
    }
    transcripts
        .inspect(Format::Qoder, path, &meta, now)
        .map(Some)
        .ok_or(())
}

// A project named "subagents" may itself contain a primary transcript.
pub(super) fn qoder_worker_path(projects: &Path, path: &Path) -> bool {
    path.parent()
        .and_then(|p| p.strip_prefix(projects).ok())
        .is_some_and(|rel| {
            rel.components()
                .skip(1)
                .any(|c| c.as_os_str() == "subagents")
        })
}

pub(super) fn owned_qoder_log<'a>(
    transcripts: &'a mut Transcripts,
    base: &Path,
    files: &FileView<'_>,
    path: &Path,
    now: DateTime<Utc>,
    recent: &mut HashSet<PathBuf>,
) -> Result<Option<&'a super::transcript::Transcript>, ()> {
    let Some(meta) = files.metadata(path) else {
        return Ok(None);
    };
    if !super::qoder_receipts::owned_primary(base, path, meta).map_err(|_| ())? {
        return Ok(None);
    }
    recent.insert(path.to_owned());
    transcripts
        .inspect(Format::Qoder, path, meta, now)
        .map(Some)
        .ok_or(())
}

// A paused foreground requires an exact async receipt. While the foreground
// is still waiting for an Agent call, its worker can also supply progress.
pub(super) fn qoder_agent_progress(
    trees: &mut QoderTrees,
    transcripts: &mut Transcripts,
    base: &Path,
    files: &FileView<'_>,
    child: &Path,
    events: &BTreeMap<(&str, &str), &HookState>,
    now: DateTime<Utc>,
    recent: &mut HashSet<PathBuf>,
) -> Result<Option<(String, DateTime<Utc>)>, ()> {
    if child.extension().is_none_or(|ext| ext != "jsonl") {
        return Ok(None);
    }
    let Some(parent) = super::qoder_receipts::sidechain_parent(base, child) else {
        return Ok(None);
    };
    let Some(session) = parent.file_stem().and_then(|s| s.to_str()) else {
        return Ok(None);
    };
    let event = events.get(&("Qoder", session)).copied();
    if !qoder_agent_authorized(
        trees,
        transcripts,
        base,
        files,
        child,
        WorkerCheck::Progress(event),
        now,
        recent,
    )? {
        return Ok(None);
    }
    let progress = transcripts
        .cached(child)
        .and_then(|log| log.qoder_child_progress());
    Ok(progress.map(|at| (session.to_owned(), at)))
}
