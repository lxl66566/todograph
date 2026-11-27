//! Live-store integration tests: real watchers on real directories, bounded waits only.

use std::{
    fs,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use tempfile::TempDir;
use todograph::{
    live::LiveStore,
    model::DiagnosticCode,
    store::{CreateInput, GraphStore, ListFilter, ListedTodo, StoreError},
};

/// Quiet period after which the watcher delivers a batch.
const DEBOUNCE: Duration = Duration::from_millis(50);
/// Interval at which the recovery thread checks the watcher.
const POLL: Duration = Duration::from_millis(10);
/// Upper bound for every wait: other builds may load the machine.
const DEADLINE: Duration = Duration::from_secs(10);
/// Silence that proves no further reload happened.
const QUIET: Duration = Duration::from_millis(300);

/// A `.agents/todograph` workspace with the default config.
fn workspace() -> (TempDir, PathBuf) {
    let root = TempDir::new().unwrap();
    let todograph = root.path().join(".agents/todograph");
    GraphStore::init(&todograph).unwrap();
    (root, todograph)
}

fn write_md(todograph: &Path, id: &str, content: &str) {
    fs::write(todograph.join(format!("{id}.md")), content).unwrap();
}

/// A minimal valid todo file.
fn valid_md(id: &str, extra: &str) -> String {
    format!(
        "---\nid: {id}\ndescription: {id} work\ncreated_at: 2025-01-01T00:00:00Z\nupdated_at: \
         2025-01-01T00:00:00Z\n{extra}---\nbody of {id}\n"
    )
}

/// Starts a live store with the test timing.
fn start(todograph: &Path) -> LiveStore {
    LiveStore::start_with(todograph, DEBOUNCE, POLL).unwrap()
}

/// The active items listed by id.
fn ids(live: &LiveStore) -> Vec<String> {
    live.with(|store| {
        store
            .list(&ListFilter::default())
            .todos
            .into_iter()
            .map(|listed| listed.meta.id)
            .collect()
    })
}

/// The listed todo with this id, when it is active.
fn listed(live: &LiveStore, id: &str) -> Option<ListedTodo> {
    live.with(|store| {
        store
            .list(&ListFilter::default())
            .todos
            .into_iter()
            .find(|listed| listed.meta.id == id)
    })
}

/// The diagnostic codes, with the files they concern.
fn problems(live: &LiveStore) -> Vec<(String, DiagnosticCode)> {
    live.with(|store| {
        store
            .diagnostics()
            .iter()
            .map(|diagnostic| (diagnostic.file.clone(), diagnostic.code))
            .collect()
    })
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
        let _ = rx.recv_timeout(left.min(Duration::from_millis(10)));
        drop(sender);
    }
    true
}

/// Waits for `QUIET`, giving a pending reload the time to (wrongly) change state, then runs
/// `assertions`.
fn after_quiet(assertions: impl FnOnce()) {
    let (sender, rx) = mpsc::channel::<()>();
    let _ = rx.recv_timeout(QUIET);
    drop(sender);
    assertions();
}

#[test]
fn upserts_recompute_readiness_from_one_file() {
    let (_root, todograph) = workspace();
    write_md(&todograph, "a", &valid_md("a", ""));
    write_md(&todograph, "b", &valid_md("b", "deps: [a]\n"));
    let live = start(&todograph);

    // The load happened synchronously; `b` waits for `a`.
    let blocked = listed(&live, "b").unwrap();
    assert!(!blocked.ready);
    assert_eq!(blocked.blocked_by, ["a"]);

    // A manual edit of `a` alone unlocks `b`.
    write_md(&todograph, "a", &valid_md("a", "status: done\n"));
    assert!(
        wait_until(|| listed(&live, "b").is_some_and(|listed| listed.ready)),
        "`b` did not become ready"
    );
    assert_eq!(ids(&live), ["b"]);
    assert!(problems(&live).is_empty(), "{:?}", problems(&live));

    live.stop();
}

#[test]
fn deletions_remove_the_node() {
    let (_root, todograph) = workspace();
    write_md(&todograph, "a", &valid_md("a", ""));
    let live = start(&todograph);
    assert_eq!(ids(&live), ["a"]);

    fs::remove_file(todograph.join("a.md")).unwrap();
    assert!(
        wait_until(|| live.with(|store| store.get("a").is_none())),
        "`a` did not disappear"
    );
    assert!(ids(&live).is_empty(), "the active list is not empty");
    assert!(problems(&live).is_empty(), "{:?}", problems(&live));

    live.stop();
}

#[test]
fn config_edits_revalidate_loaded_files() {
    let (_root, todograph) = workspace();
    write_md(&todograph, "a", &valid_md("a", ""));
    let live = start(&todograph);
    assert!(problems(&live).is_empty(), "{:?}", problems(&live));

    // A lowered limit flags the already loaded file.
    fs::write(todograph.join("config.toml"), "max_description_chars = 5\n").unwrap();
    assert!(
        wait_until(
            || problems(&live).contains(&("a.md".to_owned(), DiagnosticCode::DescriptionTooLong))
        ),
        "the lowered limit was not applied"
    );

    // A raised limit clears the warning again.
    fs::write(
        todograph.join("config.toml"),
        "max_description_chars = 160\n",
    )
    .unwrap();
    assert!(
        wait_until(|| problems(&live).is_empty()),
        "the raised limit was not applied: {:?}",
        problems(&live)
    );
    assert_eq!(ids(&live), ["a"]);

    live.stop();
}

