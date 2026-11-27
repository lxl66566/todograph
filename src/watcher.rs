//! Debounced directory watcher: reports changes to the files inside one directory as coalesced
//! batches.

use std::{
    collections::BTreeMap,
    fs,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use notify::{
    Error as NotifyError, Event, EventKind, RecursiveMode, Watcher,
    event::{CreateKind, ModifyKind, RemoveKind, RenameMode},
};

/// Prefix of the store's atomic-write temp files (`.tmp.<id>.md`); the store names its temp files
/// with it.
pub const TMP_PREFIX: &str = ".tmp.";

/// A changed entry of the watched directory; the path is the file name relative to that directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FsChange {
    /// Created, written or renamed in: a file exists at the path (a symlink is followed).
    Upsert(PathBuf),
    /// Deleted or renamed out: the file that was at the path is gone.
    Remove(PathBuf),
}

/// Errors of [`spawn`]. The variants marked *terminal* end a running watcher and are then returned
/// by [`WatchHandle::error`].
#[derive(Debug, thiserror::Error)]
pub enum WatchError {
    /// `dir` cannot be inspected or made absolute.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// `dir` exists but is not a directory.
    #[error("`{}` is not a directory", .0.display())]
    NotDirectory(PathBuf),
    /// The platform backend failed to start, to watch `dir`, or (terminal) while running.
    #[error("watching `{}` failed: {source}", path.display())]
    Backend {
        path: PathBuf,
        #[source]
        source: NotifyError,
    },
    /// The watcher thread could not be started.
    #[error("cannot start the watcher thread: {0}")]
    ThreadSpawn(#[source] std::io::Error),
    /// Terminal: `dir` was deleted, moved or unmounted.
    #[error("`{}` was deleted, moved or unmounted, the watcher stopped", .0.display())]
    DirGone(PathBuf),
    /// Terminal: the backend lost events (an inotify queue overflow), so changes went unnoticed;
    /// reload `dir` to resynchronize.
    #[error("events for `{}` were lost, the watcher stopped", .0.display())]
    EventsLost(PathBuf),
    /// Terminal: the backend stopped delivering events without being stopped.
    #[error("the watcher of `{}` stopped unexpectedly", .0.display())]
    StreamClosed(PathBuf),
    /// Terminal: `on_batch` panicked; the panic was reported on stderr.
    #[error("the change callback for `{}` panicked, the watcher stopped", .0.display())]
    CallbackPanicked(PathBuf),
}

/// A running watcher. Dropping it stops the watcher.
pub struct WatchHandle {
    /// Sends the stop message; taken by the first stop so that it is sent once.
    control: Mutex<Option<Sender<Message>>>,
    /// Joined when the watcher stops, so no callback outlives it.
    thread: Mutex<Option<JoinHandle<()>>>,
    /// Set by the watcher thread right before it ends by itself.
    failure: Arc<OnceLock<WatchError>>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<(WatchHandle, WatchError)>();
};

impl WatchHandle {
    /// Stops the watcher and returns once it no longer delivers callbacks.
    ///
    /// Changes still waiting for the debounce are dropped. Must not be called from the change
    /// callback.
    pub fn stop(self) {
        self.shutdown();
    }

    /// The terminal error that ended the watcher; `None` while it runs and after it was stopped.
    #[must_use]
    pub fn error(&self) -> Option<&WatchError> {
        self.failure.get()
    }

    fn shutdown(&self) {
        if let Some(control) = self
            .control
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            // Fails only when the thread already ended.
            let _ = control.send(Message::Stop);
        }
        if let Some(thread) = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            // A panic inside the thread is reported through `error`.
            let _ = thread.join();
        }
    }
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Watches `dir` (non-recursive). After a quiet period of `debounce` the callback receives one
/// batch.
///
/// Only files directly inside `dir` are reported, by file name; entries whose name starts
/// with [`TMP_PREFIX`] are skipped, and symlinks are followed so a symlinked `.md` is reported
/// like the store's scanner reads it. The watch is registered before `spawn` returns. The
/// callback runs on the watcher thread and must neither block nor call [`WatchHandle::stop`].
/// A failing backend ends the watcher, see [`WatchHandle::error`].
pub fn spawn(
    dir: &Path,
    debounce: Duration,
    on_batch: impl Fn(Vec<FsChange>) + Send + 'static,
) -> Result<WatchHandle, WatchError> {
    // The backend would accept a file and watch that file instead of its directory.
    if !fs::metadata(dir)?.is_dir() {
        return Err(WatchError::NotDirectory(dir.to_path_buf()));
    }
    // Event paths and the flush must not depend on the working directory.
    let dir = std::path::absolute(dir)?;

    let (control, events) = mpsc::channel::<Message>();
    let mut watcher = notify::recommended_watcher({
        let control = control.clone();
        move |event| {
            // Fails only once the watcher stopped.
            let _ = control.send(Message::Event(event));
        }
    })
    .map_err(|source| WatchError::Backend {
        path: dir.clone(),
        source,
    })?;
    watcher
        .watch(&dir, RecursiveMode::NonRecursive)
        .map_err(|source| WatchError::Backend {
            path: dir.clone(),
            source,
        })?;

    let failure = Arc::new(OnceLock::new());
    let thread = thread::Builder::new()
        .name("todograph-watcher".into())
        .spawn({
            let failure = Arc::clone(&failure);
            move || {
                let error = debounce_loop(&dir, debounce, &events, &on_batch);
                // The backend stops with its watcher.
                drop(watcher);
                if let Some(error) = error {
                    let _ = failure.set(error);
                }
            }
        })
        .map_err(WatchError::ThreadSpawn)?;

    Ok(WatchHandle {
        control: Mutex::new(Some(control)),
        thread: Mutex::new(Some(thread)),
        failure,
    })
}

