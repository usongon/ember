//! Background discovery of transcript paths. The engine only consults cached
//! metadata in the freshness window. Directory enumeration never holds the index lock.
use super::file::{expand_home, glob_match, static_prefix, walk_files};
use super::transcript::Format;
use crate::config::FileRule;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Metadata};
use std::io;
use std::ops::Bound::{Excluded, Included, Unbounded};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, RwLock, RwLockReadGuard};
use std::time::{Duration, Instant, SystemTime};

#[derive(Clone)]
pub(super) struct Rule {
    pub base: PathBuf,
    pub(super) pattern: String,
    pub window: Duration,
    pub format: Option<Format>,
    // A task-output match only renews evidence from this primary rule.
    pub output_for: Option<usize>,
    pub lookup_sessions: bool,
    receipts: Option<Arc<super::qoder_receipts::Receipts>>,
}

struct SubtreeUpdate {
    path: PathBuf,
    files: Vec<(PathBuf, Metadata)>,
    complete: bool,
}

impl Rule {
    pub fn new(rule: &FileRule) -> Self {
        let full = expand_home(&rule.glob);
        let base = static_prefix(&full);
        let pattern = full
            .strip_prefix(&base)
            .unwrap_or(&full)
            .to_string_lossy()
            .into_owned();
        let base = if base.as_os_str().is_empty() {
            PathBuf::from(".")
        } else {
            base
        };
        let format = Format::for_directory(&base);
        Self {
            base,
            pattern,
            window: Duration::from_secs(rule.freshness_window_secs),
            format,
            output_for: None,
            lookup_sessions: false,
            receipts: None,
        }
    }

    pub fn scan(&self) -> FileIndex {
        let mut index = FileIndex::default();
        if self.lookup_sessions { index.by_session = Some(BTreeMap::new()); }
        if self.output_for.is_some() {
            match self.allowed_directory(&self.base) {
                Ok(true) => {}
                result => {
                    index.complete = result.is_ok();
                    return index;
                }
            }
        }
        let (files, complete) = self.subtree(&self.base, &self.pattern);
        index.complete = complete;
        if let Some(receipts) = &self.receipts {
            index.complete &= receipts.update(&self.base, &self.base, files.iter().map(|(p, m)| (p, m)));
        }
        index.insert(files);
        index
    }

