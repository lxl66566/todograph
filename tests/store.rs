//! End-to-end coverage of the filesystem store: permissive loading, strict writes, atomic
//! updates and the read paths.

use std::{
    fs,
    path::{Path, PathBuf},
};

use tempfile::TempDir;
use todograph::{
    model::{Config, DiagnosticCode, GraphFormat, Priority, Severity, TodoStatus, TodoType},
    store::{
        CreateInput, GraphInput, GraphOutput, GraphStore, ListFilter, Patch, PickInput, SkipReason,
        SkippedId, StoreError, UpdateInput, find_workspace_dir,
    },
};

/// A `.agents/todograph` workspace with the default config.
fn workspace() -> (TempDir, PathBuf) {
    let dir = TempDir::new().unwrap();
    let todograph = dir.path().join(".agents/todograph");
    GraphStore::init(&todograph).unwrap();
    (dir, todograph)
}

/// Loads the workspace after `body` writes fixture files into it.
fn open_with(todograph: &Path, body: impl FnOnce(&Path)) -> GraphStore {
    body(todograph);
    GraphStore::load(todograph).unwrap()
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

fn codes(store: &GraphStore) -> Vec<DiagnosticCode> {
    store.diagnostics().iter().map(|d| d.code).collect()
}

fn expect_cycle(err: StoreError, path: &[&str]) {
    let StoreError::Cycle { path: found } = err else {
        panic!("expected a cycle, got: {err:?}")
    };
    assert_eq!(found, path);
}

fn expect_too_long(err: StoreError, id: &str, actual: usize, limit: usize) {
    let StoreError::DescriptionTooLong {
        id: found,
        actual: got,
        limit: capped,
    } = err
    else {
        panic!("expected an over-long description, got: {err:?}")
    };
    assert_eq!(found, id);
    assert_eq!(got, actual);
    assert_eq!(capped, limit);
}

fn create(store: &mut GraphStore, id: &str) {
    store
        .create(CreateInput {
            id: id.to_owned(),
            description: format!("{id} work"),
            body: format!("body of {id}\n"),
            ..CreateInput::default()
        })
        .unwrap();
}

fn assert_matches<T: std::fmt::Debug>(predicate: impl Fn(&T) -> bool, values: &[T]) {
    assert!(
        values.iter().any(predicate),
        "no matching value in {values:?}"
    );
}

#[test]
fn load_is_permissive_towards_broken_files() {
    let mut store = open_with(&workspace().1, |dir| {
        write_md(dir, "good", &valid_md("good", ""));
        write_md(dir, "plain", "# just markdown\n");
        write_md(dir, "unclosed", "---\ndescription: never closed\n");
        write_md(dir, "dangling", &valid_md("dangling", "deps: [gone]\n"));
        write_md(dir, "cyc-a", &valid_md("cyc-a", "deps: [cyc-b]\n"));
        write_md(dir, "cyc-b", &valid_md("cyc-b", "deps: [cyc-a]\n"));
        write_md(
            dir,
            "long",
            &format!(
                "---\nid: long\ndescription: {}\ncreated_at: 2025-01-01T00:00:00Z\nupdated_at: \
                 2025-01-01T00:00:00Z\n---\n",
                "x".repeat(200)
            ),
        );
        write_md(dir, "ignored", "not a todo file");
        fs::write(dir.join("notes.txt"), "ignored by the scanner").unwrap();
        fs::write(dir.join(".tmp.good.md"), "temporary, never indexed").unwrap();
    });

    let found = codes(&store);
    assert_matches(|code| *code == DiagnosticCode::MissingFrontmatter, &found);
    assert_matches(|code| *code == DiagnosticCode::UnclosedFrontmatter, &found);
    assert_matches(|code| *code == DiagnosticCode::DanglingDep, &found);
    assert_matches(|code| *code == DiagnosticCode::Cycle, &found);
    assert_matches(|code| *code == DiagnosticCode::DescriptionTooLong, &found);
    assert!(!found.contains(&DiagnosticCode::InvalidYaml));

    assert!(store.get("good").is_some());
    // Broken files stay out of the active graph; cyclic ones stay in it, blocked.
    assert!(store.get("plain").is_none());
    assert!(store.get("unclosed").is_none());
    assert!(store.get("cyc-a").is_some());
    assert!(store.get("cyc-b").is_some());
    assert!(
        store
            .pick(&PickInput {
                n: 100,
                claim: false,
                ..PickInput::default()
            })
            .unwrap()
            .iter()
            .all(|picked| picked.meta.id != "cyc-a" && picked.meta.id != "cyc-b")
    );
    // An over-long description only warns; the todo still loads.
    assert!(store.get("long").is_some());
    assert!(
        store
            .diagnostics()
            .iter()
            .all(|diagnostic| !diagnostic.fix_hint.is_empty())
    );
}

#[test]
fn missing_and_invalid_config_fall_back_to_defaults() {
    let (_workspace, todograph) = workspace();

    let missing = GraphStore::load(&todograph.join("nowhere")).unwrap_err();
    assert!(matches!(missing, StoreError::NotInitialized(_)));
    assert_eq!(missing.code(), "not_initialized");

    fs::remove_file(todograph.join("config.toml")).unwrap();
    let missing = open_with(&todograph, |_| ());
    assert_eq!(*missing.config(), Config::default());
    assert_matches(
        |code: &DiagnosticCode| *code == DiagnosticCode::MissingConfig,
        &codes(&missing),
    );

    fs::write(todograph.join("config.toml"), "not [ toml").unwrap();
    let invalid = GraphStore::load(&todograph).unwrap();
    assert_eq!(*invalid.config(), Config::default());
    let found = codes(&invalid);
    assert_matches(
        |code: &DiagnosticCode| *code == DiagnosticCode::InvalidConfig,
        &found,
    );
    assert!(
        invalid
            .diagnostics()
            .iter()
            .any(|diagnostic| diagnostic.severity == Severity::Error
                && diagnostic.code == DiagnosticCode::InvalidConfig)
    );
}

#[test]
fn create_rejects_bad_input_without_writing() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();

    let invalid = store
        .create(CreateInput {
            id: "Bad Id".to_owned(),
            ..CreateInput::default()
        })
        .unwrap_err();
    assert!(matches!(invalid, StoreError::InvalidId { .. }));

    let overlong = store
        .create(CreateInput {
            id: "big".to_owned(),
            description: "x".repeat(161),
            ..CreateInput::default()
        })
        .unwrap_err();
    expect_too_long(overlong, "big", 161, 160);
    assert!(!todograph.join("big.md").exists());

    create(&mut store, "a");
    assert!(matches!(
        store
            .create(CreateInput {
                id: "a".to_owned(),
                ..CreateInput::default()
            })
            .unwrap_err(),
        StoreError::AlreadyExists(_)
    ));

    // A self-dependency is a cycle of two ids.
    expect_cycle(
        store
            .create(CreateInput {
                id: "b".to_owned(),
                deps: vec!["b".to_owned()],
                ..CreateInput::default()
            })
            .unwrap_err(),
        &["b", "b"],
    );
    assert!(!todograph.join("b.md").exists());

    // `c` depends on the not-yet-created `d`; creating `d` back on `c` closes the loop.
    store
        .create(CreateInput {
            id: "c".to_owned(),
            deps: vec!["d".to_owned()],
            ..CreateInput::default()
        })
        .unwrap();
    expect_cycle(
        store
            .create(CreateInput {
                id: "d".to_owned(),
                deps: vec!["c".to_owned()],
                ..CreateInput::default()
            })
            .unwrap_err(),
        &["d", "c", "d"],
    );
    assert!(!todograph.join("d.md").exists());

    // A new node only defaults; the given values are kept.
    let meta = store
        .create(CreateInput {
            id: "e".to_owned(),
            description: "task e".to_owned(),
            priority: Some(Priority::P0),
            ty: Some(TodoType::Milestone),
            deps: vec!["a".to_owned()],
            tags: vec!["infra".to_owned()],
            assignee: Some("ada".to_owned()),
            body: "# e\n".to_owned(),
        })
        .unwrap();
    assert_eq!(meta.priority, Priority::P0);
    assert_eq!(meta.ty, TodoType::Milestone);
    assert_eq!(meta.status, TodoStatus::Open);
    assert!(meta.done_at.is_none());
    let file = fs::read_to_string(todograph.join("e.md")).unwrap();
    for expected in [
        "id: e",
        "status: open",
        "priority: 0",
        "type: milestone",
        "deps: [a]",
        "tags: [infra]",
        "assignee: ada",
        "\n---\n# e\n",
    ] {
        assert!(
            file.contains(expected),
            "`{expected}` missing from:\n{file}"
        );
    }
}

