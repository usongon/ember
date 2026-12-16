//! A native Bash receipt identifies an output stream and optionally its process.
//! An ordinary foreground Stop does not end that task; retirement does.
use super::{
    cli_tasks::{primary_for, shell_task_id},
    history::{FileView, History, Rule},
    qoder_receipts::sidechain_parent,
    qoder_tree::{QoderTrees, WorkerCheck, owned_qoder_log, qoder_agent_authorized},
    transcript::{Format, TranscriptScan},
};
use crate::hooks::HookState;
use chrono::{DateTime, Utc};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// Old output files get one inventory pass after the output root publishes a
/// complete baseline. Keep unresolved paths separate from live PID tracking:
/// a failed lookup is not proof that a silent job has ended.
#[derive(Default)]
pub(super) struct ColdRecovery {
    inventoried: bool,
    pending: BTreeSet<PathBuf>,
    retry_after: Option<DateTime<Utc>>,
}

impl ColdRecovery {
    fn candidates(
        &mut self,
        sample: &ShellSample<'_, '_, '_>,
        from: Option<SystemTime>,
        revision: Option<u64>,
    ) -> BTreeSet<PathBuf> {
        let files = sample.outputs;
        let mut paths: BTreeSet<_> = files
            .fresh(from, sample.scan.now.into())
            .map(|(p, _, _)| p.clone())
            .collect();
        if !self.inventoried && files.complete() && revision.is_some() {
            // A process from a previous boot cannot still own a silent shell.
            // Qoder creates the native output when it launches the command.
            self.pending.extend(
                files
                    .fresh(boot_time(), sample.scan.now.into())
                    .filter(|(_, _, modified)| from.is_some_and(|start| *modified < start))
                    .map(|(path, _, _)| path.clone()),
            );
            self.inventoried = !self.pending.is_empty()
                || !paths.is_empty()
                || files
                    .older(sample.scan.now.into(), sample.rule.window)
                    .next()
                    .is_some();
        }
        paths.extend(
            sample
                .scan
                .logs
                .quiet_shell_outputs()
                .filter(|path| files.metadata(path).is_some())
                .map(Path::to_owned),
        );
        paths
    }
}