    // A primary's explicitly configured root may be a symlink. Below it,
    // direct path probes must observe the same no-symlink boundary as a walk.
    // Temporary output additionally requires our uid from its trusted boundary.
    fn allowed_directory(&self, directory: &Path) -> io::Result<bool> {
        let output = self.output_for.is_some();
        let boundary = if output && super::transcript::antigravity_brain(&self.base) {
            self.base.ancestors().nth(2).unwrap_or(&self.base)
        } else {
            &self.base
        };
        let parents: Vec<_> = directory.ancestors()
            .take_while(|p| p.starts_with(boundary) && (output || *p != boundary)).collect();
        for parent in parents.into_iter().rev() {
            match fs::symlink_metadata(parent) {
                Ok(meta) if meta.is_dir() && self.allowed_owner(&meta) => {}
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    fn allowed_owner(&self, meta: &Metadata) -> bool {
        self.output_for.is_none() || meta.uid() == unsafe { libc::getuid() }
    }

    fn file_metadata(&self, path: &Path) -> io::Result<Option<Metadata>> {
        match fs::symlink_metadata(path) {
            Ok(meta) => Ok((meta.is_file() && self.allowed_owner(&meta)).then_some(meta)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    fn subtree(&self, dir: &Path, pattern: &str) -> (Vec<(PathBuf, Metadata)>, bool) {
        let mut files = vec![];
        let mut complete = walk_files(dir, pattern, &mut files);
        let entries = files
            .into_iter()
            .filter(|p| self.matches(p))
            .filter_map(|p| {
                if self.output_for.is_some() {
                    match self.allowed_directory(p.parent()?) {
                        Ok(true) => {}
                        Ok(false) => return None,
                        Err(_) => { complete = false; return None; }
                    }
                }
                match self.file_metadata(&p) {
                    Ok(meta) => meta.map(|m| (p, m)),
                    Err(_) => {
                        complete = false;
                        None
                    }
                }
            })
            .collect();
        (entries, complete)
    }

    pub(super) fn qoder_projects(&self) -> Option<&Path> {
        self.base.ancestors().find(|p| p.ends_with(".qoder/projects"))
    }

    pub(super) fn matches(&self, path: &Path) -> bool {
        path.strip_prefix(&self.base)
            .is_ok_and(|rel| glob_match(&self.pattern, &rel.to_string_lossy()))
    }

    // Glob suffix which can match below a changed directory. Preserve fixed
    // Antigravity subdirectories so a scratch project is never traversed.
    fn pattern_below<'a>(&'a self, rel: &Path) -> Option<&'a str> {
        let mut remaining = self.pattern.as_str();
        for part in rel.components() {
            let (name, tail) = remaining.split_once('/').unwrap_or((remaining, ""));
            if name.contains("**") {
                return Some("**");
            }
            if !glob_match(name, &part.as_os_str().to_string_lossy()) {
                return None;
            }
            remaining = tail;
        }
        (!remaining.is_empty()).then_some(remaining)
    }

    fn changed(&self, rel: &Path, directory: bool) -> Option<SubtreeUpdate> {
        let path = self.base.join(rel);
        if !directory && !self.matches(&path) {
            return None;
        }
        let suffix = self.pattern_below(rel);
        if directory && suffix.is_none() && !self.matches(&path) {
            return None;
        }
        let parent = path.parent().filter(|p| p.starts_with(&self.base)).unwrap_or(&self.base);
        match self.allowed_directory(parent) {
            Ok(true) => {}
            result => return Some(self.update(path, vec![], result.is_ok())),
        }
        let (files, complete) = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && self.allowed_owner(&meta) && self.matches(&path) => (vec![(path.clone(), meta)], true),
            Ok(meta) if meta.is_dir() && self.allowed_owner(&meta) => suffix
                .map(|s| self.subtree(&path, s))
                .unwrap_or((vec![], true)),
            Err(e) => (vec![], e.kind() == std::io::ErrorKind::NotFound),
            _ => (vec![], true),
        };
        Some(self.update(path, files, complete))
    }

    fn update(&self, path: PathBuf, files: Vec<(PathBuf, Metadata)>, mut complete: bool) -> SubtreeUpdate {
        if let Some(receipts) = &self.receipts {
            complete &= receipts.update(&self.base, &path, files.iter().map(|(p, m)| (p, m)));
        }
        SubtreeUpdate { path, files, complete }
    }
}

#[derive(Default)]
pub(super) struct FileIndex {
    pub complete: bool,
    by_path: BTreeMap<PathBuf, Metadata>,
    by_time: BTreeMap<SystemTime, BTreeSet<PathBuf>>,
    // Qoder hooks identify a session but omit its project. Index the basename
    // for the configured Qoder primary only, including duplicate identities.
    by_session: Option<BTreeMap<std::ffi::OsString, BTreeSet<PathBuf>>>,
}

impl FileIndex {
    fn qoder_session(path: &Path) -> Option<&std::ffi::OsStr> {
        let dir = path.parent()?;
        if dir.file_name().is_some_and(|d| d == "subagents")
            && path.file_name()?.to_str()?.starts_with("agent-") {
            dir.parent()?.file_name()
        } else { path.file_stem() }
    }

    fn insert(&mut self, entries: Vec<(PathBuf, Metadata)>) {
        for (path, meta) in entries {
            if let Ok(time) = meta.modified() {
                self.by_time.entry(time).or_default().insert(path.clone());
                if let (Some(sessions), Some(id)) = (&mut self.by_session, Self::qoder_session(&path)) {
                    sessions.entry(id.to_owned()).or_default().insert(path.clone());
                }
                self.by_path.insert(path, meta);
            } else {
                self.complete = false;
            }
        }
    }

    fn has_version(&self, path: &Path, meta: &Metadata) -> bool {
        self.by_path.get(path).is_some_and(|old| same_version(old, meta))
    }

    fn same_as(&self, other: &Self) -> bool {
        self.complete == other.complete
            && self.by_path.len() == other.by_path.len()
            && other.by_path.iter().all(|(p, m)| self.has_version(p, m))
    }

    fn replace(&mut self, path: &Path, entries: Vec<(PathBuf, Metadata)>) -> bool {
        let old: Vec<_> = self
            .by_path
            .range(path.to_owned()..)
            .take_while(|(p, _)| p.starts_with(path))
            .map(|(p, _)| p.clone())
            .collect();
        if old.len() == entries.len() && entries.iter().all(|(p, m)| self.has_version(p, m)) {
            return false;
        }
        for path in old {
            if let (Some(sessions), Some(id)) = (&mut self.by_session, Self::qoder_session(&path))
                && let Some(paths) = sessions.get_mut(id)
            {
                paths.remove(&path);
                if paths.is_empty() { sessions.remove(id); }
            }
            let time = self.by_path.remove(&path).unwrap().modified().unwrap();
            let group = self.by_time.get_mut(&time).unwrap();
            group.remove(&path);
            if group.is_empty() {
                self.by_time.remove(&time);
            }
        }
        self.insert(entries);
        true
    }

    fn apply(&mut self, update: SubtreeUpdate) -> bool {
        let changed = self.replace(&update.path, update.files) || (self.complete && !update.complete);
        self.complete &= update.complete;
        changed
    }

    pub fn metadata(&self, path: &Path) -> Option<&Metadata> {
        self.by_path.get(path)
    }

    pub fn entry(&self, path: &Path) -> Option<(&PathBuf, &Metadata)> {
        self.by_path.get_key_value(path)
    }

    pub fn session_files(&self, id: &str) -> impl Iterator<Item = &PathBuf> {
        self.by_session.as_ref().and_then(|index| index.get(std::ffi::OsStr::new(id)))
            .into_iter().flatten()
    }

    pub fn fresh(
        &self,
        now: SystemTime,
        window: Duration,
    ) -> impl Iterator<Item = (&PathBuf, &Metadata, SystemTime)> {
        self.fresh_between(now.checked_sub(window), now)
    }

    fn fresh_between(&self, from: Option<SystemTime>, through: SystemTime)
        -> impl Iterator<Item = (&PathBuf, &Metadata, SystemTime)> {
        // An APFS write can be a fraction of a microsecond ahead of the
        // wall-clock sample taken immediately after it.
        let through = through.checked_add(Duration::from_micros(1)).unwrap_or(through);
        let from = match from {
            Some(t) if t > through => Excluded(through), // Wall clock stepped backwards.
            Some(t) => Included(t),
            None => Unbounded,
        };
        self.by_time
            .range((from, Included(through)))
            .flat_map(move |(time, paths)| {
                paths
                    .iter()
                    .map(move |path| (path, &self.by_path[path], *time))
            })
    }

    pub fn older(
        &self,
        now: SystemTime,
        window: Duration,
    ) -> impl Iterator<Item = &PathBuf> + Clone {
        now.checked_sub(window)
            .into_iter()
            .flat_map(|from| self.by_time.range(..from))
            .flat_map(|(_, paths)| paths)
    }
}

// Point-in-time overrides for evidence about to expire. Keep them local to
// the evaluation so a concurrent worker publication cannot be overwritten.
pub(super) struct FileView<'a> {
    pub cached: &'a FileIndex,
    checked: BTreeSet<PathBuf>,
    current: FileIndex,
}

impl FileView<'_> {
    fn check(&mut self, rule: &Rule, path: &Path) {
        if self.checked.contains(path) { return; }
        let observed = rule.allowed_directory(path.parent().unwrap_or(&rule.base)).and_then(|allowed| {
            if allowed { rule.file_metadata(path) } else { Ok(None) }
        });
        match observed {
            Ok(Some(meta)) if self.cached.has_version(path, &meta) => return,
            Ok(Some(meta)) => self.current.insert(vec![(path.to_owned(), meta)]),
            Ok(None) if self.cached.metadata(path).is_none() => return,
            Ok(None) => {}
            Err(_) => {
                self.current.complete = false;
                // The worker already removed an unreadable path and owns its
                // retry schedule. Drop the point probe once that happens.
                if self.cached.metadata(path).is_none() { return; }
            }
        }
        self.checked.insert(path.to_owned());
    }

    pub fn complete(&self) -> bool { self.cached.complete && self.current.complete }

    pub fn entry(&self, path: &Path) -> Option<(&PathBuf, &Metadata)> {
        if self.checked.contains(path) { self.current.entry(path) } else { self.cached.entry(path) }
    }

    pub fn metadata(&self, path: &Path) -> Option<&Metadata> { self.entry(path).map(|(_, meta)| meta) }

    pub fn fresh(&self, from: Option<SystemTime>, through: SystemTime) -> impl Iterator<Item = (&PathBuf, &Metadata, SystemTime)> {
        self.cached.fresh_between(from, through).filter(|(p, _, _)| !self.checked.contains(*p))
            .chain(self.current.fresh_between(from, through))
    }

    pub fn older(&self, now: SystemTime, window: Duration) -> impl Iterator<Item = &PathBuf> + Clone {
        self.cached.older(now, window).filter(|p| !self.checked.contains(*p))
            .chain(self.current.older(now, window))
    }
}

// Evidence path keyed by indexed rule; companion outputs also name the
// primary transcript that proved ownership on the previous evaluation.
pub(super) type WorkingFiles = BTreeMap<(usize, PathBuf), Option<PathBuf>>;

#[derive(Default)]
struct Pending {
    // Directory renames can bring a populated subtree into scope in one event.
    paths: BTreeMap<PathBuf, bool>,
    rescan: bool,
    receipts_requested: bool,
    busy: bool,
    stop: bool,
    requested_check: u64,
    check_result: Option<(u64, bool)>,
    revision: u64,
}

#[derive(Default)]
pub(super) struct Changes {
    pending: Mutex<Pending>,
    wake: Condvar,
}

impl Changes {
    pub fn record(&self, path: &Path, directory: bool, lost: bool) {
        let mut p = self.pending.lock().unwrap();
        if lost || p.paths.len() >= 4096 {
            p.rescan = true;
            p.paths.clear();
        } else if !p.rescan {
            *p.paths.entry(path.into()).or_default() |= directory;
        }
        self.wake.notify_one();
    }
}

pub(super) struct History {
    pub rules: Vec<Rule>,
    index: Arc<RwLock<Vec<FileIndex>>>,
    changes: Option<Arc<Changes>>,
    sleep_check: Option<u64>,
}

impl History {
    pub fn new(rules: Vec<FileRule>, changed: Option<Box<dyn Fn(bool) + Send>>) -> Self {
        let mut primary: Vec<_> = rules.iter().map(Rule::new).collect();
        for (i, config) in rules.iter().enumerate() {
            // The primary remains authoritative for Stops even when an
            // optional temp output directory is temporarily unavailable.
            primary[i].lookup_sessions = primary[i].format == Some(Format::Qoder);
            if config.glob == "~/.qoder/projects/**/*.jsonl" {
                primary[i].receipts = Some(Arc::default());
            }
            for output in super::background::output_rules(config, &primary[i]) {
                let mut rule = Rule::new(&output);
                rule.output_for = Some(i);
                primary.push(rule);
            }
        }
        let rules = primary;
        let index = Arc::new(RwLock::new(rules.iter().map(|_| FileIndex::default()).collect()));
        let changes = if let Some(changed) = changed.filter(|_| !rules.is_empty()) {
            let notify = Arc::new(Changes::default());
            notify.pending.lock().unwrap().rescan = true;
            let queue = notify.clone();
            let state = index.clone();
            let specs = rules.clone();
            std::thread::Builder::new()
                .name("ember-file-index".into())
                .spawn(move || watch(specs, state, queue, changed))
                .ok()
                .map(|_| notify)
        } else {
            None
        };
        Self {
            rules,
            index,
            changes,
            sleep_check: None,
        }
    }