#[test]
fn update_rejects_bad_patches_without_writing() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");
    create(&mut store, "b");
    store
        .update("b", UpdateInput {
            deps: Patch::Set(vec!["a".to_owned()]),
            ..UpdateInput::default()
        })
        .unwrap();
    let before = fs::read_to_string(todograph.join("a.md")).unwrap();

    assert!(matches!(
        store.update("a", UpdateInput::default()).unwrap_err(),
        StoreError::InvalidRequest(_)
    ));
    for invalid in [
        UpdateInput {
            description: Patch::Clear,
            ..UpdateInput::default()
        },
        UpdateInput {
            status: Patch::Clear,
            ..UpdateInput::default()
        },
        UpdateInput {
            body: Patch::Clear,
            ..UpdateInput::default()
        },
    ] {
        assert!(
            matches!(
                store.update("a", invalid).unwrap_err(),
                StoreError::InvalidRequest(_)
            ),
            "`Patch::Clear` on a required field must be an `InvalidRequest`"
        );
    }

    expect_too_long(
        store
            .update("a", UpdateInput {
                description: Patch::Set("y".repeat(500)),
                ..UpdateInput::default()
            })
            .unwrap_err(),
        "a",
        500,
        160,
    );

    // `b` already depends on `a`; making `a` depend back on `b` would close a cycle.
    expect_cycle(
        store
            .update("a", UpdateInput {
                deps: Patch::Set(vec!["b".to_owned()]),
                ..UpdateInput::default()
            })
            .unwrap_err(),
        &["a", "b", "a"],
    );

    assert!(matches!(
        store
            .update("ghost", UpdateInput {
                description: Patch::Set("x".to_owned()),
                ..UpdateInput::default()
            })
            .unwrap_err(),
        StoreError::NotFound(_)
    ));
    assert!(matches!(
        store
            .update("Nope", UpdateInput {
                description: Patch::Set("x".to_owned()),
                ..UpdateInput::default()
            })
            .unwrap_err(),
        StoreError::InvalidId { .. }
    ));

    // A malformed target is never rewritten.
    write_md(&todograph, "broken", "no frontmatter at all\n");
    let malformed = store
        .update("broken", UpdateInput {
            description: Patch::Set("x".to_owned()),
            ..UpdateInput::default()
        })
        .unwrap_err();
    assert!(matches!(malformed, StoreError::Malformed { .. }));
    assert_eq!(
        fs::read_to_string(todograph.join("broken.md")).unwrap(),
        "no frontmatter at all\n"
    );

    assert_eq!(fs::read_to_string(todograph.join("a.md")).unwrap(), before);
}

