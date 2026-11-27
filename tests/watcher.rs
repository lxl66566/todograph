//! Watcher integration tests: real filesystem events, real timing.

use std::{
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
    sync::mpsc::{self, Receiver, RecvTimeoutError},
    thread,
    time::{Duration, Instant},
};

use tempfile::TempDir;
use todograph::watcher::{FsChange, WatchError, WatchHandle, spawn};

/// Quiet period after which a batch is due.
const DEBOUNCE: Duration = Duration::from_millis(50);
/// Upper bound for every wait: other builds may load the machine.
const DEADLINE: Duration = Duration::from_secs(5);
/// Silence that proves no further batch is due.
const QUIET: Duration = Duration::from_millis(300);
/// Interval between two checks of the handle.
const POLL: Duration = Duration::from_millis(10);

type Batch = Vec<FsChange>;

fn upsert(name: &str) -> FsChange {
    FsChange::Upsert(PathBuf::from(name))
}

fn remove(name: &str) -> FsChange {
    FsChange::Remove(PathBuf::from(name))
}

/// Starts a watcher that sends every batch to the returned receiver.
fn start(dir: &Path) -> (WatchHandle, Receiver<Batch>) {
    let (tx, rx) = mpsc::channel();
    let handle = spawn(dir, DEBOUNCE, move |batch| {
        let _ = tx.send(batch);
    })
    .unwrap();
    (handle, rx)
}

fn write(dir: &Path, name: &str) {
    fs::write(dir.join(name), name).unwrap();
}

/// Collects batches until `done` holds for those collected so far, or the deadline passes.
fn collect_until(rx: &Receiver<Batch>, mut done: impl FnMut(&[Batch]) -> bool) -> Vec<Batch> {
    let deadline = Instant::now() + DEADLINE;
    let mut batches = Vec::new();
    while !done(&batches) {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match rx.recv_timeout(left) {
            Ok(batch) => batches.push(batch),
            Err(RecvTimeoutError::Timeout) => break,
            Err(RecvTimeoutError::Disconnected) => panic!("the watcher ended by itself"),
        }
    }
    batches
}

/// Checks that a running watcher delivers no batch for `QUIET`. A watcher that ended by itself
/// closes the channel, which fails this check too.
fn assert_quiet(rx: &Receiver<Batch>) {
    assert_eq!(
        rx.recv_timeout(QUIET),
        Err(RecvTimeoutError::Timeout),
        "unexpected batch"
    );
}

/// Checks that a stopped watcher delivers no batch: its callback is gone, so the channel may be
/// closed already.
fn assert_silent(rx: &Receiver<Batch>) {
    assert!(rx.recv_timeout(QUIET).is_err(), "unexpected batch");
}

/// Polls `condition` until it holds; `false` when the deadline passed first.
fn wait_until(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + DEADLINE;
    while !condition() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return false;
        }
        // Waits through a channel that never receives; the sender must outlive the wait.
        let (sender, rx) = mpsc::channel::<()>();
        let _ = rx.recv_timeout(left.min(POLL));
        drop(sender);
    }
    true
}

#[test]
fn create_and_modify_coalesce_into_one_upsert() {
    let dir = TempDir::new().unwrap();
    let (_handle, rx) = start(dir.path());

    write(dir.path(), "a.md");
    write(dir.path(), "a.md");
    let written = Instant::now();

    let batches = collect_until(&rx, |batches| !batches.is_empty());
    // A load can delay the batch, never deliver it before the quiet period ended.
    assert!(Instant::now().duration_since(written) >= DEBOUNCE);
    assert_eq!(batches, [[upsert("a.md")]]);
    assert_quiet(&rx);
}

#[test]
fn removals_are_reported_once_sorted_by_name() {
    let dir = TempDir::new().unwrap();
    for name in ["c.md", "a.md", "b.md"] {
        write(dir.path(), name);
    }
    let (_handle, rx) = start(dir.path());

    for name in ["c.md", "b.md", "a.md"] {
        fs::remove_file(dir.path().join(name)).unwrap();
    }

    let batches = collect_until(&rx, |batches| !batches.is_empty());
    assert_eq!(batches, [[remove("a.md"), remove("b.md"), remove("c.md")]]);
    assert_quiet(&rx);
}