#[cfg(target_os = "macos")]
fn boot_time() -> Option<SystemTime> {
    static BOOT: std::sync::OnceLock<Option<SystemTime>> = std::sync::OnceLock::new();
    *BOOT.get_or_init(|| {
        let mut time = libc::timeval {
            tv_sec: 0,
            tv_usec: 0,
        };
        let mut len = std::mem::size_of_val(&time);
        let rc = unsafe {
            libc::sysctlbyname(
                c"kern.boottime".as_ptr(),
                (&raw mut time).cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || len != std::mem::size_of_val(&time) {
            return None;
        }
        SystemTime::UNIX_EPOCH
            .checked_add(std::time::Duration::from_secs(time.tv_sec.try_into().ok()?))
    })
}

#[cfg(not(target_os = "macos"))]
fn boot_time() -> Option<SystemTime> {
    None
}

pub(super) struct ShellReports {
    pub tasks: Vec<(PathBuf, ShellObservation)>,
    pub uses_receipts: bool,
    pub unreadable: bool,
}

pub(super) struct ShellObservation {
    pub session: String,
    pub owner: PathBuf,
    pub meets_cutoff: bool,
}

pub(super) struct ShellSample<'a, 'view, 'logs> {
    pub known: HashMap<PathBuf, Vec<PathBuf>>,
    pub reverse_failed: bool,
    pub history: &'a History,
    pub rule: &'a Rule,
    pub primary: &'a FileView<'view>,
    pub outputs: &'a FileView<'view>,
    pub events: &'a BTreeMap<(&'a str, &'a str), &'a HookState>,
    pub scan: &'a mut TranscriptScan<'logs>,
    pub trees: &'a mut QoderTrees,
    pub cutoff: Option<DateTime<Utc>>,
}

impl ShellSample<'_, '_, '_> {
    pub fn collect(
        &mut self,
        recovery: &mut ColdRecovery,
        from: Option<SystemTime>,
        revision: Option<u64>,
    ) -> ShellReports {
        let mut paths = recovery.candidates(self, from, revision);
        let complete = self.primary.complete() && self.outputs.complete() && revision.is_some();
        let backoff = recovery
            .retry_after
            .is_some_and(|next| self.scan.now < next);
        let retrying = !recovery.pending.is_empty() && complete && !backoff;
        if retrying {
            paths.extend(recovery.pending.iter().cloned());
        }
        let mut reports = ShellReports {
            tasks: Vec::new(),
            uses_receipts: !paths.is_empty() || !recovery.pending.is_empty(),
            unreadable: backoff && !recovery.pending.is_empty(),
        };
        let mut failed = BTreeSet::new();
        let mut unresolved = BTreeSet::new();
        for path in paths {
            match self.observe(&path) {
                Ok(Some(shell)) => reports.tasks.push((path, shell)),
                Ok(None) => {
                    unresolved.insert(path);
                }
                Err(()) => {
                    failed.insert(path);
                }
            }
        }
        // Do not turn a missing alias into a definitive negative until the
        // worker finishes the reverse index request made during observe().
        if complete && revision == self.history.revision() && !self.reverse_failed {
            if retrying {
                recovery.pending.clear();
            }
        } else {
            recovery.pending.extend(unresolved);
        }
        if !failed.is_empty() {
            recovery.pending.extend(failed);
            reports.unreadable = true;
            if !backoff {
                recovery.retry_after = Some(self.scan.now + chrono::Duration::seconds(2));
            }
        }
        reports
    }

    // Receipt hints may be stale or duplicated. Only a unique current owner counts.
    fn resolve_owner(
        &mut self,
        candidates: Vec<PathBuf>,
        output: &Path,
        task: &str,
    ) -> Result<Option<PathBuf>, ()> {
        let mut owner = None;
        for path in candidates {
            if owner.as_ref() == Some(&path) {
                continue;
            }
            let Some(log) = owned_qoder_log(self.scan, &self.rule.base, self.primary, &path)?
            else {
                continue;
            };
            if !log.owns_output_path(Format::Qoder, task, output) {
                continue;
            }
            if owner.is_some() {
                return Ok(None);
            }
            owner = Some(path);
        }
        Ok(owner)
    }

    fn owner(&mut self, path: &Path, task: &str) -> Result<Option<PathBuf>, ()> {
        let mut candidates = self.known.remove(path).unwrap_or_default();
        candidates.extend(primary_for(self.rule, path).map(|(p, _)| p));
        if let Some(owner) = self.resolve_owner(candidates, path, task)? {
            return Ok(Some(owner));
        }
        if self.reverse_failed {
            return Err(());
        }
        let hints = self
            .history
            .qoder_owners(self.rule, self.primary.cached, path)
            .inspect_err(|_| {
                self.reverse_failed = true;
            })?;
        self.resolve_owner(hints, path, task)
    }

    pub fn observe(&mut self, path: &Path) -> Result<Option<ShellObservation>, ()> {
        let Some(task) = path
            .file_stem()
            .and_then(|s| s.to_str())
            .filter(|s| shell_task_id(s))
        else {
            return Ok(None);
        };
        let Some(meta) = self.outputs.metadata(path) else {
            return Ok(None);
        };
        let Some(owner) = self.owner(path, task)? else {
            return Ok(None);
        };
        let base = &self.rule.base;
        let Some(log) = owned_qoder_log(self.scan, base, self.primary, &owner)? else {
            return Ok(None);
        };
        let Some(session) = log.id().map(str::to_owned) else {
            return Ok(None);
        };
        let event = self.events.get(&("Qoder", &session)).copied();
        if let Some(parent) = sidechain_parent(base, &owner) {
            let launch = log.qoder_launch_at(task);
            let Some(main) = owned_qoder_log(self.scan, base, self.primary, &parent)? else {
                return Ok(None);
            };
            // Older versions have no Agent dispatch receipt. Preserve their
            // exact-path Bash ownership only within the current open foreground.
            let legacy = main.id() == Some(session.as_str())
                && !main.qoder_recorded_dispatch()
                && main.allows_qoder_child(launch)
                && event.is_none_or(|e| {
                    (e.active || main.supersedes(e))
                        && main
                            .qoder_fence(e)
                            .is_none_or(|fence| main.qoder_turn_after(fence))
                });
            if !legacy
                && !qoder_agent_authorized(
                    self.trees,
                    self.scan,
                    base,
                    self.primary,
                    &owner,
                    WorkerCheck::Progress(event),
                )?
            {
                return Ok(None);
            }
        } else if let Some(fence) = event.and_then(|e| log.qoder_fence(e))
            && !log.qoder_shell_after(task, fence)
        {
            return Ok(None);
        }

        let Some(log) = self.scan.logs.cached(&owner) else {
            return Ok(None);
        };
        let Some(shell) = log.qoder_shell(task) else {
            return Ok(None);
        };
        let modified: DateTime<Utc> = meta.modified().map_err(|_| ())?.into();
        let now = self.scan.now;
        let age = now.signed_duration_since(modified);
        let in_window = age.to_std().is_ok_and(|age| age <= self.rule.window)
            || (age < chrono::Duration::zero() && age >= -chrono::Duration::microseconds(1));
        let progress = self.cutoff.is_none_or(|cutoff| modified >= cutoff);
        let hook_heartbeat =
            event.is_some_and(|e| e.active && self.cutoff.is_some_and(|c| e.observed_at < c));
        let writing = meta.len() > 0
            && modified <= now + chrono::Duration::microseconds(1)
            && (in_window || (hook_heartbeat && progress));
        let meets_cutoff = if writing && progress {
            true
        } else if let Some(process) = &shell.process
            && process.running(now)
        {
            // Process existence is not new progress on battery. Writing
            // nonempty output or moving into background starts the window.
            let last = shell
                .backgrounded
                .into_iter()
                .chain((meta.len() > 0 && modified <= now).then_some(modified))
                .max();
            self.cutoff.is_none_or(|c| last.is_some_and(|t| t >= c))
        } else if writing {
            false
        } else {
            return Ok(None);
        };
        Ok(Some(ShellObservation {
            session,
            owner,
            meets_cutoff,
        }))
    }
}