#[test]
fn update_preserves_body_and_unknown_keys_byte_for_byte() {
    let (_workspace, todograph) = workspace();
    let original = "---\nid: keep\nunknown_key: [kept, values]\ndescription: original \
                    text\ncreated_at: 2025-01-01T00:00:00Z\nupdated_at: \
                    2025-01-01T00:00:00Z\n---\r\n# Heading\r\n\r\nBody bytes \u{2713} stay.\r\n";
    write_md(&todograph, "keep", original);
    let mut store = GraphStore::load(&todograph).unwrap();

    let outcome = store
        .update("keep", UpdateInput {
            description: Patch::Set("new text".to_owned()),
            tags: Patch::Set(vec!["t".to_owned()]),
            ..UpdateInput::default()
        })
        .unwrap();
    assert_eq!(outcome.before.description, "original text");
    assert_eq!(outcome.after.description, "new text");
    assert_eq!(outcome.after.tags, vec!["t".to_owned()]);
    assert!(outcome.after.updated_at > outcome.before.updated_at);

    let updated = fs::read_to_string(todograph.join("keep.md")).unwrap();
    assert!(updated.contains("unknown_key: [kept, values]"));
    assert!(updated.contains("# Heading\r\n\r\nBody bytes \u{2713} stay.\r\n"));
    assert!(!updated.contains("original text"));
}

#[test]
fn pick_claims_and_unpick_releases() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");
    create(&mut store, "b");
    store
        .update("a", UpdateInput {
            priority: Patch::Set(Priority::P0),
            ..UpdateInput::default()
        })
        .unwrap();

    let picked = store.pick(&PickInput::default()).unwrap();
    assert_eq!(picked.len(), 1);
    assert_eq!(picked[0].meta.id, "a");
    assert_eq!(picked[0].meta.status, TodoStatus::InProgress);
    assert!(
        store
            .get("b")
            .is_some_and(|meta| meta.status == TodoStatus::Open)
    );

    // Claimed nodes are no longer ready; the remaining one is picked next.
    let picked = store
        .pick(&PickInput {
            n: 5,
            ..PickInput::default()
        })
        .unwrap();
    assert_eq!(
        picked
            .iter()
            .map(|p| p.meta.id.as_str())
            .collect::<Vec<_>>(),
        ["b"]
    );

    // Without claiming, `pick` leaves the files untouched.
    let peeked = store
        .pick(&PickInput {
            claim: false,
            ..PickInput::default()
        })
        .unwrap();
    assert_eq!(peeked, vec![]);
    assert!(
        store
            .get("b")
            .is_some_and(|meta| meta.status == TodoStatus::InProgress)
    );

    let released = store.unpick(&["a", "b", "ghost"]).unwrap();
    assert_eq!(
        released
            .released
            .iter()
            .map(|meta| meta.id.as_str())
            .collect::<Vec<_>>(),
        ["a", "b"]
    );
    assert!(
        released
            .released
            .iter()
            .all(|meta| meta.status == TodoStatus::Open)
    );
    // Every skipped id is echoed with its reason, in the order it was given.
    assert_eq!(released.skipped, vec![SkippedId {
        id: "ghost".to_owned(),
        reason: SkipReason::NotFound,
    }]);
    assert!(
        store
            .get("a")
            .is_some_and(|meta| meta.status == TodoStatus::Open)
    );
}

#[test]
fn explicit_pick_claims_named_types_and_records_assignee() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    for (id, ty) in [
        ("decide", TodoType::Decision),
        ("release", TodoType::Milestone),
    ] {
        store
            .create(CreateInput {
                id: id.to_owned(),
                description: format!("{id} work"),
                ty: Some(ty),
                ..CreateInput::default()
            })
            .unwrap();
    }

    let picked = store
        .pick(&PickInput {
            ids: vec!["release".to_owned(), "decide".to_owned()],
            assignee: Some("ada".to_owned()),
            ..PickInput::default()
        })
        .unwrap();
    assert_eq!(
        picked
            .iter()
            .map(|todo| todo.meta.id.as_str())
            .collect::<Vec<_>>(),
        ["release", "decide"]
    );
    assert!(
        picked
            .iter()
            .all(|todo| todo.meta.status == TodoStatus::InProgress
                && todo.meta.assignee.as_deref() == Some("ada"))
    );
}

#[test]
fn explicit_pick_validates_the_whole_batch_before_writing() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    for id in ["ready", "blocked", "claimed", "finished", "cancelled"] {
        create(&mut store, id);
    }
    store
        .update("blocked", UpdateInput {
            deps: Patch::Set(vec!["ready".to_owned()]),
            ..UpdateInput::default()
        })
        .unwrap();
    store
        .update("claimed", UpdateInput {
            status: Patch::Set(TodoStatus::InProgress),
            assignee: Patch::Set("existing".to_owned()),
            ..UpdateInput::default()
        })
        .unwrap();
    store
        .update("finished", UpdateInput {
            status: Patch::Set(TodoStatus::Done),
            ..UpdateInput::default()
        })
        .unwrap();
    store
        .update("cancelled", UpdateInput {
            status: Patch::Set(TodoStatus::Cancelled),
            ..UpdateInput::default()
        })
        .unwrap();
    let before = fs::read(todograph.join("ready.md")).unwrap();

    for invalid in ["blocked", "finished", "cancelled", "ghost", "ready"] {
        let error = store
            .pick(&PickInput {
                ids: vec!["ready".to_owned(), invalid.to_owned()],
                ..PickInput::default()
            })
            .unwrap_err();
        assert_eq!(fs::read(todograph.join("ready.md")).unwrap(), before);
        assert_ne!(error.code(), "already_claimed");
    }
    let error = store
        .pick(&PickInput {
            ids: vec!["ready".to_owned(), "claimed".to_owned()],
            ..PickInput::default()
        })
        .unwrap_err();
    assert_eq!(error.code(), "already_claimed");
    assert!(error.to_string().contains("claimed by `existing`"));
    assert_eq!(fs::read(todograph.join("ready.md")).unwrap(), before);

    let error = store
        .pick(&PickInput {
            ids: vec!["ready".to_owned(), "ready".to_owned()],
            ..PickInput::default()
        })
        .unwrap_err();
    assert_eq!(error.code(), "invalid_request");
    assert_eq!(fs::read(todograph.join("ready.md")).unwrap(), before);
}