    pub fn read(&self) -> RwLockReadGuard<'_, Vec<FileIndex>> {
        if self.changes.is_none() {
            *self.index.write().unwrap() = self.rules.iter().map(Rule::scan).collect();
        }
        self.index.read().unwrap()
    }

    pub fn for_evaluation<'a>(&self, index: &'a [FileIndex], active: &WorkingFiles,
                              unpublished: &mut BTreeSet<(usize, PathBuf)>, now: SystemTime,
                              cutoff: Option<SystemTime>) -> Vec<FileView<'a>> {
        let mut views: Vec<_> = index.iter().map(|cached| FileView {
            cached, checked: BTreeSet::new(), current: FileIndex { complete: true, ..FileIndex::default() },
        }).collect();
        let Some(changes) = &self.changes else { return views }; // read() already walked these rules.
        // Keep observing a locally discovered replacement or Stop until the
        // background index catches up, even if the lid opens in the meantime.
        let previous = std::mem::take(unpublished);
        for (i, path) in &previous { views[*i].check(&self.rules[*i], path); }
        for ((i, path), owner) in active {
            let rule = &self.rules[*i];
            let mtime = index[*i].metadata(path).and_then(|m| m.modified().ok());
            let expiring = !mtime.is_some_and(|t| now.duration_since(t).is_ok_and(|age| age <= rule.window)
                && cutoff.is_none_or(|since| t >= since));
            // A shell's output can stay fresh after its owner receives TaskStop
            // or a completion on an independently buffered transcript FD.
            let qoder_shell = rule.output_for.is_some_and(|i| self.rules[i].lookup_sessions);
            if !expiring && !qoder_shell { continue; }
            if expiring { views[*i].check(rule, path); }
            if let (Some(i), Some(primary)) = (rule.output_for, owner) {
                let primary_rule = &self.rules[i];
                views[i].check(primary_rule, primary);
                if primary_rule.lookup_sessions
                    && let Some(parent) = super::qoder_receipts::sidechain_parent(&primary_rule.base, primary) {
                    views[i].check(primary_rule, &parent);
                }
            }
        }
        // Qoder can append a retirement to the quiet parent while the worker
        // publishes the child's writes first (or leaves an open FD unreported).
        // Probe each fresh sidechain and its exact parent once before evaluating
        // either transcript, including on the first tick after a parent Stop.
        for (rule, view) in self.rules.iter().zip(&mut views) {
            if !rule.lookup_sessions { continue; }
            let Some(projects) = rule.qoder_projects() else { continue };
            let paths: BTreeSet<_> = view.fresh(now.checked_sub(rule.window), now.max(SystemTime::now()))
                .filter_map(|(child, _, _)| {
                    let parent = super::qoder_receipts::sidechain_parent(projects, child)?;
                    rule.matches(&parent).then(|| [child.clone(), parent])
                }).flatten().collect();
            for path in paths { view.check(rule, &path); }
        }
        for (i, view) in views.iter().enumerate() {
            for path in &view.checked {
                let key = (i, path.clone());
                if !previous.contains(&key) {
                    let base = &self.rules[i].base;
                    if let (Ok(root), Ok(rel)) = (base.canonicalize(), path.strip_prefix(base)) {
                        changes.record(&root.join(rel), false, false);
                    }
                }
                unpublished.insert(key);
            }
        }
        views
    }

    pub fn reset_sleep_check(&mut self) {
        self.sleep_check = None;
    }

    pub fn qoder_owners(&self, rule: &Rule, files: &FileIndex, output: &Path) -> Result<Vec<PathBuf>, ()> {
        let Some(receipts) = &rule.receipts else { return Ok(Vec::new()) };
        if receipts.request() {
            if let Some(changes) = &self.changes {
                let mut pending = changes.pending.lock().unwrap();
                pending.receipts_requested = true;
                changes.wake.notify_one();
            } else if !receipts.update(&rule.base, &rule.base, files.by_path.iter()) {
                // A synchronous failed bootstrap has no worker to finish its request.
                receipts.suspend();
                return Err(());
            }
        }
        Ok(receipts.owners(output))
    }

    pub fn suspend_qoder_receipts(&self) {
        for receipts in self.rules.iter().filter_map(|rule| rule.receipts.as_ref()) {
            receipts.suspend();
        }
    }

    pub fn refresh_for_sleep(&mut self) -> bool {
        let Some(changes) = &self.changes else {
            self.sleep_check = Some(0);
            return self.read().iter().all(|i| i.complete);
        };
        let mut p = changes.pending.lock().unwrap();
        let id = *self.sleep_check.get_or_insert_with(|| {
            p.requested_check += 1;
            changes.wake.notify_one();
            p.requested_check
        });
        p.check_result == Some((id, true))
    }

    pub fn sleep_check_result(&self) -> Option<bool> {
        let id = self.sleep_check?;
        let Some(changes) = &self.changes else {
            return Some(self.index.read().unwrap().iter().all(|i| i.complete));
        };
        changes
            .pending
            .lock()
            .unwrap()
            .check_result
            .filter(|(completed, _)| *completed == id)
            .map(|(_, complete)| complete)
    }

    pub fn revision(&self) -> Option<u64> {
        let Some(changes) = &self.changes else {
            return Some(0);
        };
        let p = changes.pending.lock().unwrap();
        (!p.busy && !p.rescan && !p.receipts_requested && p.paths.is_empty()).then_some(p.revision)
    }
}

