//! Cross-process mutation locking and stale-store reloads.

use std::{
    fs,
    path::PathBuf,
    process::Command,
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

use tempfile::TempDir;
use todograph::{
    live::LiveStore,
    model::{Priority, TodoStatus},
    store::{CreateInput, GraphStore, Patch, UpdateInput},
};

fn workspace() -> (TempDir, PathBuf) {
    let root = tempfile::tempdir().expect("tempdir");
    let workspace = root.path().join(".agents/todograph");
    GraphStore::init(&workspace).expect("init");
    let mut store = GraphStore::load(&workspace).expect("load");
    store
        .create(CreateInput {
            id: "a".to_owned(),
            description: "original".to_owned(),
            ..CreateInput::default()
        })
        .expect("initial todo");
    (root, workspace)
}

fn update_description(id: &str) -> UpdateInput {
    UpdateInput {
        description: Patch::Set(id.to_owned()),
        ..UpdateInput::default()
    }
}

fn update_priority() -> UpdateInput {
    UpdateInput {
        priority: Patch::Set(Priority::P0),
        ..UpdateInput::default()
    }
}

#[test]
fn concurrent_stale_stores_reload_before_each_locked_update() {
    let (_root, workspace) = workspace();
    let first = GraphStore::load(&workspace).expect("first store");
    let second = GraphStore::load(&workspace).expect("second store");
    let barrier = Arc::new(Barrier::new(3));

    let writers_barrier = Arc::clone(&barrier);
    let update = move |mut store: GraphStore, input: UpdateInput, delay: Duration| {
        let barrier = Arc::clone(&writers_barrier);
        thread::spawn(move || {
            barrier.wait();
            store
                .with_mutation(|store| {
                    // Keep the critical section open long enough for the other writer to contend.
                    thread::sleep(delay);
                    store.update("a", input)
                })
                .expect("mutation lock")
                .expect("update")
        })
    };
    let first = update(
        first,
        update_description("first writer"),
        Duration::from_millis(50),
    );
    let second = update(second, update_priority(), Duration::from_millis(50));
    barrier.wait();
    first.join().expect("first writer");
    second.join().expect("second writer");

    let store = GraphStore::load(&workspace).expect("final store");
    let meta = store.get("a").expect("todo");
    assert_eq!(meta.description, "first writer");
    assert_eq!(meta.priority, Priority::P0);
    assert!(workspace.join(".lock").is_file());
}

#[test]
fn live_store_mutation_reloads_stale_state_under_the_lock() {
    let (_root, workspace) = workspace();
    let live = LiveStore::start_with(&workspace, Duration::from_secs(60), Duration::from_secs(60))
        .expect("live store");

    let mut external = GraphStore::load(&workspace).expect("external store");
    external
        .with_mutation(|store| store.update("a", update_description("external")))
        .expect("external lock")
        .expect("external update");
    let outcome = live
        .with_mutation(|store| store.update("a", update_priority()))
        .expect("live lock")
        .expect("live update");
    assert_eq!(outcome.before.description, "external");

    let store = GraphStore::load(&workspace).expect("final store");
    let meta = store.get("a").expect("todo");
    assert_eq!(meta.description, "external");
    assert_eq!(meta.priority, Priority::P0);
    live.stop();
}

#[test]
fn missing_config_uses_the_same_workspace_lock() {
    let (_root, workspace) = workspace();
    fs::remove_file(workspace.join("config.toml")).expect("remove config");
    let mut store = GraphStore::load(&workspace).expect("load without config");

    store
        .with_mutation(|store| store.update("a", update_priority()))
        .expect("fallback lock")
        .expect("update");
    assert!(workspace.join(".lock").is_file());
    assert_eq!(store.get("a").expect("todo").priority, Priority::P0);
}

#[test]
fn a_missing_workspace_never_runs_a_mutation_without_its_lock() {
    let root = tempfile::tempdir().expect("tempdir");
    let workspace = root.path().join(".agents/todograph");
    let mut store = GraphStore::open(&workspace).expect("missing workspace opens");
    let mut ran = false;
    let result = store.with_mutation(|_| ran = true);
    assert!(matches!(
        result,
        Err(todograph::store::StoreError::NotInitialized(_))
    ));
    assert!(!ran);
    assert!(!workspace.exists());
}

#[test]
fn concurrent_cli_creates_cannot_both_claim_the_same_id() {
    let project = tempfile::tempdir().expect("project");
    GraphStore::init(&project.path().join(".agents/todograph")).expect("init");
    let spawn = || {
        Command::new(env!("CARGO_BIN_EXE_todograph"))
            .current_dir(project.path())
            .args(["create", "same", "-d", "one value"])
            .spawn()
            .expect("spawn writer")
    };
    let one = spawn();
    let two = spawn();
    let one = one.wait_with_output().expect("one output");
    let two = two.wait_with_output().expect("two output");
    assert_eq!(
        [one.status.success(), two.status.success()]
            .into_iter()
            .filter(|success| *success)
            .count(),
        1,
        "one: {one:?}; two: {two:?}"
    );

    let store = GraphStore::load(&project.path().join(".agents/todograph")).expect("load");
    assert_eq!(store.show(&["same"]).expect("show").len(), 1);
    assert_eq!(
        store.show(&["same"]).expect("show")[0]
            .meta
            .as_ref()
            .expect("meta")
            .status,
        TodoStatus::Open
    );
}
