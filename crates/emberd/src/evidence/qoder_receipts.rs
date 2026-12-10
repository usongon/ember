//! Reverse hints for Qoder's temporary project and session aliases. A hint
//! only selects a transcript; its current turn must still prove ownership.
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{Metadata, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{
    Mutex, RwLock,
    atomic::{AtomicBool, Ordering},
};
use std::time::SystemTime;

#[derive(Default)]
struct Cursor {
    version: Option<(u64, u64, u64, SystemTime)>,
    offset: u64,
    outputs: BTreeSet<PathBuf>,
}

impl Cursor {
    fn update(&mut self, base: &Path, path: &Path, meta: &Metadata) -> io::Result<u64> {
        let version = (meta.dev(), meta.ino(), meta.len(), meta.modified()?);
        if self.version == Some(version) {
            return Ok(0);
        }
        if !owned_primary(base, path, meta)? {
            *self = Self::default();
            return Ok(0);
        }
        let mut file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let opened = file.metadata()?;
        if !opened.is_file() || opened.dev() != meta.dev() || opened.ino() != meta.ino() {
            return Err(io::Error::other(
                "Qoder transcript replaced during indexing",
            ));
        }
        if !self.version.is_some_and(|(dev, ino, size, _)| {
            dev == meta.dev() && ino == meta.ino() && size < meta.len()
        }) {
            self.offset = 0;
            self.outputs.clear();
        }
        file.seek(SeekFrom::Start(self.offset))?;
        let mut reader = BufReader::new(file.take(meta.len() - self.offset));
        let mut line = Vec::new();
        let mut bytes = 0;
        loop {
            line.clear();
            let n = reader.read_until(b'\n', &mut line)?;
            if n == 0 {
                break;
            }
            bytes += n as u64;
            if std::str::from_utf8(&line).is_ok_and(|line| line.contains("\"backgrounded\"")) {
                self.outputs
                    .extend(super::cli_tasks::qoder_output_hints(&line));
            }
            if !line.ends_with(b"\n") {
                break;
            } // Revisit a possibly partial row on append.
            self.offset += n as u64;
        }
        self.version = Some(version);
        Ok(bytes)
    }
}

#[derive(Default)]
pub(super) struct Receipts {
    requested: AtomicBool,
    cursors: Mutex<BTreeMap<PathBuf, Cursor>>,
    // Reading this map never waits for disk I/O on the indexing worker.
    owners: RwLock<BTreeMap<PathBuf, BTreeSet<PathBuf>>>,
    #[cfg(test)]
    bytes_read: std::sync::atomic::AtomicU64,
}

impl Receipts {
    pub fn request(&self) -> bool {
        !self.requested.swap(true, Ordering::AcqRel)
    }

    pub fn suspend(&self) {
        self.requested.store(false, Ordering::Release);
    }

    pub fn owners(&self, output: &Path) -> Vec<PathBuf> {
        self.owners
            .read()
            .unwrap()
            .get(output)
            .into_iter()
            .flatten()
            .cloned()
            .collect()
    }

    pub fn update<'a>(
        &self,
        base: &Path,
        scope: &Path,
        entries: impl Iterator<Item = (&'a PathBuf, &'a Metadata)>,
    ) -> bool {
        if !self.requested.load(Ordering::Acquire) {
            return true;
        }
        let mut cursors = self.cursors.lock().unwrap();
        let mut removed: BTreeSet<_> = cursors
            .range(scope.to_owned()..)
            .take_while(|(p, _)| p.starts_with(scope))
            .map(|(p, _)| p.clone())
            .collect();
        let mut complete = true;
        for (path, meta) in entries {
            let Some(parent) = path.parent() else {
                continue;
            };
            if !parent.parent().is_some_and(|p| p == base) && sidechain_parent(base, path).is_none()
            {
                continue;
            }
            removed.remove(path);
            let cursor = cursors.entry(path.to_owned()).or_default();
            let before = cursor.outputs.clone();
            match cursor.update(base, path, meta) {
                Ok(_bytes) => {
                    #[cfg(test)]
                    self.bytes_read.fetch_add(_bytes, Ordering::Relaxed);
                }
                Err(_) => {
                    complete = false;
                }
            }
            if before != cursor.outputs {
                let mut owners = self.owners.write().unwrap();
                for output in before.difference(&cursor.outputs) {
                    remove_owner(&mut owners, output, path);
                }
                for output in cursor.outputs.difference(&before) {
                    owners
                        .entry(output.clone())
                        .or_default()
                        .insert(path.clone());
                }
            }
        }
        for path in removed {
            let cursor = cursors.remove(&path).unwrap();
            let mut owners = self.owners.write().unwrap();
            for output in cursor.outputs {
                remove_owner(&mut owners, &output, &path);
            }
        }
        complete
    }
}

fn remove_owner(owners: &mut BTreeMap<PathBuf, BTreeSet<PathBuf>>, output: &Path, path: &Path) {
    if let Some(paths) = owners.get_mut(output) {
        paths.remove(path);
        if paths.is_empty() {
            owners.remove(output);
        }
    }
}

pub(super) fn sidechain_parent(base: &Path, path: &Path) -> Option<PathBuf> {
    let workers = path.parent()?;
    let session = workers.parent()?;
    let project = session.parent()?;
    if workers.file_name()? != "subagents"
        || !path.file_name()?.to_str()?.starts_with("agent-")
        || project.parent()? != base
    {
        return None;
    }
    Some(project.join(format!("{}.jsonl", session.file_name()?.to_str()?)))
}