/// What the backend reports and what the handle asks of the watcher thread.
enum Message {
    Event(notify::Result<Event>),
    Stop,
}

/// Collects raw events and delivers a batch once none arrived for `debounce`. Returns the error
/// that ended the watch, or `None` when it was stopped.
fn debounce_loop(
    dir: &Path,
    debounce: Duration,
    events: &Receiver<Message>,
    on_batch: &impl Fn(Vec<FsChange>),
) -> Option<WatchError> {
    let mut pending = Pending::default();
    // Set while changes wait for the quiet period.
    let mut deadline: Option<Instant> = None;
    loop {
        let received = match deadline {
            Some(deadline) => {
                events.recv_timeout(deadline.saturating_duration_since(Instant::now()))
            },
            // Only a message can end this wait: a `debounce` beyond the clock never elapses.
            None => events.recv().map_err(|_| RecvTimeoutError::Disconnected),
        };
        match received {
            Ok(Message::Stop) => return None,
            // The backend owns every other sender, so it ended by itself.
            Err(RecvTimeoutError::Disconnected) => {
                return Some(WatchError::StreamClosed(dir.to_path_buf()));
            },
            Err(RecvTimeoutError::Timeout) => {
                deadline = None;
                let batch = pending.flush(dir);
                // The thread ends after a panicking callback, so nothing observes its broken state.
                if !batch.is_empty() && catch_unwind(AssertUnwindSafe(|| on_batch(batch))).is_err()
                {
                    return Some(WatchError::CallbackPanicked(dir.to_path_buf()));
                }
            },
            Ok(Message::Event(Ok(event))) => {
                if let Some(error) = pending.record(dir, &event) {
                    return Some(error);
                }
                deadline = Instant::now().checked_add(debounce);
            },
            Ok(Message::Event(Err(source))) => {
                return Some(WatchError::Backend {
                    path: dir.to_path_buf(),
                    source,
                });
            },
        }
    }
}

/// Entries touched by raw events since the last batch, sorted by name. The flag marks an entry that
/// is gone, so that a file replaced by a subdirectory within one debounce window is still reported
/// as removed.
#[derive(Default)]
struct Pending(BTreeMap<PathBuf, bool>);

impl Pending {
    /// Adds the entries of one raw event; returns the error that ends the watch, if any.
    fn record(&mut self, dir: &Path, event: &Event) -> Option<WatchError> {
        // Events went unnoticed, so the entries collected so far are incomplete.
        if event.need_rescan() {
            return Some(WatchError::EventsLost(dir.to_path_buf()));
        }
        // A deleted entry is gone, and so is the source of a rename: `From` and `Both` events list
        // it first. Every other kind only tells that the entry changed, because Windows reports
        // written files as metadata changes.
        let removed = matches!(event.kind, EventKind::Remove(_));
        let renamed_from = matches!(
            event.kind,
            EventKind::Modify(ModifyKind::Name(RenameMode::From | RenameMode::Both))
        );
        for (index, path) in event.paths.iter().enumerate() {
            let Ok(name) = path.strip_prefix(dir) else {
                continue;
            };
            let gone = removed || (renamed_from && index == 0);
            if name.as_os_str().is_empty() {
                // The watched directory itself: deleted, moved away or unmounted.
                if gone || matches!(event.kind, EventKind::Other) {
                    return Some(WatchError::DirGone(dir.to_path_buf()));
                }
            } else if is_reported(name, event.kind) {
                *self.0.entry(name.to_path_buf()).or_default() |= gone;
            }
        }
        None
    }

    /// Classifies every entry by its state on disk and clears the list; sorted by name. A
    /// symlink is followed, like the store's scanner: a symlinked `.md` file is an upsert.
    fn flush(&mut self, dir: &Path) -> Vec<FsChange> {
        std::mem::take(&mut self.0)
            .into_iter()
            .filter_map(|(name, gone)| match fs::metadata(dir.join(&name)) {
                Ok(metadata) if metadata.is_file() => Some(FsChange::Upsert(name)),
                // Still a subdirectory or another non-file: nothing to upsert or remove.
                Ok(_) if !gone => None,
                _ => Some(FsChange::Remove(name)),
            })
            .collect()
    }
}