#[test]
fn a_malformed_edit_is_diagnosed_and_the_fix_unlocks_downstream() {
    let (_root, todograph) = workspace();
    write_md(&todograph, "a", &valid_md("a", "status: done\n"));
    write_md(&todograph, "b", &valid_md("b", "deps: [a]\n"));
    let live = start(&todograph);
    assert!(listed(&live, "b").unwrap().ready);

    // The broken file stays out of the graph, as a diagnostic; the store stays queryable.
    write_md(&todograph, "b", "no frontmatter here\n");
    assert!(
        wait_until(|| {
            problems(&live).contains(&("b.md".to_owned(), DiagnosticCode::MissingFrontmatter))
        }),
        "the broken file was not diagnosed: {:?}",
        problems(&live)
    );
    // The done `a` stays readable; only the broken file left the graph.
    let shown = live.with(|store| store.show(&["a"]).unwrap());
    assert!(shown[0].meta.is_some());

    // The repaired file re-enters the graph with its dependencies satisfied.
    write_md(&todograph, "b", &valid_md("b", "deps: [a]\n"));
    assert!(
        wait_until(|| {
            problems(&live).is_empty() && listed(&live, "b").is_some_and(|listed| listed.ready)
        }),
        "the repaired file did not unlock: {:?}",
        problems(&live)
    );

    live.stop();
}

#[test]
fn removing_an_untracked_name_is_a_noop() {
    let (_root, todograph) = workspace();
    write_md(&todograph, "a", &valid_md("a", ""));
    let live = start(&todograph);

    // `stray.md` proves batches flow; `notes.txt` never becomes a todo.
    fs::write(todograph.join("stray.md"), valid_md("stray", "")).unwrap();
    assert!(
        wait_until(|| listed(&live, "stray").is_some()),
        "the new todo did not appear"
    );
    fs::write(todograph.join("notes.txt"), "note\n").unwrap();
    assert!(
        wait_until(|| live.with(|store| store.get("stray").is_some())),
        "the non-todo file was not processed"
    );

    fs::remove_file(todograph.join("notes.txt")).unwrap();
    after_quiet(|| {
        assert_eq!(ids(&live), ["a", "stray"]);
        assert!(problems(&live).is_empty(), "{:?}", problems(&live));
    });

    live.stop();
}

#[test]
fn a_killed_directory_survives_and_recovers() {
    let (root, todograph) = workspace();
    write_md(&todograph, "a", &valid_md("a", ""));
    let live = start(&todograph);
    assert_eq!(ids(&live), ["a"]);

    // The watcher dies with the directory; the store keeps what it loaded.
    fs::remove_dir_all(&todograph).unwrap();
    assert!(
        wait_until(|| live.with(|store| store.get("a").is_some())),
        "the store lost its content during the outage"
    );

    // The recreated directory is picked up by the respawned watcher.
    fs::create_dir_all(&todograph).unwrap();
    write_md(&todograph, "b", &valid_md("b", ""));
    assert!(
        wait_until(|| { live.with(|store| store.get("b").is_some() && store.get("a").is_none()) }),
        "the store did not reload the recreated directory"
    );
    assert_eq!(ids(&live), ["b"]);
    assert!(
        live.with(|store| store.config().max_description_chars) == 160,
        "the recreated config was not reloaded"
    );

    // The temporary root still gets cleaned up by `TempDir`.
    assert!(root.path().is_dir());
    live.stop();
}

#[test]
fn a_missing_directory_is_followed_once_it_exists() {
    let root = TempDir::new().unwrap();
    let todograph = root.path().join(".agents/todograph");
    let live = start(&todograph);

    // The store starts empty, and a write waits for the directory.
    assert_eq!(ids(&live), Vec::<String>::new());
    let err = live
        .with(|store| {
            store.create(CreateInput {
                id: "a".to_owned(),
                description: "a work".to_owned(),
                ..CreateInput::default()
            })
        })
        .unwrap_err();
    assert!(matches!(err, StoreError::NotInitialized(_)));
    assert!(!root.path().join(".agents").exists());

    // An `init` and a todo file that appear later are picked up.
    GraphStore::init(&todograph).unwrap();
    write_md(&todograph, "a", &valid_md("a", ""));
    assert!(
        wait_until(|| ids(&live) == ["a"]),
        "the directory was not followed: {:?}",
        ids(&live)
    );
    assert!(problems(&live).is_empty(), "{:?}", problems(&live));

    live.stop();
}

#[test]
fn stop_ends_live_reload() {
    let (_root, todograph) = workspace();
    write_md(&todograph, "a", &valid_md("a", ""));
    let live = start(&todograph);
    assert_eq!(ids(&live), ["a"]);

    // `stop` joins the background thread; it runs on another thread, so a hang fails the test
    // instead of blocking it.
    let ended = thread::spawn(move || live.stop());
    assert!(wait_until(|| ended.is_finished()), "the store did not stop");
    ended.join().unwrap();

    // The directory stays usable: the next store loads what was written meanwhile.
    write_md(&todograph, "b", &valid_md("b", ""));
    let live = start(&todograph);
    assert_eq!(ids(&live), ["a", "b"]);
    live.stop();
}