#[test]
fn a_stale_store_cannot_overwrite_an_existing_claim() {
    let (_workspace, todograph) = workspace();
    let mut first = GraphStore::load(&todograph).unwrap();
    create(&mut first, "a");
    let mut second = GraphStore::load(&todograph).unwrap();

    first
        .pick(&PickInput {
            ids: vec!["a".to_owned()],
            assignee: Some("first".to_owned()),
            ..PickInput::default()
        })
        .unwrap();
    let error = second.pick(&PickInput::default()).unwrap_err();
    assert_eq!(error.code(), "already_claimed");
    assert!(error.to_string().contains("first"));
    let shown = second.show(&["a"]).unwrap();
    let meta = shown[0].meta.as_ref().unwrap();
    assert_eq!(meta.status, TodoStatus::InProgress);
    assert_eq!(meta.assignee.as_deref(), Some("first"));
}

#[test]
fn generic_update_cannot_release_or_transfer_a_claim() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");
    store
        .pick(&PickInput {
            ids: vec!["a".to_owned()],
            assignee: Some("first".to_owned()),
            ..PickInput::default()
        })
        .unwrap();

    for input in [
        UpdateInput {
            assignee: Patch::Set("second".to_owned()),
            ..UpdateInput::default()
        },
        UpdateInput {
            assignee: Patch::Clear,
            ..UpdateInput::default()
        },
        UpdateInput {
            status: Patch::Set(TodoStatus::Open),
            ..UpdateInput::default()
        },
        UpdateInput {
            status: Patch::Set(TodoStatus::Cancelled),
            ..UpdateInput::default()
        },
    ] {
        let before = fs::read(todograph.join("a.md")).unwrap();
        let error = store.update("a", input).unwrap_err();
        assert_eq!(error.code(), "already_claimed");
        assert!(error.to_string().contains("first"));
        assert_eq!(fs::read(todograph.join("a.md")).unwrap(), before);
    }

    store
        .update("a", UpdateInput {
            append_body: Some("\nprogress".to_owned()),
            ..UpdateInput::default()
        })
        .unwrap();
    let meta = store.show(&["a"]).unwrap()[0].meta.clone().unwrap();
    assert_eq!(meta.status, TodoStatus::InProgress);
    assert_eq!(meta.assignee.as_deref(), Some("first"));
}

#[test]
fn body_updates_preserve_done_metadata_and_exact_bytes() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    store
        .create(CreateInput {
            id: "a".to_owned(),
            description: "a work".to_owned(),
            body: "old body".to_owned(),
            ..CreateInput::default()
        })
        .unwrap();
    store.done(&["a"]).unwrap();
    let done_at = store.show(&["a"]).unwrap()[0]
        .meta
        .as_ref()
        .unwrap()
        .done_at;

    store
        .update("a", UpdateInput {
            body: Patch::Set("replacement without newline".to_owned()),
            ..UpdateInput::default()
        })
        .unwrap();
    store
        .update("a", UpdateInput {
            append_body: Some("\nhistory".to_owned()),
            ..UpdateInput::default()
        })
        .unwrap();
    let shown = store.show(&["a"]).unwrap();
    let meta = shown[0].meta.as_ref().unwrap();
    assert_eq!(meta.status, TodoStatus::Done);
    assert_eq!(meta.done_at, done_at);
    assert_eq!(shown[0].body, "replacement without newline\nhistory");
    assert!(
        fs::read(todograph.join("a.md"))
            .unwrap()
            .ends_with(b"---\nreplacement without newline\nhistory")
    );
}

#[test]
fn unpick_appends_the_exact_note_and_clears_assignee() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    store
        .create(CreateInput {
            id: "a".to_owned(),
            description: "a work".to_owned(),
            body: "body without newline".to_owned(),
            ..CreateInput::default()
        })
        .unwrap();
    store
        .pick(&PickInput {
            ids: vec!["a".to_owned()],
            assignee: Some("ada".to_owned()),
            ..PickInput::default()
        })
        .unwrap();

    let released = store
        .unpick_with_note(&["a"], Some("\nprogress\n"))
        .unwrap();
    assert_eq!(released.released[0].status, TodoStatus::Open);
    assert_eq!(released.released[0].assignee, None);
    let file = fs::read_to_string(todograph.join("a.md")).unwrap();
    assert!(
        file.ends_with("---\nbody without newline\nprogress\n"),
        "{file}"
    );
    assert!(!file.contains("assignee:"), "{file}");
}