#[test]
fn a_rename_reports_both_names_in_one_batch() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "a-old.md");
    let (_handle, rx) = start(dir.path());

    fs::rename(dir.path().join("a-old.md"), dir.path().join("z-new.md")).unwrap();

    let batches = collect_until(&rx, |batches| !batches.is_empty());
    assert_eq!(batches, [[remove("a-old.md"), upsert("z-new.md")]]);
    assert_quiet(&rx);
}

#[test]
fn temp_files_and_subdirectories_are_ignored() {
    let dir = TempDir::new().unwrap();
    let (_handle, rx) = start(dir.path());

    // The store's atomic write: only the final name is an entry of the directory.
    write(dir.path(), ".tmp.a.md");
    fs::rename(dir.path().join(".tmp.a.md"), dir.path().join("a.md")).unwrap();
    fs::create_dir(dir.path().join("nested")).unwrap();
    write(dir.path(), "nested/b.md");
    fs::remove_dir_all(dir.path().join("nested")).unwrap();

    let batches = collect_until(&rx, |batches| !batches.is_empty());
    assert_eq!(batches, [[upsert("a.md")]]);
    assert_quiet(&rx);
}

#[test]
fn reading_a_file_is_not_a_change() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "a.md");
    let (_handle, rx) = start(dir.path());

    // What the store does on a reload. Reported back as a change, it would never stop reloading.
    for _ in 0..3 {
        assert_eq!(fs::read_to_string(dir.path().join("a.md")).unwrap(), "a.md");
    }
    fs::metadata(dir.path().join("a.md")).unwrap();
    fs::read_dir(dir.path()).unwrap().for_each(drop);

    assert_quiet(&rx);
}

/// Both endings join the watcher thread. They run on another thread, so a hang fails the test
/// instead of blocking it.
fn assert_ends_delivery(end: impl FnOnce(WatchHandle) + Send + 'static) {
    let dir = TempDir::new().unwrap();
    let (handle, rx) = start(dir.path());
    write(dir.path(), "a.md");
    assert_eq!(collect_until(&rx, |batches| !batches.is_empty()), [[
        upsert("a.md")
    ]]);

    let ended = thread::spawn(move || end(handle));
    assert!(
        wait_until(|| ended.is_finished()),
        "the watcher did not stop"
    );
    ended.join().unwrap();

    write(dir.path(), "b.md");
    write(dir.path(), "a.md");
    assert_silent(&rx);
}

#[test]
fn stop_ends_delivery() {
    assert_ends_delivery(WatchHandle::stop);
}

#[test]
fn dropping_the_handle_ends_delivery() {
    assert_ends_delivery(drop);
}

#[test]
fn a_removed_directory_ends_the_watch_with_an_error() {
    let dir = TempDir::new().unwrap();
    let (handle, rx) = start(dir.path());
    assert!(handle.error().is_none());

    fs::remove_dir_all(dir.path()).unwrap();

    assert!(
        wait_until(|| handle.error().is_some()),
        "the watcher did not report the removed directory"
    );
    assert!(
        matches!(handle.error(), Some(WatchError::DirGone(path)) if path == dir.path()),
        "{:?}",
        handle.error()
    );
    assert_silent(&rx);
    handle.stop();
}

#[test]
fn spawn_rejects_paths_that_are_not_directories() {
    let dir = TempDir::new().unwrap();
    write(dir.path(), "file.md");
    let file = dir.path().join("file.md");
    let ignored = |_: Batch| {};

    let missing = spawn(&dir.path().join("missing"), DEBOUNCE, ignored);
    assert!(matches!(missing, Err(WatchError::Io(error)) if error.kind() == ErrorKind::NotFound));
    assert!(matches!(
        spawn(&file, DEBOUNCE, ignored),
        Err(WatchError::NotDirectory(path)) if path == file
    ));
}
