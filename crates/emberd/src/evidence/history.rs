//! Background discovery of transcript paths. The engine only consults cached
//! metadata in the freshness window. Directory enumeration never holds the index lock.
use super::file::{expand_home, glob_match, static_prefix, walk_files};
use super::transcript::Format;
use crate::config::FileRule;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, Metadata};
use std::ops::Bound::{Included, Unbounded};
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
            match self.output_directories(&self.base) {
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

    fn output_directories(&self, directory: &Path) -> std::io::Result<bool> {
        let boundary = if super::transcript::antigravity_brain(&self.base) {
            self.base.ancestors().nth(2).unwrap_or(&self.base)
        } else {
            &self.base
        };
        let parents: Vec<_> = directory.ancestors().take_while(|p| p.starts_with(boundary)).collect();
        for parent in parents.into_iter().rev() {
            match fs::symlink_metadata(parent) {
                Ok(meta) if meta.is_dir() && meta.uid() == unsafe { libc::getuid() } => {}
                Ok(_) => return Ok(false),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
                Err(e) => return Err(e),
            }
        }
        Ok(true)
    }

    fn subtree(&self, dir: &Path, pattern: &str) -> (Vec<(PathBuf, Metadata)>, bool) {
        let mut files = vec![];
        let mut complete = walk_files(dir, pattern, &mut files);
        let entries = files
            .into_iter()
            .filter(|p| self.matches(p))
            .filter_map(|p| match fs::symlink_metadata(&p) {
                Ok(meta) if meta.is_file() => Some((p, meta)),
                Ok(_) => None,
                Err(e) => {
                    complete &= e.kind() == std::io::ErrorKind::NotFound;
                    None
                }
            })
            .collect();
        (entries, complete)
    }

    fn matches(&self, path: &Path) -> bool {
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
        if self.output_for.is_some() {
            let directory = path.parent().filter(|p| p.starts_with(&self.base)).unwrap_or(&self.base);
            match self.output_directories(directory) {
                Ok(true) => {}
                result => return Some(SubtreeUpdate { path, files: vec![], complete: result.is_ok() }),
            }
        }
        let (files, mut complete) = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && self.matches(&path) => (vec![(path.clone(), meta)], true),
            Ok(meta) if meta.is_dir() => suffix
                .map(|s| self.subtree(&path, s))
                .unwrap_or((vec![], true)),
            Err(e) => (vec![], e.kind() == std::io::ErrorKind::NotFound),
            _ => (vec![], true),
        };
        if let Some(receipts) = &self.receipts {
            complete &= receipts.update(&self.base, &path, files.iter().map(|(p, m)| (p, m)));
        }
        Some(SubtreeUpdate {
            path,
            files,
            complete,
        })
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
        self.by_path.get(path).is_some_and(|old| {
            old.ino() == meta.ino()
                && old.dev() == meta.dev()
                && old.len() == meta.len()
                && old.mode() == meta.mode()
                && old.modified().ok() == meta.modified().ok()
        })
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
        let from = now.checked_sub(window).map(Included).unwrap_or(Unbounded);
        // An APFS write can be a fraction of a microsecond ahead of the
        // wall-clock sample taken immediately after it.
        let through = now.checked_add(Duration::from_micros(1)).unwrap_or(now);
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
            primary[i].lookup_sessions = config.glob == "~/.qoder/projects/**/*.jsonl";
            if primary[i].lookup_sessions {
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
            } else {
                if !receipts.update(&rule.base, &rule.base, files.by_path.iter()) { return Err(()); }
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
            if r.output_for.is_some() && !r.output_directories(&r.base).unwrap_or(false) {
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
    let mut checked = 0;
    let mut reported_check = 0;
    let mut notify = true; // The first baseline is observable even if a rule is unreadable.
    #[cfg(target_os = "macos")]
    let mut stream = None;
    loop {
        let mut p = changes.pending.lock().unwrap();
        while !p.stop
            && !p.rescan
            && !p.receipts_requested
            && p.paths.is_empty()
            && p.requested_check == checked
            && Instant::now() < probe_at
        {
            let wait = probe_at.saturating_duration_since(Instant::now());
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
            .map(|(i, (state, retry))| full || (receipts_requested && rules[i].lookup_sessions)
                || if state.complete { poll } else { Instant::now() >= retry.at })
            .collect();
        let mut replacements = Vec::new();
        for (i, rule) in rules.iter().enumerate().filter(|(i, _)| scan[*i]) {
            let fresh = rule.scan();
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
                published |= state[i].replace(&update.path, update.files);
                published |= state[i].complete && !update.complete;
                state[i].complete &= update.complete;
                if directory && !state[i].complete { retries[i].directory_changed(Instant::now()); }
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
        assert!(!src.evaluate(Utc::now()).working && src.ready());

        fs::write(dir.join("activity.log"), "progress").unwrap();
        assert!(
            !receive.recv_timeout(timeout).unwrap(),
            "new work notification"
        );
        assert!(
            !src.ready(),
            "an earlier idle evaluation cannot authorize sleep"
        );
        assert!(src.evaluate(Utc::now()).working && src.ready());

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