#[test]
fn update_append_preserves_bytes_and_rejects_simultaneous_replacement() {
    let (_workspace, todograph) = workspace();
    let original = b"---\ndescription: a\ncreated_at: 2025-01-01T00:00:00Z\nupdated_at: \
                      2025-01-01T00:00:00Z\n---\nbody\xff";
    fs::write(todograph.join("a.md"), original).unwrap();
    let mut store = GraphStore::load(&todograph).unwrap();

    store
        .update("a", UpdateInput {
            append_body: Some("\nprogress".to_owned()),
            ..UpdateInput::default()
        })
        .unwrap();
    let appended = fs::read(todograph.join("a.md")).unwrap();
    assert!(appended.ends_with(b"---\nbody\xff\nprogress"));
    let error = store
        .update("a", UpdateInput {
            body: Patch::Set("replacement".to_owned()),
            append_body: Some("append".to_owned()),
            ..UpdateInput::default()
        })
        .unwrap_err();
    assert_eq!(error.code(), "invalid_request");
    assert_eq!(fs::read(todograph.join("a.md")).unwrap(), appended);
}

#[test]
fn done_splits_unlocked_nodes_and_validates_first() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "root");
    for (id, ty) in [
        ("task-b", TodoType::Task),
        ("decision", TodoType::Decision),
        ("milestone", TodoType::Milestone),
        ("task-c", TodoType::Task),
    ] {
        store
            .create(CreateInput {
                id: id.to_owned(),
                ty: Some(ty),
                deps: vec!["root".to_owned()],
                ..CreateInput::default()
            })
            .unwrap();
    }
    store
        .create(CreateInput {
            id: "other".to_owned(),
            ..CreateInput::default()
        })
        .unwrap();

    // An unknown id in the batch rejects it before anything is written.
    assert!(matches!(
        store.done(&["root", "ghost"]).unwrap_err(),
        StoreError::NotFound(_)
    ));
    assert_eq!(store.get("root").unwrap().status, TodoStatus::Open);

    let outcome = store.done(&["root"]).unwrap();
    assert_eq!(outcome.completed.len(), 1);
    let root = &outcome.completed[0];
    assert_eq!(root.status, TodoStatus::Done);
    assert_eq!(root.done_at, Some(root.updated_at));
    assert!(store.get("root").is_none());
    assert_eq!(
        outcome
            .unlocked
            .tasks
            .iter()
            .map(|meta| meta.id.as_str())
            .collect::<Vec<_>>(),
        ["task-b", "task-c"]
    );
    assert_eq!(
        outcome
            .unlocked
            .decisions
            .iter()
            .map(|meta| meta.id.as_str())
            .collect::<Vec<_>>(),
        ["decision"]
    );
    assert_eq!(
        outcome
            .unlocked
            .milestones
            .iter()
            .map(|meta| meta.id.as_str())
            .collect::<Vec<_>>(),
        ["milestone"]
    );

    // Done ids are skipped, not errors; cancelled ones are rejected.
    let again = store.done(&["root"]).unwrap();
    assert_eq!(again.completed, vec![]);
    assert_eq!(again.skipped, vec![SkippedId {
        id: "root".to_owned(),
        reason: SkipReason::AlreadyDone,
    }]);
    store
        .update("other", UpdateInput {
            status: Patch::Set(TodoStatus::Cancelled),
            ..UpdateInput::default()
        })
        .unwrap();
    assert!(matches!(
        store.done(&["other"]).unwrap_err(),
        StoreError::InvalidRequest(_)
    ));

    // The file on disk carries the new status and timestamps.
    let shown = store.show(&["root"]).unwrap();
    assert_eq!(shown.len(), 1);
    assert_eq!(shown[0].meta.as_ref().unwrap().status, TodoStatus::Done);
    assert!(shown[0].meta.as_ref().unwrap().done_at.is_some());
    assert!(shown[0].body.contains("body of root"));
}

#[test]
fn updating_the_deps_of_a_done_todo_never_reports_a_cycle() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");
    store
        .create(CreateInput {
            id: "b".to_owned(),
            deps: vec!["a".to_owned()],
            ..CreateInput::default()
        })
        .unwrap();
    store
        .create(CreateInput {
            id: "c".to_owned(),
            deps: vec!["b".to_owned()],
            ..CreateInput::default()
        })
        .unwrap();
    store.done(&["a"]).unwrap();

    // `a` is done, so its satisfied dependent `b` is no active edge: depending on `c` cannot
    // close a cycle through `c -> b -> a`.
    let outcome = store
        .update("a", UpdateInput {
            deps: Patch::Set(vec!["c".to_owned()]),
            ..UpdateInput::default()
        })
        .unwrap();
    assert_eq!(outcome.after.deps, vec!["c".to_owned()]);
    assert!(store.get("b").is_some());
}

#[test]
fn invalid_dep_ids_are_rejected_at_write_time() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");

    let rejected = store
        .create(CreateInput {
            id: "b".to_owned(),
            deps: vec!["A".to_owned()],
            ..CreateInput::default()
        })
        .unwrap_err();
    assert!(matches!(rejected, StoreError::InvalidId { .. }));
    assert!(!todograph.join("b.md").exists());

    let rejected = store
        .update("a", UpdateInput {
            deps: Patch::Set(vec!["a/b".to_owned()]),
            ..UpdateInput::default()
        })
        .unwrap_err();
    assert!(matches!(rejected, StoreError::InvalidId { .. }));
    assert!(rejected.to_string().contains("a/b"));
    assert!(rejected.to_string().contains("dependency of `a`"));

    // A valid id that does not exist stays legal: dangling only warns on disk.
    store
        .update("a", UpdateInput {
            deps: Patch::Set(vec!["ghost".to_owned()]),
            ..UpdateInput::default()
        })
        .unwrap();
    assert_matches(
        |code: &DiagnosticCode| *code == DiagnosticCode::DanglingDep,
        &codes(&store),
    );
}

