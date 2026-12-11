use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
};

use notify::{
    event::{AccessKind, AccessMode, ModifyKind},
    Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher, WatcherKind,
};
use tokio::{
    sync::mpsc::{self, UnboundedReceiver},
    time::{sleep_until, Duration, Instant},
};

use crate::{Document, DocumentId};

const DEBOUNCE: Duration = Duration::from_millis(75);
const MAX_DEBOUNCE: Duration = Duration::from_millis(400);

pub(super) struct FileWatcher {
    watcher: RecommendedWatcher,
    events: UnboundedReceiver<notify::Result<Event>>,
    directories: HashSet<PathBuf>,
    files: HashMap<PathBuf, HashSet<DocumentId>>,
    pending: HashSet<DocumentId>,
    deadline: Option<Instant>,
    max_deadline: Instant,
    pub(super) paths_dirty: bool,
}

impl FileWatcher {
    pub(super) fn new() -> notify::Result<Self> {
        if RecommendedWatcher::kind() == WatcherKind::PollWatcher {
            return Err(notify::Error::generic(
                "native file watching is unavailable",
            ));
        }
        let (send, events) = mpsc::unbounded_channel();
        let watcher = notify::recommended_watcher(move |event| {
            let _ = send.send(event);
        })?;

        Ok(Self {
            watcher,
            events,
            directories: HashSet::new(),
            files: HashMap::new(),
            pending: HashSet::new(),
            deadline: None,
            max_deadline: Instant::now(),
            paths_dirty: true,
        })
    }

    pub(super) fn sync_paths(&mut self, documents: &BTreeMap<DocumentId, Document>) {
        if !self.paths_dirty {
            return;
        }
        self.paths_dirty = false;

        let mut files: HashMap<PathBuf, HashSet<DocumentId>> = HashMap::new();
        let mut directories = HashSet::new();
        for (&id, doc) in documents {
            let Some(path) = doc.path() else { continue };
            files.entry(path.to_owned()).or_default().insert(id);

            // Watch the symlink's entry and its target, including a target that is missing.
            let target = fs::canonicalize(path).ok().or_else(|| {
                let target = fs::read_link(path).ok()?;
                Some(helix_stdx::path::canonicalize(path.parent()?.join(target)))
            });
            for path in std::iter::once(path).chain(target.as_deref()) {
                if let Some((directory, resolved)) = watch_path(path) {
                    directories.insert(directory);
                    files.entry(resolved).or_default().insert(id);
                }
            }
        }

        for path in self.directories.difference(&directories) {
            let _ = self.watcher.unwatch(path);
        }
        self.directories.retain(|path| directories.contains(path));
        for path in directories {
            if !self.directories.contains(&path) {
                match self.watcher.watch(&path, RecursiveMode::NonRecursive) {
                    Ok(()) => {
                        self.directories.insert(path);
                    }
                    Err(err) => log::warn!("Failed to watch {}: {err}", path.display()),
                }
            }
        }

        let was_empty = self.pending.is_empty();
        for (path, ids) in &files {
            for id in ids {
                if !self.files.get(path).is_some_and(|old| old.contains(id)) {
                    self.pending.insert(*id);
                }
            }
        }
        self.files = files;
        self.arm_deadline(was_empty);
    }

    fn arm_deadline(&mut self, was_empty: bool) {
        if self.pending.is_empty() {
            return;
        }
        let now = Instant::now();
        if was_empty {
            self.max_deadline = now + MAX_DEBOUNCE;
        }
        self.deadline = Some((now + DEBOUNCE).min(self.max_deadline));
    }

    fn handle_event(&mut self, event: notify::Result<Event>) {
        let was_empty = self.pending.is_empty();
        match event {
            Ok(event) if event.need_rescan() => {
                self.pending.extend(self.files.values().flatten().copied());
                self.paths_dirty = true;
            }
            Ok(event)
                if !matches!(event.kind, EventKind::Access(_))
                    || event.kind == EventKind::Access(AccessKind::Close(AccessMode::Write)) =>
            {
                let changes_entries = matches!(
                    event.kind,
                    EventKind::Create(_)
                        | EventKind::Remove(_)
                        | EventKind::Modify(ModifyKind::Name(_))
                );
                let mut matched = false;
                for path in &event.paths {
                    if let Some(ids) = self.files.get(path) {
                        self.pending.extend(ids);
                        matched = true;
                    } else if changes_entries || self.directories.contains(path) {
                        for (file, ids) in &self.files {
                            if file.starts_with(path) {
                                self.pending.extend(ids);
                                matched = true;
                            }
                        }
                        if changes_entries && self.directories.remove(path) {
                            let _ = self.watcher.unwatch(path);
                        }
                    }
                }
                if !matched {
                    return;
                }
                self.paths_dirty |= changes_entries;
            }
            Ok(_) => return,
            Err(err) => {
                log::warn!("File watcher error: {err}");
                self.pending.extend(self.files.values().flatten().copied());
                self.paths_dirty = true;
            }
        }
        self.arm_deadline(was_empty);
    }

    pub(super) async fn next_batch(&mut self) -> HashSet<DocumentId> {
        // Keep the pending batch here so cancelling the editor's select preserves it.
        loop {
            tokio::select! {
                biased;
                _ = async { sleep_until(self.deadline.unwrap()).await }, if self.deadline.is_some() => {
                    self.deadline = None;
                    return std::mem::take(&mut self.pending);
                }
                Some(event) = self.events.recv() => self.handle_event(event),
                else => std::future::pending::<()>().await,
            }
        }
    }
}

fn watch_path(path: &Path) -> Option<(PathBuf, PathBuf)> {
    // A named buffer can exist before its parent directory has been created.
    for ancestor in path.ancestors().skip(1) {
        if let Ok(directory) = fs::canonicalize(ancestor) {
            if !directory.is_dir() {
                continue;
            }
            let resolved = directory.join(path.strip_prefix(ancestor).ok()?);
            return Some((directory, resolved));
        }
    }
    None
}