impl Drop for History {
    fn drop(&mut self) {
        if let Some(changes) = &self.changes {
            changes.pending.lock().unwrap().stop = true;
            changes.wake.notify_one();
        }
    }
}

#[derive(PartialEq)]
struct Root {
    path: PathBuf,
    device: u64,
    inode: u64,
}

fn roots(rules: &[Rule]) -> Vec<Option<Root>> {
    rules
        .iter()
        .map(|r| {
            if r.output_for.is_some() && !r.allowed_directory(&r.base).unwrap_or(false) {
                return None;
            }
            let path = r.base.canonicalize().ok()?;
            let meta = path.metadata().ok()?;
            meta.is_dir().then_some(Root {
                path,
                device: meta.dev(),
                inode: meta.ino(),
            })
        })
        .collect()
}

// Only probe the small, fixed set of rule roots. This catches a newly installed
// agent and replaced/symlinked roots without subscribing to the whole home directory.
const ROOT_INTERVAL: Duration = Duration::from_secs(2);
const RETRY_INTERVAL: Duration = Duration::from_secs(5);
const MAX_SCAN_RETRY: Duration = Duration::from_secs(300);

fn same_version(old: &Metadata, new: &Metadata) -> bool {
    old.dev() == new.dev() && old.ino() == new.ino() && old.len() == new.len()
        && old.mode() == new.mode() && old.uid() == new.uid() && old.modified().ok() == new.modified().ok()
}

// macOS may defer an append event until close. Probe *known* filenames,
// including cold rollouts, between ordinary events. Bound each batch so a
// large archive cannot monopolize the worker ahead of a pending sleep check.
const PROBE_BATCH: usize = 128;

struct MetadataProbe {
    interval: Duration,
    at: Instant,
    after: Option<PathBuf>,
    through: Option<PathBuf>,
}

impl MetadataProbe {
    fn new(now: Instant, window: Duration) -> Self {
        Self {
            interval: (window / 3).clamp(Duration::from_millis(250), Duration::from_secs(30)),
            at: now,
            after: None,
            through: None,
        }
    }

    fn reset(&mut self) {
        self.at = Instant::now() + self.interval;
        self.after = None;
        self.through = None;
    }

    fn batch_delay(&self, window: Duration, entries: usize) -> Duration {
        // Reserve half the freshness window for spacing the batches. After
        // the normal between-pass pause (at most window/3 for valid rules),
        // the remainder absorbs filesystem and scheduling latency.
        let batches = u32::try_from(entries.div_ceil(PROBE_BATCH)).unwrap_or(u32::MAX).max(1);
        ROOT_INTERVAL.min(self.interval).min((window / 2) / batches)
    }

    fn refresh(&mut self, rule: &Rule, index: &RwLock<Vec<FileIndex>>, i: usize) -> bool {
        let (batch, entries) = {
            let state = index.read().unwrap();
            let paths = &state[i].by_path;
            if self.after.is_none() {
                self.through = paths.last_key_value().map(|(p, _)| p.clone());
            }
            let start = self.after.as_deref().map_or(Unbounded, Excluded);
            let end = self.through.as_deref().map_or(Unbounded, Included);
            let batch: Vec<_> = paths.range::<Path, _>((start, end)).take(PROBE_BATCH)
                .map(|(path, meta)| (path.clone(), meta.clone())).collect();
            (batch, paths.len())
        };
        // Freeze the upper bound on each pass. Files created during a pass
        // cannot indefinitely postpone checking its lexically earlier files again.
        if batch.len() == PROBE_BATCH && batch.last().map(|(p, _)| p) != self.through.as_ref() {
            self.after = batch.last().map(|(p, _)| p.clone());
            // Pace cold metadata I/O. Yielding only the mutex would immediately
            // drain the next batch, even on an idle Mac with healthy FSEvents.
            self.at = Instant::now() + self.batch_delay(rule.window, entries);
        } else {
            self.reset();
        }
        let mut updates = Vec::new();
        for siblings in batch.chunk_by(|(a, _), (b, _)| a.parent() == b.parent()) {
            let parent = siblings[0].0.parent().unwrap_or(&rule.base);
            let allowed = rule.allowed_directory(parent).map_err(|e| e.kind());
            for (path, old) in siblings {
                let observed = match allowed {
                    Ok(true) => rule.file_metadata(path).map_err(|e| e.kind()),
                    Ok(false) => Ok(None),
                    Err(e) => Err(e),
                };
                let complete = observed.is_ok();
                let meta = observed.ok().flatten();
                if meta.as_ref().is_some_and(|m| same_version(old, m)) {
                    continue;
                }
                let files = meta.map(|m| (path.clone(), m)).into_iter().collect();
                updates.push(rule.update(path.clone(), files, complete));
            }
        }
        if updates.is_empty() { return false; }
        let mut state = index.write().unwrap();
        for update in updates { state[i].apply(update); }
        true
    }
}