/// Whether an event about the entry `name` directly below the watched directory concerns a file to
/// report.
fn is_reported(name: &Path, kind: EventKind) -> bool {
    // Reading a file opens it, and notify reports opens by default. Reported as a change, every
    // read of the store would trigger the next one.
    let is_read = matches!(kind, EventKind::Access(_));
    let is_subdirectory = matches!(
        kind,
        EventKind::Create(CreateKind::Folder) | EventKind::Remove(RemoveKind::Folder)
    );
    !is_subdirectory
        && !is_read
        && name.components().count() == 1
        && !name
            .as_os_str()
            .as_encoded_bytes()
            .starts_with(TMP_PREFIX.as_bytes())
}

#[cfg(test)]
mod tests {
    use notify::event::{AccessKind, AccessMode, DataChange, Flag, MetadataKind};

    use super::*;

    fn event(kind: EventKind, paths: &[PathBuf]) -> Event {
        paths
            .iter()
            .cloned()
            .fold(Event::new(kind), Event::add_path)
    }

    #[test]
    fn events_on_the_watched_directory_itself_end_the_watch_once_it_is_gone() {
        let dir = Path::new("/watched");
        let itself = [dir.to_path_buf()];
        let mut pending = Pending::default();

        let changed = event(
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::Any)),
            &itself,
        );
        assert!(pending.record(dir, &changed).is_none());

        for kind in [
            EventKind::Remove(RemoveKind::Folder),
            EventKind::Modify(ModifyKind::Name(RenameMode::From)),
            EventKind::Other,
        ] {
            let gone = event(kind, &itself);
            assert!(
                matches!(pending.record(dir, &gone), Some(WatchError::DirGone(_))),
                "{kind:?}"
            );
        }
        assert_eq!(pending.flush(dir), []);
    }

    #[test]
    fn a_rescan_notice_ends_the_watch() {
        let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
        let error = Pending::default().record(Path::new("/watched"), &rescan);
        assert!(matches!(error, Some(WatchError::EventsLost(_))));
    }

    #[test]
    fn only_direct_regular_files_are_reported_by_their_final_state() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let at = |name: &str| root.join(name);
        let entry = |name: &str| PathBuf::from(name);
        let mut pending = Pending::default();

        // Not entries of the directory: temp files, subdirectories, deeper paths and reads.
        fs::write(at("a.md"), "").unwrap();
        for (kind, path) in [
            (EventKind::Create(CreateKind::File), at(".tmp.a.md")),
            (EventKind::Create(CreateKind::Folder), at("sub")),
            (
                EventKind::Modify(ModifyKind::Data(DataChange::Any)),
                at("sub/inner.md"),
            ),
            (
                EventKind::Access(AccessKind::Open(AccessMode::Any)),
                at("a.md"),
            ),
            (
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                at("a.md"),
            ),
        ] {
            assert!(pending.record(root, &event(kind, &[path])).is_none());
        }
        assert_eq!(pending.flush(root), []);

        // One rename event carries its source and its target.
        fs::rename(at("a.md"), at("b.md")).unwrap();
        let rename = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
        pending.record(root, &event(rename, &[at("a.md"), at("b.md")]));
        assert_eq!(pending.flush(root), [
            FsChange::Remove(entry("a.md")),
            FsChange::Upsert(entry("b.md"))
        ]);

        // A file replaced by a subdirectory is gone; a deleted subdirectory is no file.
        fs::remove_file(at("b.md")).unwrap();
        fs::create_dir(at("b.md")).unwrap();
        for (kind, path) in [
            (EventKind::Remove(RemoveKind::File), at("b.md")),
            (EventKind::Create(CreateKind::Folder), at("b.md")),
            (EventKind::Remove(RemoveKind::Folder), at("sub")),
        ] {
            assert!(pending.record(root, &event(kind, &[path])).is_none());
        }
        assert_eq!(pending.flush(root), [FsChange::Remove(entry("b.md"))]);

        // The target of a rename is not gone: a subdirectory moved in is no removed file.
        fs::create_dir(at("moved")).unwrap();
        let target = EventKind::Modify(ModifyKind::Name(RenameMode::To));
        pending.record(root, &event(target, &[at("moved")]));
        assert_eq!(pending.flush(root), []);
    }

    #[test]
    #[cfg(unix)]
    fn a_symlinked_todo_file_is_reported_like_the_file_it_points_to() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let source = tempfile::tempdir().unwrap();
        let target = source.path().join("source.md");
        fs::write(&target, "todo").unwrap();
        let mut pending = Pending::default();

        // A symlink to a file is scannable for the store, so it is an upsert here too.
        symlink(&target, root.join("link.md")).unwrap();
        pending.record(
            root,
            &event(EventKind::Create(CreateKind::File), &[root.join("link.md")]),
        );
        assert_eq!(pending.flush(root), [FsChange::Upsert(PathBuf::from(
            "link.md"
        ))]);

        // A symlink to a subdirectory is no todo file, like the subdirectory itself.
        fs::create_dir(root.join("sub")).unwrap();
        symlink(root.join("sub"), root.join("dir.md")).unwrap();
        pending.record(
            root,
            &event(EventKind::Create(CreateKind::File), &[root.join("dir.md")]),
        );
        assert_eq!(pending.flush(root), []);
    }
}