#[test]
fn uppercase_md_files_are_ignored_like_any_non_todo_file() {
    let (_workspace, todograph) = workspace();
    write_md(&todograph, "good", &valid_md("good", ""));
    fs::write(todograph.join("upper.MD"), valid_md("upper", "")).unwrap();
    let mut store = GraphStore::load(&todograph).unwrap();

    // Never read, never a diagnostic, never in the graph.
    assert!(store.get("good").is_some());
    assert!(store.get("upper").is_none());
    assert!(
        store
            .diagnostics()
            .iter()
            .all(|diagnostic| diagnostic.file != "upper.MD")
    );
    store.reload_file(&todograph.join("upper.MD")).unwrap();
    assert!(store.get("upper").is_none());
}

#[test]
#[cfg(unix)]
fn an_unreadable_file_does_not_abort_the_load() {
    use std::os::unix::fs::PermissionsExt;

    let (_workspace, todograph) = workspace();
    write_md(&todograph, "good", &valid_md("good", ""));
    write_md(&todograph, "locked", &valid_md("locked", ""));
    fs::set_permissions(
        todograph.join("locked.md"),
        fs::Permissions::from_mode(0o000),
    )
    .unwrap();
    // Root ignores file permissions; the situation cannot be simulated then.
    if fs::read(todograph.join("locked.md")).is_ok() {
        return;
    }

    let store = GraphStore::load(&todograph).unwrap();
    assert!(store.get("good").is_some());
    assert!(store.get("locked").is_none());
    let diagnostic = store
        .diagnostics()
        .iter()
        .find(|diagnostic| diagnostic.code == DiagnosticCode::UnreadableFile)
        .expect("an unreadable file reports itself");
    assert_eq!(diagnostic.file, "locked.md");
    assert_eq!(diagnostic.severity, Severity::Error);
    assert!(diagnostic.fix_hint.contains("chmod"));
}

#[test]
fn a_failed_done_batch_resyncs_the_graph_to_the_disk() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");
    create(&mut store, "b");
    // `b` changes on disk after the load; its in-memory entry is stale.
    write_md(&todograph, "b", "no frontmatter anymore\n");

    let failed = store.done(&["a", "b"]).unwrap_err();
    assert!(matches!(failed, StoreError::Malformed { .. }));
    // `a` was written and must leave the active graph, or the next command sees a stale one.
    assert!(store.get("a").is_none());
    let shown = store.show(&["a"]).unwrap();
    assert_eq!(shown[0].meta.as_ref().unwrap().status, TodoStatus::Done);
}

#[test]
fn a_failed_pick_batch_resyncs_the_graph_to_the_disk() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");
    create(&mut store, "b");
    store
        .pick(&PickInput {
            n: 2,
            ..PickInput::default()
        })
        .unwrap();
    store.unpick(&["a", "b"]).unwrap();

    // The first claim succeeds, the second file cannot be re-read: the graph must still show
    // the first claim.
    write_md(&todograph, "b", "no frontmatter anymore\n");
    let failed = store
        .pick(&PickInput {
            n: 2,
            ..PickInput::default()
        })
        .unwrap_err();
    assert!(matches!(failed, StoreError::Malformed { .. }));
    assert!(
        store
            .get("a")
            .is_some_and(|meta| meta.status == TodoStatus::InProgress)
    );
}

#[test]
fn a_failed_unpick_batch_resyncs_the_graph_to_the_disk() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");
    create(&mut store, "b");
    store
        .pick(&PickInput {
            n: 2,
            ..PickInput::default()
        })
        .unwrap();

    // `a` is released and the broken file fails; the graph must follow the release.
    write_md(&todograph, "b", "no frontmatter anymore\n");
    let failed = store.unpick(&["a", "b"]).unwrap_err();
    assert!(matches!(failed, StoreError::Malformed { .. }));
    assert!(
        store
            .get("a")
            .is_some_and(|meta| meta.status == TodoStatus::Open)
    );
}

#[test]
fn update_status_transitions_manage_done_at() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");

    let outcome = store
        .update("a", UpdateInput {
            status: Patch::Set(TodoStatus::Done),
            ..UpdateInput::default()
        })
        .unwrap();
    assert_eq!(outcome.after.status, TodoStatus::Done);
    assert_eq!(outcome.after.done_at, Some(outcome.after.updated_at));
    assert_eq!(outcome.unlocked.tasks, vec![]);

    // Leaving `done` clears the timestamp and re-enters the active graph.
    let outcome = store
        .update("a", UpdateInput {
            status: Patch::Set(TodoStatus::Open),
            ..UpdateInput::default()
        })
        .unwrap();
    assert_eq!(outcome.after.status, TodoStatus::Open);
    assert_eq!(outcome.after.done_at, None);
    assert!(store.get("a").is_some());
}