struct ScanRetry {
    at: Instant,
    delay: Duration,
}

impl ScanRetry {
    fn new(now: Instant) -> Self { Self { at: now, delay: RETRY_INTERVAL } }

    fn after_scan(&mut self, now: Instant, complete: bool, forced: bool) {
        if complete || forced { self.delay = RETRY_INTERVAL; }
        self.at = now + self.delay;
        if !complete { self.delay = (self.delay * 3).min(MAX_SCAN_RETRY); }
    }

    fn directory_changed(&mut self, now: Instant) {
        // Let a repaired directory recover promptly. A busy root cannot postpone
        // a retry that is already due by sending more events.
        self.at = self.at.min(now + RETRY_INTERVAL);
        self.delay = RETRY_INTERVAL;
    }
}

fn watch(
    rules: Vec<Rule>,
    index: Arc<RwLock<Vec<FileIndex>>>,
    changes: Arc<Changes>,
    changed: Box<dyn Fn(bool) + Send>,
) {
    let mut watched = vec![];
    let mut probe_at = Instant::now();
    let mut stream_retry_at = probe_at;
    let mut retries: Vec<_> = rules.iter().map(|_| ScanRetry::new(probe_at)).collect();
    let mut probes: Vec<_> = rules.iter().map(|r| MetadataProbe::new(probe_at, r.window)).collect();
    let mut checked = 0;
    let mut reported_check = 0;
    let mut notify = true; // The first baseline is observable even if a rule is unreadable.
    #[cfg(target_os = "macos")]
    let mut stream = None;
    loop {
        let deadline = probes.iter().map(|probe| probe.at).fold(probe_at, Instant::min);
        let mut p = changes.pending.lock().unwrap();
        while !p.stop
            && !p.rescan
            && !p.receipts_requested
            && p.paths.is_empty()
            && p.requested_check == checked
            && Instant::now() < deadline
        {
            let wait = deadline.saturating_duration_since(Instant::now());
            p = changes.wake.wait_timeout(p, wait).unwrap().0;
        }
        if p.stop {
            return;
        }
        let check = p.requested_check;
        let flush = check != checked;
        let mut full = std::mem::take(&mut p.rescan);
        let receipts_requested = std::mem::take(&mut p.receipts_requested);
        let paths = std::mem::take(&mut p.paths);
        p.busy = true;
        drop(p);

        let mut poll = false;
        if Instant::now() >= probe_at || full || flush {
            probe_at = Instant::now() + ROOT_INTERVAL;
            let current = roots(&rules);
            #[cfg(target_os = "macos")]
            let unavailable = stream.is_none();
            #[cfg(not(target_os = "macos"))]
            let unavailable = true;
            // FlushSync only covers changes that have reached fseventsd. A
            // rename just before a forced sleep can still be upstream, so take
            // one fresh baseline on this worker before acknowledging the check.
            full |= flush;
            let roots_changed = current != watched;
            if roots_changed || (unavailable && current.iter().any(Option::is_some) && Instant::now() >= stream_retry_at) {
                watched = current;
                full |= roots_changed;
                poll = true;
                stream_retry_at = Instant::now() + RETRY_INTERVAL;
                #[cfg(target_os = "macos")]
                {
                    let roots = watched.iter().flatten().map(|r| r.path.as_path()).collect();
                    stream = super::fsevents::Stream::start(roots, changes.clone());
                }
            }
        }

        let mut published = receipts_requested;
        // Only retry the incomplete rule. Healthy roots still receive events,
        // or ordinary fallback polls when the OS event stream is unavailable.
        let scan: Vec<bool> = index.read().unwrap().iter().zip(&retries)
            .enumerate()
            .map(|(i, (state, retry))| full || (receipts_requested && rules[i].receipts.is_some())
                || if state.complete { poll } else { Instant::now() >= retry.at })
            .collect();
        let mut replacements = Vec::new();
        for (i, rule) in rules.iter().enumerate().filter(|(i, _)| scan[*i]) {
            let fresh = rule.scan();
            probes[i].reset();
            retries[i].after_scan(Instant::now(), fresh.complete, full);
            if !index.read().unwrap()[i].same_as(&fresh) {
                replacements.push((i, fresh));
            }
        }
        if !replacements.is_empty() {
            let mut state = index.write().unwrap();
            for (i, fresh) in &mut replacements { std::mem::swap(&mut state[*i], fresh); }
            published = true;
        }
        drop(replacements);
        if !paths.is_empty() && !full {
            let mut updates = vec![];
            for (path, directory) in paths {
                for (i, (rule, root)) in rules.iter().zip(&watched).enumerate() {
                    if !scan[i] && let Some(rel) = root.as_ref().and_then(|r| path.strip_prefix(&r.path).ok())
                        && let Some(update) = rule.changed(rel, directory)
                    {
                        updates.push((i, directory, update));
                    }
                }
            }
            let mut state = index.write().unwrap();
            for (i, directory, update) in updates {
                published |= state[i].apply(update);
                if directory && !state[i].complete { retries[i].directory_changed(Instant::now()); }
            }
        }
        for (i, probe) in probes.iter_mut().enumerate() {
            if !scan[i] && Instant::now() >= probe.at {
                published |= probe.refresh(&rules[i], &index, i);
            }
        }
        if flush {
            #[cfg(target_os = "macos")]
            if let Some(stream) = &stream {
                stream.flush();
            }
            checked = check;
        }
        let complete = index.read().unwrap().iter().all(|i| i.complete);
        let mut p = changes.pending.lock().unwrap();
        if published {
            p.revision = p.revision.wrapping_add(1);
        }
        p.busy = false;
        notify |= published;
        if !p.rescan && !p.receipts_requested && p.paths.is_empty() && !p.stop {
            let check_finished = reported_check != checked;
            if check_finished {
                p.check_result = Some((checked, complete));
            }
            drop(p);
            if notify {
                notify = false;
                changed(false);
            }
            if check_finished {
                reported_check = checked;
                changed(true);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::evidence::EvidenceSource;
    use crate::evidence::file::FileSource;
    use chrono::Utc;
    use std::thread;

    #[test]
    fn failed_scans_back_off_and_recover_after_a_change_or_sleep_barrier() {
        let mut now = Instant::now();
        let mut retry = ScanRetry::new(now);
        for seconds in [5, 15, 45, 135, 300, 300] {
            retry.after_scan(now, false, false);
            assert_eq!(retry.at - now, Duration::from_secs(seconds));
            now = retry.at;
        }
        retry.after_scan(now, false, false);
        retry.directory_changed(now);
        assert_eq!(retry.at - now, RETRY_INTERVAL);
        retry.directory_changed(now + RETRY_INTERVAL);
        assert_eq!(retry.at - now, RETRY_INTERVAL);
        retry.after_scan(now, false, true);
        assert_eq!(retry.at - now, RETRY_INTERVAL);
        retry.after_scan(now, true, false);
        retry.after_scan(now, false, false);
        assert_eq!(retry.at - now, RETRY_INTERVAL);
    }

    fn until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(12);
        while !condition() {
            assert!(Instant::now() < deadline, "file index update timed out");
            thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn watcher_finds_a_resumed_cold_codex_turn_before_close() {
        use std::io::Write;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let base = root.join(".codex/sessions");
        let dir = base.join("2026/12/03");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rollout.jsonl");
        fs::write(&path, b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"old\"}}\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_complete\"}}\n").unwrap();
        fs::File::open(&path).unwrap().set_modified(SystemTime::now() - Duration::from_secs(600)).unwrap();
        let mut src = FileSource::watching(vec![FileRule {
            glob: format!("{}/**/*.jsonl", base.display()), freshness_window_secs: 3,
        }]);
        until(|| !src.evaluate(Utc::now()).working && src.ready());
        let mut fd = fs::OpenOptions::new().append(true).open(path).unwrap();
        let mut append = |event| {
            writeln!(fd, "{{\"type\":\"event_msg\",\"payload\":{{\"type\":\"{event}\"}}}}").unwrap();
            fd.sync_data().unwrap();
        };
        append("task_started");
        until(|| src.evaluate(Utc::now()).agents == [("Codex".into(), 1)]);
        append("task_complete");
        until(|| !src.evaluate(Utc::now()).working);
        drop(fd);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn watcher_recovers_a_silent_codex_call_and_observes_its_return_on_an_open_fd() {
        use std::io::Write;

        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join(".codex/sessions");
        fs::create_dir_all(&dir).unwrap();
        let mut file = fs::File::create(dir.join("chat.jsonl")).unwrap();
        let now = Utc::now();
        let old = now - chrono::Duration::seconds(240);
        writeln!(file, "{}", serde_json::json!({"type":"session_meta","payload":{"id":"chat"}})).unwrap();
        writeln!(file, "{}", serde_json::json!({"type":"event_msg","payload":{"type":"task_started"}})).unwrap();
        writeln!(file, "{}", serde_json::json!({"type":"response_item","payload":{"type":"custom_tool_call","name":"exec","call_id":"one"}})).unwrap();
        file.set_modified(old.into()).unwrap();
        let mut src = FileSource::watching(vec![FileRule {
            glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: 180,
        }]);
        until(|| { src.evaluate(now); src.ready() });
        assert!(!src.evaluate_live_with_cutoff(now, &[], None, true).working,
            "disabling the extra battery stall cutoff still leaves the normal log TTL in force");
        assert!(src.evaluate_live_with_cutoff(now, &[], None, false).working);
        writeln!(file, "{}", serde_json::json!({"type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"one"}})).unwrap();
        file.set_modified(old.into()).unwrap();
        assert!(!src.evaluate_live_with_cutoff(now, &[], None, false).working);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn watcher_keeps_seeing_progress_on_one_fd_across_freshness_window() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let path = dir.join("custom.log");
        let mut src = FileSource::watching(vec![FileRule {
            glob: path.display().to_string(), freshness_window_secs: 2,
        }]);
        until(|| !src.evaluate(Utc::now()).working && src.ready());
        let mut fd = fs::File::create(path).unwrap();
        writeln!(fd, "start").unwrap();
        // Isolate subsequent held-open writes from native creation-event timing.
        until(|| src.refresh_for_sleep());
        assert!(src.evaluate(Utc::now()).working);
        for _ in 0..8 {
            thread::sleep(Duration::from_millis(400));
            writeln!(fd, "progress").unwrap();
            fd.sync_data().unwrap();
            assert!(src.evaluate(Utc::now()).working, "recent writes must survive the original creation window");
        }
        until(|| !src.evaluate(Utc::now()).working);
        drop(fd);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_nested_file_event_cannot_follow_a_replaced_parent_symlink() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let base = root.join("history");
        let dir = base.join("session");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("task.log"), "real").unwrap();
        let rule = Rule::new(&FileRule {
            glob: format!("{}/**/*.log", base.display()), freshness_window_secs: 60,
        });
        let outside = root.join("outside");
        fs::rename(&dir, &outside).unwrap();
        symlink(&outside, &dir).unwrap();
        let update = rule.changed(Path::new("session/task.log"), false).unwrap();
        assert!(update.complete && update.files.is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_sparse_write_at_the_ttl_or_battery_boundary_uses_the_current_turn() {
        use std::io::Write;
        for (cutoff, finished) in [(false, false), (true, false), (false, true), (true, true)] {
            let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let dir = root.join(".codex/sessions");
            fs::create_dir_all(&dir).unwrap();
            let path = dir.join("chat.jsonl");
            fs::write(&path, b"{\"type\":\"session_meta\",\"payload\":{\"id\":\"chat\"}}\n{\"type\":\"event_msg\",\"payload\":{\"type\":\"task_started\"}}\n").unwrap();
            let now = Utc::now();
            let started = now - chrono::Duration::seconds(59);
            fs::File::open(&path).unwrap().set_modified(started.into()).unwrap();
            let mut src = FileSource::watching(vec![FileRule {
                glob: format!("{}/**/*.jsonl", dir.display()), freshness_window_secs: if cutoff { 180 } else { 60 },
            }]);
            until(|| src.evaluate(now).working && src.ready());
            let mut file = fs::OpenOptions::new().append(true).open(&path).unwrap();
            let record = if finished {
                r#"{"type":"event_msg","payload":{"type":"task_complete"}}"#
            } else {
                r#"{"type":"response_item","payload":{"type":"function_call_output"}}"#
            };
            writeln!(file, "{record}").unwrap();
            // The simulated tick below is relative to the original sample.
            // Starting the watcher can take longer than those two seconds.
            file.set_modified(now.into()).unwrap();
            file.sync_data().unwrap();
            let tick = now + chrono::Duration::seconds(2);
            let since = cutoff.then_some(now - chrono::Duration::seconds(1));
            assert_eq!(src.evaluate_with_cutoff(tick, &[], since).working, !finished,
                "a sparse append just before cutoff={cutoff} must reflect its actual turn");
            assert_eq!(src.evaluate(tick).working, !finished,
                "opening the lid cannot undo the latest observation");
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn an_expiring_companion_checks_its_owning_transcript_too() {
        use std::io::Write;
        for cancel in [false, true] {
            let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            let brain = root.join(".gemini/antigravity-cli/brain");
            let dir = brain.join("chat/.system_generated");
            fs::create_dir_all(dir.join("logs")).unwrap();
            fs::create_dir(dir.join("tasks")).unwrap();
            let primary = dir.join("logs/transcript.jsonl");
            let output = dir.join("tasks/task-7.log");
            fs::write(&primary, b"{\"type\":\"GENERIC\",\"source\":\"MODEL\",\"status\":\"RUNNING\",\"content\":\"Tool is running as a background task with task id: chat/task-7\"}\n").unwrap();
            fs::write(&output, "start\n").unwrap();
            let now = Utc::now();
            let age = |path: &Path, secs| {
                fs::File::open(path).unwrap().set_modified((now - chrono::Duration::seconds(secs)).into()).unwrap();
            };
            age(&primary, 600);
            age(&output, 59);
            let mut src = FileSource::watching(vec![FileRule {
                glob: brain.join("*/.system_generated/logs/transcript.jsonl").display().to_string(),
                freshness_window_secs: 60,
            }]);
            until(|| src.evaluate(now).working && src.ready());
            let mut fd = fs::OpenOptions::new().append(true).open(output).unwrap();
            writeln!(fd, "progress").unwrap();
            fd.sync_data().unwrap();
            let mut owner = fs::OpenOptions::new().append(true).open(primary).unwrap();
            if cancel {
                writeln!(owner, "{{\"type\":\"PLANNER_RESPONSE\",\"source\":\"MODEL\",\"status\":\"CANCELED\"}}").unwrap();
                owner.sync_data().unwrap();
            }
            let report = src.evaluate(now + chrono::Duration::seconds(2));
            assert_eq!(report.working, !cancel, "late output only belongs to a live turn");
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_live_tick_accepts_writes_during_sampling_and_rejects_future_timestamps() {
        use std::io::Write;
        for future in [false, true] {
            let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
            fs::create_dir(&root).unwrap();
            let path = root.join("progress.log");
            fs::write(&path, "started").unwrap();
            let tick = Utc::now();
            fs::File::open(&path).unwrap().set_modified((tick - chrono::Duration::seconds(61)).into()).unwrap();
            let mut src = FileSource::watching(vec![FileRule {
                glob: path.display().to_string(), freshness_window_secs: 60,
            }]);
            until(|| src.evaluate(tick - chrono::Duration::seconds(2)).working && src.ready());
            let mut fd = fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(fd, "progress").unwrap();
            fd.sync_data().unwrap();
            if future {
                fd.set_modified(SystemTime::now() + Duration::from_secs(60)).unwrap();
            }
            assert!(fd.metadata().unwrap().modified().unwrap() > SystemTime::from(tick) + Duration::from_micros(1));
            assert_eq!(src.evaluate_live_with_cutoff(tick, &[], None, false).working, !future);
            fs::remove_dir_all(root).unwrap();
        }
    }

    #[test]
    fn a_large_archive_schedules_a_complete_pass_inside_the_freshness_window() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let sample = dir.join("sample.log");
        fs::write(&sample, "sample").unwrap();
        let meta = fs::metadata(sample).unwrap();
        let rule = Rule::new(&FileRule { glob: format!("{}/*.log", dir.display()), freshness_window_secs: 3 });
        let batches = 32;
        let mut indexed = FileIndex::default();
        indexed.insert((0..batches * PROBE_BATCH).map(|i| (dir.join(format!("cold-{i:04}.log")), meta.clone())).collect());
        let state = RwLock::new(vec![indexed]);
        let now = Instant::now();
        let mut probe = MetadataProbe::new(now, rule.window);
        probe.refresh(&rule, &state, 0);
        let delay = probe.at.saturating_duration_since(Instant::now());
        assert!(delay * (batches as u32 - 1) + probe.interval <= rule.window,
            "every known path should have a chance to observe a single delayed write");
        let window = Duration::from_secs(180);
        let probe = MetadataProbe::new(now, window);
        let cycle = |files: usize| {
            let gaps = files.div_ceil(PROBE_BATCH) as u32 - 1;
            probe.interval + probe.batch_delay(window, files) * gaps
        };
        assert_eq!(cycle(1), Duration::from_secs(30));
        assert_eq!(cycle(4096), Duration::from_secs(92));
        assert!(cycle(100_000) <= Duration::from_secs(120));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn metadata_pass_reconciles_replacements_deletes_and_symlinks_across_batches() {
        use std::os::unix::fs::symlink;
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join("history");
        fs::create_dir_all(dir.join("nested")).unwrap();
        for i in 0..PROBE_BATCH + 4 {
            fs::write(dir.join(format!("log-{i:04}.log")), "log").unwrap();
        }
        let replaced = dir.join("replacement.log");
        let linked = dir.join("nested/progress.log");
        let deleted = dir.join("deleted.log");
        for path in [&replaced, &linked, &deleted] { fs::write(path, "log").unwrap(); }
        let rule = Rule::new(&FileRule { glob: format!("{}/**/*.log", dir.display()), freshness_window_secs: 60 });
        let index = RwLock::new(vec![rule.scan()]);
        fs::rename(&replaced, root.join("previous")).unwrap();
        fs::write(&replaced, "new").unwrap();
        let new = fs::metadata(&replaced).unwrap();
        fs::remove_file(&deleted).unwrap();
        fs::rename(dir.join("nested"), root.join("outside")).unwrap();
        symlink(root.join("outside"), dir.join("nested")).unwrap();
        let mut probe = MetadataProbe::new(Instant::now(), rule.window);
        let mut pass = || {
            let before = Instant::now();
            let mut changed = probe.refresh(&rule, &index, 0);
            assert!(probe.after.is_some(), "the first batch yields before the tail");
            assert!(probe.at >= before + ROOT_INTERVAL,
                "cold history must yield wall-clock time between batches even without events");
            while probe.after.is_some() { changed |= probe.refresh(&rule, &index, 0); }
            changed
        };
        assert!(pass());
        assert!(!pass(), "an unchanged sweep must not publish");
        let state = index.read().unwrap();
        assert!(state[0].has_version(&replaced, &new));
        assert!(state[0].metadata(&deleted).is_none());
        assert!(state[0].metadata(&linked).is_none());
        assert!(state[0].complete);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn submicrosecond_mtime_rounding_keeps_a_just_written_file_fresh() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let start = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let path = dir.join("chat.log");
        let file = fs::File::create(&path).unwrap();
        let rule = Rule::new(&FileRule {
            glob: path.display().to_string(),
            freshness_window_secs: 60,
        });
        file.set_modified(start + Duration::from_nanos(500))
            .unwrap();
        assert_eq!(rule.scan().fresh(start, rule.window).count(), 1);
        file.set_modified(start + Duration::from_secs(1)).unwrap();
        assert_eq!(rule.scan().fresh(start, rule.window).count(), 0);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn watches_new_roots_directory_renames_and_removal() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let dir = root.join("history");
        let rule = FileRule {
            glob: format!("{}/**/*.jsonl", dir.display()),
            freshness_window_secs: 60,
        };
        let mut src = FileSource::watching(vec![rule]);
        until(|| !src.evaluate(Utc::now()).working && src.ready());
        let imported = root.join("import");
        fs::create_dir_all(&imported).unwrap();
        fs::write(imported.join("one.jsonl"), "").unwrap();
        fs::create_dir(&dir).unwrap();
        fs::rename(&imported, dir.join("branch")).unwrap();
        until(|| src.evaluate(Utc::now()).working && src.ready());

        fs::rename(dir.join("branch"), &imported).unwrap();
        src.reset_sleep_check();
        until(|| src.refresh_for_sleep());
        assert!(!src.evaluate(Utc::now()).working);

        // Check the barrier again immediately after a write, before ordinary
        // event delivery or a fallback poll can be assumed to have run.
        fs::rename(&imported, dir.join("another")).unwrap();
        src.reset_sleep_check();
        until(|| src.refresh_for_sleep());
        assert!(src.evaluate(Utc::now()).working);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incomplete_rule_fails_only_the_requested_sleep_check() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let parent = dir.join("history");
        fs::write(&parent, "not a directory").unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let mut src = FileSource::watching_with_callback(
            vec![FileRule {
                glob: format!("{}/nested/*.log", parent.display()),
                freshness_window_secs: 60,
            }],
            move |check| {
                let _ = send.send(check);
            },
        );
        let timeout = Duration::from_secs(12);
        assert!(!receive.recv_timeout(timeout).unwrap());
        assert!(!src.sleep_check_failed(), "no request");
        assert!(!src.refresh_for_sleep());
        assert!(receive.recv_timeout(timeout).unwrap());
        assert!(
            src.sleep_check_failed(),
            "unreadable subtree cannot confirm idle"
        );
        src.reset_sleep_check();
        assert!(!src.sleep_check_failed(), "canceled check");
        fs::remove_file(&parent).unwrap();
        fs::create_dir_all(parent.join("nested")).unwrap();
        assert!(!src.refresh_for_sleep());
        until(|| src.refresh_for_sleep());
        assert!(
            !src.sleep_check_failed(),
            "a previous failure must not poison a new check"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn publication_wakes_engine_and_invalidates_previous_evaluation() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let mut src = FileSource::watching_with_callback(
            vec![FileRule {
                glob: format!("{}/*.log", dir.display()),
                freshness_window_secs: 60,
            }],
            move |check| {
                let _ = send.send(check);
            },
        );
        let timeout = Duration::from_secs(12);
        assert!(
            !receive.recv_timeout(timeout).unwrap(),
            "initial publication"
        );
        // A second probe can already be in flight when the callback arrives.
        // Check the activity on every evaluation and wait for a stable revision.
        until(|| {
            assert!(!src.evaluate(Utc::now()).working);
            src.ready()
        });

        fs::write(dir.join("activity.log"), "progress").unwrap();
        assert!(
            !receive.recv_timeout(timeout).unwrap(),
            "new work notification"
        );
        assert!(
            !src.ready(),
            "an earlier idle evaluation cannot authorize sleep"
        );
        until(|| {
            assert!(src.evaluate(Utc::now()).working);
            src.ready()
        });

        src.reset_sleep_check();
        assert!(!src.refresh_for_sleep());
        assert!(
            receive.recv_timeout(timeout).unwrap(),
            "unchanged check only signals completion"
        );
        assert!(src.refresh_for_sleep());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn dropped_events_rebuild_the_complete_index() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&dir).unwrap();
        let first = dir.join("first.log");
        let second = dir.join("second.log");
        fs::write(&first, "").unwrap();
        let history = History::new(
            vec![FileRule {
                glob: format!("{}/*.log", dir.display()),
                freshness_window_secs: 60,
            }],
            Some(Box::new(|_| {})),
        );
        until(|| history.revision().is_some() && history.read()[0].metadata(&first).is_some());
        fs::rename(&first, &second).unwrap();
        history.changes.as_ref().unwrap().record(&dir, true, true);
        until(|| {
            let index = history.read();
            history.revision().is_some()
                && index[0].metadata(&first).is_none()
                && index[0].metadata(&second).is_some()
        });
        fs::remove_dir_all(dir).unwrap();
    }
}