pub(super) fn owned_primary(base: &Path, path: &Path, meta: &Metadata) -> io::Result<bool> {
    let uid = unsafe { libc::getuid() };
    if !meta.is_file() || meta.uid() != uid || !path.starts_with(base) {
        return Ok(false);
    }
    let boundary = base.parent().unwrap_or(base);
    let parents: Vec<_> = path
        .ancestors()
        .skip(1)
        .take_while(|p| p.starts_with(boundary))
        .collect();
    for parent in parents.into_iter().rev() {
        match std::fs::symlink_metadata(parent) {
            Ok(dir) if dir.is_dir() && dir.uid() == uid => {}
            Ok(_) => return Ok(false),
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(e) => return Err(e),
        }
    }
    let current = std::fs::symlink_metadata(path)?;
    Ok(current.is_file()
        && current.uid() == uid
        && current.ino() == meta.ino()
        && current.dev() == meta.dev())
}

pub(super) fn agent_task_id(id: &str) -> bool {
    id.len() == 17 && id.starts_with('a') && id.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn valid_agent_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 120 && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

/// TaskStop names the task, while an async Agent launch can name only the
/// agent. The native session-local task record can link the two identities.
pub(super) fn stopped_task_agent(base: &Path, parent: &Path, task_id: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Task { task_id: String, session_id: String, agent_id: String }

    let project = parent.parent()?;
    let session = parent.file_stem()?.to_str()?;
    if project.parent() != Some(base) || parent.extension()? != "jsonl"
        || matches!(session, "." | "..") || !agent_task_id(task_id) {
        return None;
    }
    let path = project.join(session).join("subagents").join(format!("task-{task_id}.json"));
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !owned_primary(base, &path, &meta).ok()? { return None; }
    let file = OpenOptions::new().read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(&path).ok()?;
    let opened = file.metadata().ok()?;
    const LIMIT: u64 = 256 * 1024;
    if !opened.is_file() || opened.dev() != meta.dev() || opened.ino() != meta.ino()
        || opened.uid() != meta.uid() || opened.len() > LIMIT { return None; }
    let mut bytes = Vec::new();
    if file.take(LIMIT + 1).read_to_end(&mut bytes).ok()? > LIMIT as usize { return None; }
    let record: Task = serde_json::from_slice(&bytes).ok()?;
    (record.task_id == task_id && record.session_id == session && valid_agent_id(&record.agent_id))
        .then_some(record.agent_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn async_task_stop_uses_the_owned_sessions_native_task_mapping() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let base = root.join(".qoder/projects");
        let project = base.join("project");
        let workers = project.join("chat/subagents");
        std::fs::create_dir_all(&workers).unwrap();
        let parent = project.join("chat.jsonl");
        std::fs::write(&parent, "").unwrap();
        let task = "a345496839cbb8529";
        let agent = "a8d9f9c5603386894";
        let receipt = workers.join(format!("task-{task}.json"));
        let body = serde_json::json!({"sessionId":"chat","taskId":task,"agentId":agent,"status":"running","outputPath":"/unrelated/output"});
        std::fs::write(&receipt, body.to_string()).unwrap();
        assert_eq!(stopped_task_agent(&base, &parent, task).as_deref(), Some(agent));
        for (key, value) in [("sessionId", "another"), ("taskId", "a0000000000000000"), ("agentId", "../elsewhere")] {
            let mut wrong = body.clone();
            wrong[key] = value.into();
            std::fs::write(&receipt, wrong.to_string()).unwrap();
            assert_eq!(stopped_task_agent(&base, &parent, task), None);
        }
        let outside = root.join("elsewhere.json");
        std::fs::write(&outside, body.to_string()).unwrap();
        std::fs::remove_file(&receipt).unwrap();
        std::os::unix::fs::symlink(&outside, &receipt).unwrap();
        assert_eq!(stopped_task_agent(&base, &parent, task), None);
        assert_eq!(stopped_task_agent(&base, &parent, "../../elsewhere"), None);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn idle_and_repeated_lookups_read_no_history_and_appends_read_only_new_bytes() {
        let root = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let base = root.join(".qoder/projects");
        let project = base.join("project");
        std::fs::create_dir_all(&project).unwrap();
        let history = project.join("history.jsonl");
        let mut body = "unrelated history\n".repeat(65536);
        body.push_str("{}\n");
        std::fs::write(&history, &body).unwrap();
        let receipts = Receipts::default();
        let scan = || {
            let meta = std::fs::metadata(&history).unwrap();
            assert!(receipts.update(&base, &base, std::iter::once((&history, &meta))));
        };
        scan();
        assert_eq!(receipts.bytes_read.load(Ordering::Relaxed), 0);
        assert!(receipts.request());
        scan();
        assert_eq!(
            receipts.bytes_read.load(Ordering::Relaxed),
            body.len() as u64
        );
        for _ in 0..10 {
            assert!(!receipts.request());
            scan();
        }
        assert_eq!(
            receipts.bytes_read.load(Ordering::Relaxed),
            body.len() as u64
        );
        receipts.suspend();
        let mut writer = OpenOptions::new().append(true).open(&history).unwrap();
        writer.write_all(b"more history\n").unwrap();
        scan();
        assert_eq!(
            receipts.bytes_read.load(Ordering::Relaxed),
            body.len() as u64
        );
        assert!(receipts.request());
        scan();
        assert_eq!(
            receipts.bytes_read.load(Ordering::Relaxed),
            body.len() as u64 + 13
        );
        std::fs::remove_dir_all(root).unwrap();
    }
}