#[test]
fn list_filters_and_reports_readiness() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "first");
    store
        .create(CreateInput {
            id: "second".to_owned(),
            tags: vec!["infra".to_owned()],
            assignee: Some("ada".to_owned()),
            deps: vec!["first".to_owned()],
            ..CreateInput::default()
        })
        .unwrap();
    store
        .create(CreateInput {
            id: "gate".to_owned(),
            ty: Some(TodoType::Decision),
            tags: vec!["infra".to_owned()],
            ..CreateInput::default()
        })
        .unwrap();
    store
        .create(CreateInput {
            id: "later".to_owned(),
            deps: vec!["second".to_owned()],
            ..CreateInput::default()
        })
        .unwrap();
    store.done(&["first"]).unwrap();

    let all = store.list(&ListFilter::default());
    assert_eq!(
        all.todos
            .iter()
            .map(|todo| todo.meta.id.as_str())
            .collect::<Vec<_>>(),
        ["gate", "later", "second"]
    );
    assert_eq!(all.total, 3);
    assert!(!all.truncated());
    let by_id = |id: &str| {
        all.todos
            .iter()
            .find(|todo| todo.meta.id == id)
            .unwrap_or_else(|| panic!("`{id}` missing"))
    };
    assert!(by_id("second").ready);
    assert_eq!(by_id("second").blocked_by, Vec::<String>::new());
    assert!(!by_id("later").ready);
    assert_eq!(by_id("later").blocked_by, vec!["second".to_owned()]);
    // A decision whose dependencies are done is surfaced as ready for a human.
    assert!(by_id("gate").ready);

    let infra = store.list(&ListFilter {
        tags: vec!["infra".to_owned()],
        ..ListFilter::default()
    });
    assert_eq!(
        infra
            .todos
            .iter()
            .map(|todo| todo.meta.id.as_str())
            .collect::<Vec<_>>(),
        ["gate", "second"]
    );

    let decisions = store.list(&ListFilter {
        ty: Some(TodoType::Decision),
        ..ListFilter::default()
    });
    assert_eq!(decisions.todos.len(), 1);

    let ada = store.list(&ListFilter {
        assignee: Some("ada".to_owned()),
        ..ListFilter::default()
    });
    assert_eq!(ada.todos.len(), 1);

    // Done items come from disk, never ready.
    let done = store.list(&ListFilter {
        statuses: vec![TodoStatus::Done],
        ..ListFilter::default()
    });
    assert_eq!(
        done.todos
            .iter()
            .map(|todo| todo.meta.id.as_str())
            .collect::<Vec<_>>(),
        ["first"]
    );
    assert!(!done.todos[0].ready);
    assert_eq!(done.todos[0].blocked_by, Vec::<String>::new());
    assert_eq!(done.todos[0].meta.status, TodoStatus::Done);

    // A limit truncates the sorted result and reports the untouched count; 0 is unlimited.
    let capped = store.list(&ListFilter {
        limit: Some(2),
        ..ListFilter::default()
    });
    assert_eq!(
        capped
            .todos
            .iter()
            .map(|todo| todo.meta.id.as_str())
            .collect::<Vec<_>>(),
        ["gate", "later"]
    );
    assert_eq!(capped.total, 3);
    assert!(capped.truncated());
    let unlimited = store.list(&ListFilter {
        limit: Some(0),
        ..ListFilter::default()
    });
    assert_eq!(unlimited.todos.len(), unlimited.total);
    assert!(!unlimited.truncated());
}

#[test]
fn show_reports_malformed_files() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");
    write_md(
        &todograph,
        "broken",
        "---\ndescription: \"unterminated\n---\nbody\n",
    );

    let shown = store.show(&["a", "broken"]).unwrap();
    assert_eq!(shown[0].meta.as_ref().unwrap().id, "a");
    assert!(shown[0].body.contains("body of a"));
    assert!(shown[0].frontmatter.contains("description: a work"));
    assert_eq!(shown[0].diagnostics, vec![]);
    assert_eq!(shown[1].meta, None);
    assert_ne!(
        shown[1].diagnostics,
        vec![],
        "malformed file must report problems"
    );
    assert_eq!(shown[1].body, "body\n");

    assert!(matches!(
        store.show(&["ghost"]).unwrap_err(),
        StoreError::NotFound(_)
    ));
}

#[test]
fn graph_renders_and_rejects_unknown_focus() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");
    create(&mut store, "b");
    store
        .update("b", UpdateInput {
            deps: Patch::Set(vec!["a".to_owned()]),
            ..UpdateInput::default()
        })
        .unwrap();

    let wave = store.graph(&GraphInput::default()).unwrap();
    let GraphOutput::Wave(text) = wave else {
        panic!("wave is the default format")
    };
    assert!(text.contains('b'));

    assert!(matches!(
        store
            .graph(&GraphInput {
                focus: Some("ghost".to_owned()),
                ..GraphInput::default()
            })
            .unwrap_err(),
        StoreError::NotFound(_)
    ));

    // A done or cancelled todo exists on disk but is excluded from the graph: the error says
    // so instead of claiming the todo is unknown.
    store
        .update("a", UpdateInput {
            status: Patch::Set(TodoStatus::Done),
            ..UpdateInput::default()
        })
        .unwrap();
    let excluded = store
        .graph(&GraphInput {
            focus: Some("a".to_owned()),
            ..GraphInput::default()
        })
        .unwrap_err();
    assert!(matches!(excluded, StoreError::InvalidRequest(_)));
    assert_eq!(excluded.code(), "invalid_request");
    assert!(
        excluded
            .to_string()
            .contains("todo `a` is done; done and cancelled todos are excluded from the graph")
    );
}

