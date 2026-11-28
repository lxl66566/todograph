//! Live store: a [`GraphStore`] that follows its `.agents/todograph/` directory.
//!
//! [`LiveStore`] wraps the store in a mutex and applies debounced change batches from the
//! directory watcher incrementally. A background thread checks the watcher: when it ended by
//! itself (directory gone, events lost, backend failure, callback panic) the store is reloaded
//! fully and the watcher respawned. A directory that does not exist yet is followed the same way
//! once it appears. Consumers that need no live updates (one-shot CLI runs) use [`GraphStore`]
//! directly.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use crate::{
    store::{self, GraphStore, StoreError},
    watcher::{self, FsChange, WatchHandle},
};

/// Default quiet period after which the watcher delivers a change batch.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(100);
/// Default interval at which the watcher is checked and a failed reload or respawn retried.
pub const DEFAULT_POLL: Duration = Duration::from_millis(250);

/// Errors of starting a [`LiveStore`].
#[derive(Debug, thiserror::Error)]
pub enum LiveError {
    #[error(transparent)]
    Store(#[from] StoreError),
    #[error("cannot start the live-reload thread: {0}")]
    ThreadSpawn(#[source] std::io::Error),
}

/// What the owner of a [`LiveStore`] can ask of its background thread.
enum Signal {
    Stop,
}

/// A [`GraphStore`] kept in sync with its directory: reads and mutations go through
/// [`LiveStore::with`], which locks the store; the watcher's batches hold the same lock only
/// for frontmatter-only re-parses.
///
/// Dropping the store stops the reloads; [`LiveStore::stop`] does the same and returns once
/// no reload can run anymore.
pub struct LiveStore {
    store: Arc<Mutex<GraphStore>>,
    /// Sends the stop message; taken by the first shutdown so that it is sent once.
    control: Mutex<Option<Sender<Signal>>>,
    /// Joined on shutdown, so no reload outlives the store's owner.
    thread: Mutex<Option<JoinHandle<()>>>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<LiveStore>();
};

impl LiveStore {
    /// Loads `dir` and follows it with [`DEFAULT_DEBOUNCE`] and [`DEFAULT_POLL`].
    ///
    /// # Errors
    ///
    /// See [`LiveStore::start_with`].
    pub fn start(dir: &Path) -> Result<Self, LiveError> {
        Self::start_with(dir, DEFAULT_DEBOUNCE, DEFAULT_POLL)
    }

    /// Loads `dir` and follows it: `debounce` is the watcher's quiet period between change
    /// batches, `poll` the interval for checking the watcher and for retrying a full reload or
    /// a respawn while the directory is gone. A `dir` that does not exist yet starts an empty
    /// store, which the retries load once it appears.
    ///
    /// # Errors
    ///
    /// [`LiveError::Store`] when an existing `dir` cannot be loaded,
    /// [`LiveError::ThreadSpawn`] when the background thread cannot start.
    pub fn start_with(dir: &Path, debounce: Duration, poll: Duration) -> Result<Self, LiveError> {
        // The store, the recovery thread and the watcher must agree on one path, also when the
        // working directory changes underneath them.
        let dir: PathBuf = std::path::absolute(dir).map_err(StoreError::Io)?;
        let store = Arc::new(Mutex::new(GraphStore::open(&dir)?));
        let handle = spawn_watcher(&dir, debounce, &store);
        let (control, shutdown) = mpsc::channel::<Signal>();
        let thread = thread::Builder::new()
            .name("todograph-live".into())
            .spawn({
                let dir = dir.clone();
                let store = Arc::clone(&store);
                move || recover_loop(&dir, debounce, poll, &store, &shutdown, handle)
            })
            .map_err(LiveError::ThreadSpawn)?;
        Ok(Self {
            store,
            control: Mutex::new(Some(control)),
            thread: Mutex::new(Some(thread)),
        })
    }

    /// Runs `f` on the store under its lock. The reload path waits for the same lock, so `f`
    /// never observes a half-applied change batch.
    pub fn with<R>(&self, f: impl FnOnce(&mut GraphStore) -> R) -> R {
        f(&mut lock(&self.store))
    }

    /// Runs `f` on freshly reloaded state while holding both the live store lock and the
    /// cross-process workspace mutation lock.
    ///
    /// # Errors
    ///
    /// See [`GraphStore::with_mutation`].
    pub fn with_mutation<R>(&self, f: impl FnOnce(&mut GraphStore) -> R) -> Result<R, StoreError> {
        lock(&self.store).with_mutation(f)
    }

    /// Stops following the directory and returns once no reload can run anymore. Everything
    /// already loaded stays in the store.
    pub fn stop(self) {
        self.shutdown();
    }

    fn shutdown(&self) {
        if let Some(control) = self
            .control
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            // Fails only when the thread already ended.
            let _ = control.send(Signal::Stop);
        }
        if let Some(thread) = self
            .thread
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            // The loop cannot panic: a panicking batch callback ends the watcher, whose
            // replacement reloads the store from disk.
            let _ = thread.join();
        }
    }
}

