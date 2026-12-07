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
    pattern: String,
    pub window: Duration,
    pub format: Option<Format>,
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
        }
    }

    pub fn scan(&self) -> FileIndex {
        let mut index = FileIndex::default();
        let (files, complete) = self.subtree(&self.base, &self.pattern);
        index.complete = complete;
        index.insert(files);
        index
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
        let (files, complete) = match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_file() && self.matches(&path) => (vec![(path.clone(), meta)], true),
            Ok(meta) if meta.is_dir() => suffix
                .map(|s| self.subtree(&path, s))
                .unwrap_or((vec![], true)),
            Err(e) => (vec![], e.kind() == std::io::ErrorKind::NotFound),
            _ => (vec![], true),
        };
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
}

impl FileIndex {
    fn insert(&mut self, entries: Vec<(PathBuf, Metadata)>) {
        for (path, meta) in entries {
            if let Ok(time) = meta.modified() {
                self.by_time.entry(time).or_default().insert(path.clone());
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
        let rules: Vec<_> = rules.iter().map(Rule::new).collect();
        let index = Arc::new(RwLock::new(vec![]));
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
        (!p.busy && !p.rescan && p.paths.is_empty()).then_some(p.revision)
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

fn watch(
    rules: Vec<Rule>,
    index: Arc<RwLock<Vec<FileIndex>>>,
    changes: Arc<Changes>,
    changed: Box<dyn Fn(bool) + Send>,
) {
    let mut watched = vec![];
    let mut probe_at = Instant::now();
    let mut retry_at = probe_at;
    let mut checked = 0;
    let mut reported_check = 0;
    let mut complete = false;
    let mut notify = false;
    #[cfg(target_os = "macos")]
    let mut stream = None;
    loop {
        let mut p = changes.pending.lock().unwrap();
        while !p.stop
            && !p.rescan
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
        let paths = std::mem::take(&mut p.paths);
        p.busy = true;
        drop(p);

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
            full |= flush || (!complete && Instant::now() >= retry_at);
            if current != watched
                || (unavailable
                    && current.iter().any(Option::is_some)
                    && Instant::now() >= retry_at)
            {
                watched = current;
                full = true;
                #[cfg(target_os = "macos")]
                {
                    let roots = watched.iter().flatten().map(|r| r.path.as_path()).collect();
                    stream = super::fsevents::Stream::start(roots, changes.clone());
                }
            }
        }

        let mut published = false;
        if full {
            // Start the stream first: writes racing the baseline stay in Pending.
            retry_at = Instant::now() + RETRY_INTERVAL;
            let fresh: Vec<_> = rules.iter().map(Rule::scan).collect();
            // Only this worker writes the index. Compare while readers can still evaluate.
            {
                let previous = index.read().unwrap();
                published = fresh.len() != previous.len()
                    || fresh
                        .iter()
                        .zip(previous.iter())
                        .any(|(a, b)| !a.same_as(b));
            }
            if published {
                let previous = std::mem::replace(&mut *index.write().unwrap(), fresh);
                drop(previous);
            }
        } else if !paths.is_empty() {
            let mut updates = vec![];
            for (path, directory) in paths {
                for (i, (rule, root)) in rules.iter().zip(&watched).enumerate() {
                    if let Some(rel) = root.as_ref().and_then(|r| path.strip_prefix(&r.path).ok())
                        && let Some(update) = rule.changed(rel, directory)
                    {
                        updates.push((i, update));
                    }
                }
            }
            let mut state = index.write().unwrap();
            for (i, update) in updates {
                published |= state[i].replace(&update.path, update.files);
                published |= state[i].complete && !update.complete;
                state[i].complete &= update.complete;
            }
        }
        if flush {
            #[cfg(target_os = "macos")]
            if let Some(stream) = &stream {
                stream.flush();
            }
            checked = check;
        }
        complete = index.read().unwrap().iter().all(|i| i.complete);
        let mut p = changes.pending.lock().unwrap();
        if published {
            p.revision = p.revision.wrapping_add(1);
        }
        p.busy = false;
        notify |= published;
        if !p.rescan && p.paths.is_empty() && !p.stop {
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