#[test]
fn graph_renders_the_head_unless_full() {
    let (_workspace, todograph) = workspace();
    let store = open_with(&todograph, |dir| {
        for index in 0..35 {
            let id = format!("t{index:02}");
            write_md(dir, &id, &valid_md(&id, ""));
        }
    });

    // The first 30 nodes in wave order are rendered; the rest is counted.
    let GraphOutput::Wave(head) = store.graph(&GraphInput::default()).unwrap() else {
        panic!("wave is the default format")
    };
    assert!(head.contains("- [P2] t29 - t29 work\n"), "{head}");
    assert!(!head.contains("t30"), "{head}");
    assert!(head.ends_with("... and 5 more (`--full`)"), "{head}");
    let GraphOutput::Json(json) = store
        .graph(&GraphInput {
            format: GraphFormat::Json,
            ..GraphInput::default()
        })
        .unwrap()
    else {
        panic!("json format")
    };
    assert_eq!(json["hidden_nodes"], 5);
    assert_eq!(json["summary"]["open"], 35);

    // `full` renders every node in every format.
    for format in [GraphFormat::Wave, GraphFormat::Mermaid, GraphFormat::Json] {
        let output = store
            .graph(&GraphInput {
                format,
                full: true,
                ..GraphInput::default()
            })
            .unwrap();
        let text = match &output {
            GraphOutput::Wave(text) | GraphOutput::Mermaid(text) => text.clone(),
            GraphOutput::Json(json) => json.to_string(),
        };
        assert!(text.contains("t34"), "{format:?}: {text}");
        assert!(!text.contains("--full"), "{format:?}: {text}");
    }
}

#[test]
fn a_missing_directory_opens_empty_and_create_waits_for_init() {
    let dir = TempDir::new().unwrap();
    let todograph = dir.path().join(".agents/todograph");
    assert!(matches!(
        GraphStore::load(&todograph).unwrap_err(),
        StoreError::NotInitialized(_)
    ));

    // Reads answer as over an empty workspace and report the missing config.
    let mut store = GraphStore::open(&todograph).unwrap();
    assert!(!store.is_initialized());
    assert_eq!(store.list(&ListFilter::default()).total, 0);
    assert_eq!(codes(&store), [DiagnosticCode::MissingConfig]);
    let GraphOutput::Wave(text) = store.graph(&GraphInput::default()).unwrap() else {
        panic!("wave is the default format")
    };
    assert!(text.starts_with("# Summary\nopen: 0 |"), "{text}");

    // Nothing is written before the workspace exists.
    let err = store
        .create(CreateInput {
            id: "a".to_owned(),
            description: "a work".to_owned(),
            ..CreateInput::default()
        })
        .unwrap_err();
    assert!(matches!(err, StoreError::NotInitialized(_)));
    assert_eq!(err.code(), "not_initialized");
    assert!(!dir.path().join(".agents").exists());

    // An `init` that ran meanwhile is picked up by the next write, config included.
    GraphStore::init(&todograph).unwrap();
    create(&mut store, "a");
    assert!(store.is_initialized());
    assert!(todograph.join("a.md").is_file());
    assert_eq!(store.config().max_description_chars, 160);
    assert_eq!(codes(&store), Vec::<DiagnosticCode>::new());
}

#[test]
fn init_is_idempotent_and_find_locates_workspaces() {
    let dir = TempDir::new().unwrap();
    let todograph = dir.path().join(".agents/todograph");
    assert!(GraphStore::init(&todograph).unwrap());
    assert_eq!(
        fs::read_to_string(todograph.join(".gitignore")).unwrap(),
        "/.lock\n"
    );
    assert!(todograph.join(".lock").is_file());
    fs::write(
        todograph.join("config.toml"),
        "max_description_chars = 10\n",
    )
    .unwrap();
    assert!(!GraphStore::init(&todograph).unwrap());
    assert_eq!(
        fs::read_to_string(todograph.join("config.toml")).unwrap(),
        "max_description_chars = 10\n"
    );
    assert_eq!(
        GraphStore::load(&todograph)
            .unwrap()
            .config()
            .max_description_chars,
        10
    );

    assert_eq!(
        find_workspace_dir(&dir.path().join("a/b/c")).unwrap(),
        Some(todograph.clone())
    );
    let bare = TempDir::new().unwrap();
    assert_eq!(find_workspace_dir(bare.path()).unwrap(), None);
}

#[test]
fn reload_and_remove_recompute_from_one_file() {
    let (_workspace, todograph) = workspace();
    let mut store = GraphStore::load(&todograph).unwrap();
    create(&mut store, "a");
    assert!(store.get("late").is_none());

    // A file that appeared after `load` is indexed by a single-file re-parse.
    write_md(&todograph, "late", &valid_md("late", "deps: [a]\n"));
    store.reload_file(&todograph.join("late.md")).unwrap();
    assert_eq!(store.get("late").map(|meta| meta.id.as_str()), Some("late"));
    assert!(
        store
            .diagnostics()
            .iter()
            .all(|diagnostic| diagnostic.file != "late.md")
    );

    // A broken rewrite shows up as diagnostics, without leaving the graph stale.
    write_md(&todograph, "late", "---\n");
    store.reload_file(&todograph.join("late.md")).unwrap();
    assert!(store.get("late").is_none());
    assert_matches(
        |code: &DiagnosticCode| *code == DiagnosticCode::UnclosedFrontmatter,
        &codes(&store),
    );

    // Removing the file drops it from the graph.
    fs::remove_file(todograph.join("late.md")).unwrap();
    store.remove_file(&todograph.join("late.md"));
    assert!(store.get("late").is_none());
    assert!(
        store
            .diagnostics()
            .iter()
            .all(|diagnostic| diagnostic.file != "late.md")
    );

    // Files the scanner ignores are never indexed.
    fs::write(todograph.join(".tmp.late.md"), valid_md("late", "")).unwrap();
    store.reload_file(&todograph.join(".tmp.late.md")).unwrap();
    assert!(store.get("late").is_none());
}