impl Drop for LiveStore {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Checks the watcher every `poll`; once it ended by itself, reloads the store fully and
/// respawns it. The previous store state survives while the directory is gone: the reload
/// fails and both are retried on the next tick. A store started without its directory is empty,
/// and the same retries load it once the directory appears.
fn recover_loop(
    dir: &Path,
    debounce: Duration,
    poll: Duration,
    store: &Arc<Mutex<GraphStore>>,
    shutdown: &Receiver<Signal>,
    mut handle: Option<WatchHandle>,
) {
    // A zero `poll` would busy-loop the checks.
    let poll = poll.max(Duration::from_millis(1));
    loop {
        match shutdown.recv_timeout(poll) {
            Ok(Signal::Stop) | Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {},
        }
        let dead = handle
            .as_ref()
            .is_none_or(|handle| handle.error().is_some());
        if dead {
            {
                let mut store = lock(store);
                let _ = store.reload_all();
            }
            handle = spawn_watcher(dir, debounce, store);
        }
    }
    // Dropping the handle stops the watcher and joins its thread.
}

/// Starts a watcher that feeds batches into the store; `None` while `dir` is missing or the
/// backend refuses it, which the next check retries.
fn spawn_watcher(
    dir: &Path,
    debounce: Duration,
    store: &Arc<Mutex<GraphStore>>,
) -> Option<WatchHandle> {
    watcher::spawn(dir, debounce, {
        let store = Arc::clone(store);
        move |batch| apply_batch(&store, &batch)
    })
    .ok()
}

/// Applies one debounced batch under the store lock: `config.toml` reloads the config and
/// re-validates the loaded files, every other name is one incremental file reload or removal.
/// A removal of a name the store does not track is a no-op.
fn apply_batch(store: &Arc<Mutex<GraphStore>>, batch: &[FsChange]) {
    let mut store = lock(store);
    let dir = store.dir().to_path_buf();
    for change in batch {
        let name = name(change);
        if name == Path::new(store::CONFIG_FILE) {
            store.reload_config();
        } else if matches!(change, FsChange::Upsert(_)) {
            // The error is moot for a file that vanished between the batch and the re-parse:
            // its removal event follows.
            let _ = store.reload_file(&dir.join(name));
        } else {
            store.remove_file(&dir.join(name));
        }
    }
}

/// The file name the change concerns, relative to the watched directory.
fn name(change: &FsChange) -> &Path {
    match change {
        FsChange::Upsert(name) | FsChange::Remove(name) => name,
    }
}

/// Locks the store, also when a previous lock holder panicked: the callback that did it is
/// gone and the next reload re-reads the files, so the broken state is not authoritative.
fn lock(store: &Mutex<GraphStore>) -> MutexGuard<'_, GraphStore> {
    store.lock().unwrap_or_else(PoisonError::into_inner)
}
