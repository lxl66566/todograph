//! Integration tests of `GraphStore::split`: the happy path with downstream re-wiring, the id
//! generation rules and the validation matrix that leaves the workspace untouched.

use std::{
    fs,
    path::{Path, PathBuf},
};

use tempfile::TempDir;
use todograph::{
    model::{Priority, TodoStatus, TodoType},
    store::{GraphStore, ListFilter, NewTodo, SplitInput},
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

fn read_md(todograph: &Path, id: &str) -> String {
    fs::read_to_string(todograph.join(format!("{id}.md"))).unwrap()
}

fn new_todo(id: Option<&str>, description: &str) -> NewTodo {
    NewTodo {
        id: id.map(ToString::to_string),
        description: description.to_owned(),
    }
}

/// The fixture: an in-progress original with metadata to inherit, an active dependent and a
/// done one. The dependent depends on `other` first, so the re-wired position is checkable.
fn fixture(todograph: &Path) {
    write_md(
        todograph,
        "orig",
        "---\nid: orig\ndescription: too big task\nstatus: in_progress\npriority: 1\ntype: \
         task\ntags: [api]\nassignee: me\ndeps: []\ncreated_at: 2025-01-01T00:00:00Z\nupdated_at: \
         2025-01-01T00:00:00Z\n---\nbody of orig\n",
    );
    write_md(
        todograph,
        "milestone",
        "---\nid: milestone\ndescription: wrap up\ntype: milestone\ndeps: [other, \
         orig]\ncreated_at: 2025-01-01T00:00:00Z\nupdated_at: 2025-01-01T00:00:00Z\n---\nbody of \
         milestone\n",
    );
    write_md(
        todograph,
        "other",
        "---\nid: other\ndescription: other work\ncreated_at: 2025-01-01T00:00:00Z\nupdated_at: \
         2025-01-01T00:00:00Z\n---\n",
    );
    write_md(
        todograph,
        "closed",
        "---\nid: closed\ndescription: already consumed\nstatus: done\ndeps: [orig]\ncreated_at: \
         2025-01-01T00:00:00Z\nupdated_at: 2025-01-01T00:00:00Z\ndone_at: \
         2025-01-02T00:00:00Z\n---\n",
    );
}

#[test]
fn split_marks_the_original_done_and_rewires_dependents() {
    let (_dir, todograph) = workspace();
    let mut store = open_with(&todograph, fixture);
    let closed_before = read_md(&todograph, "closed");

    let outcome = store
        .split("orig", SplitInput {
            keep: Some("first half is done".to_owned()),
            new: vec![
                new_todo(None, "second half"),
                new_todo(Some("tail-end"), "polish"),
            ],
        })
        .unwrap();

    // The original became the done part with a fresh description and done_at.
    let kept = &outcome.kept;
    assert_eq!(kept.id, "orig");
    assert_eq!(kept.status, TodoStatus::Done);
    assert_eq!(kept.description, "first half is done");
    assert!(kept.done_at.is_some());
    assert_eq!(kept.done_at.as_ref(), Some(&kept.updated_at));
    assert_eq!(kept.priority, Priority::P1);
    assert_eq!(kept.tags, ["api"]);
    assert_eq!(kept.assignee.as_deref(), Some("me"));

    // The chain: the generated id starts at `-2`, each node depends on the previous one.
    let ids = outcome
        .created
        .iter()
        .map(|meta| meta.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["orig-2", "tail-end"]);
    assert_eq!(outcome.created[0].deps, ["orig"]);
    assert_eq!(outcome.created[1].deps, ["orig-2"]);
    for meta in &outcome.created {
        assert_eq!(meta.status, TodoStatus::Open);
        assert_eq!(meta.priority, Priority::P1);
        assert_eq!(meta.ty, TodoType::Task);
        assert_eq!(meta.tags, ["api"]);
        assert_eq!(meta.assignee.as_deref(), Some("me"));
        assert_eq!(meta.created_at, meta.updated_at);
    }

    // Only the active dependent was re-wired, at the same position of its deps.
    assert_eq!(outcome.rewired, ["milestone"]);
    let milestone = read_md(&todograph, "milestone");
    assert!(
        milestone.contains("deps: [other, tail-end]\n"),
        "the dependency moved to the tail at the same position: {milestone}"
    );
    assert!(milestone.contains("body of milestone\n"));
    assert_eq!(read_md(&todograph, "closed"), closed_before);
    assert!(read_md(&todograph, "orig").contains("body of orig\n"));

    // Nothing unlocks: the milestone still waits on the tail of the chain, and the doctor is
    // clean.
    assert!(store.get("orig").is_none());
    assert!(store.get("tail-end").is_some());
    assert_eq!(store.diagnostics().len(), 0);
    let listed = store.list(&ListFilter::default());
    let milestone = listed
        .todos
        .iter()
        .find(|t| t.meta.id == "milestone")
        .unwrap();
    assert!(!milestone.ready);
    assert_eq!(milestone.blocked_by, ["other", "tail-end"]);
}

#[test]
fn split_without_keep_preserves_the_original_description() {
    let (_dir, todograph) = workspace();
    let mut store = open_with(&todograph, fixture);

    let outcome = store
        .split("orig", SplitInput {
            keep: None,
            new: vec![new_todo(None, "continue")],
        })
        .unwrap();
    assert_eq!(outcome.kept.description, "too big task");
}

#[test]
fn generated_ids_skip_taken_names() {
    let (_dir, todograph) = workspace();
    // `orig-2` and `orig-3` exist on disk already, so generation starts at `orig-4`.
    let mut store = open_with(&todograph, |todograph| {
        fixture(todograph);
        write_md(
            todograph,
            "orig-2",
            "---\nid: orig-2\ndescription: taken\ncreated_at: 2025-01-01T00:00:00Z\nupdated_at: \
             2025-01-01T00:00:00Z\n---\n",
        );
        write_md(
            todograph,
            "orig-3",
            "---\nid: orig-3\ndescription: taken\nstatus: done\ncreated_at: \
             2025-01-01T00:00:00Z\nupdated_at: 2025-01-01T00:00:00Z\ndone_at: \
             2025-01-02T00:00:00Z\n---\n",
        );
    });

    let outcome = store
        .split("orig", SplitInput {
            keep: None,
            new: vec![new_todo(None, "a"), new_todo(None, "b")],
        })
        .unwrap();
    let ids = outcome
        .created
        .iter()
        .map(|meta| meta.id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["orig-4", "orig-5"]);
}

/// The names of every file of the workspace, with their content: two equal snapshots mean nothing
/// was written.
fn snapshot(todograph: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    for entry in fs::read_dir(todograph).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        files.push((name, fs::read_to_string(&path).unwrap_or_default()));
    }
    files.sort();
    files
}

#[test]
fn rejected_splits_write_nothing() {
    let long = "x".repeat(161);
    let long_too = "y".repeat(161);
    for (id, input, expected) in [
        // Explicit id of a new todo that exists on disk.
        (
            "orig",
            SplitInput {
                keep: None,
                new: vec![new_todo(Some("closed"), "x")],
            },
            "already_exists",
        ),
        // Unknown original.
        (
            "missing",
            SplitInput {
                keep: None,
                new: vec![new_todo(None, "x")],
            },
            "not_found",
        ),
        // Over-long kept description.
        (
            "orig",
            SplitInput {
                keep: Some(long),
                new: vec![new_todo(None, "x")],
            },
            "description_too_long",
        ),
        // Over-long new description.
        (
            "orig",
            SplitInput {
                keep: None,
                new: vec![new_todo(None, &long_too)],
            },
            "description_too_long",
        ),
        // Empty chain.
        (
            "orig",
            SplitInput {
                keep: None,
                new: vec![],
            },
            "invalid_request",
        ),
        // Invalid explicit id.
        (
            "orig",
            SplitInput {
                keep: None,
                new: vec![new_todo(Some("Bad ID"), "x")],
            },
            "invalid_id",
        ),
    ] {
        let (_dir, todograph) = workspace();
        let mut store = open_with(&todograph, fixture);
        let before = snapshot(&todograph);
        let err = store.split(id, input).unwrap_err();
        assert_eq!(err.code(), expected, "split of `{id}` failed with: {err}");
        assert_eq!(snapshot(&todograph), before, "split of `{id}` wrote files");
    }

    // Done and cancelled originals are not active either.
    let (_dir, todograph) = workspace();
    let mut store = open_with(&todograph, |todograph| {
        fixture(todograph);
        write_md(
            todograph,
            "cancelled",
            "---\nid: cancelled\ndescription: dead\nstatus: cancelled\ncreated_at: \
             2025-01-01T00:00:00Z\nupdated_at: 2025-01-01T00:00:00Z\n---\n",
        );
    });
    for id in ["closed", "cancelled"] {
        let before = snapshot(&todograph);
        let err = store
            .split(id, SplitInput {
                keep: None,
                new: vec![new_todo(None, "x")],
            })
            .unwrap_err();
        assert_eq!(err.code(), "not_found", "{id}: {err}");
        assert_eq!(snapshot(&todograph), before);
    }
}

#[test]
fn a_cyclic_original_is_rejected() {
    let (_dir, todograph) = workspace();
    let mut store = open_with(&todograph, |todograph| {
        write_md(
            todograph,
            "loop-a",
            "---\nid: loop-a\ndescription: cyclic\ndeps: [loop-b]\ncreated_at: \
             2025-01-01T00:00:00Z\nupdated_at: 2025-01-01T00:00:00Z\n---\n",
        );
        write_md(
            todograph,
            "loop-b",
            "---\nid: loop-b\ndescription: cyclic\ndeps: [loop-a]\ncreated_at: \
             2025-01-01T00:00:00Z\nupdated_at: 2025-01-01T00:00:00Z\n---\n",
        );
    });
    let before = snapshot(&todograph);
    let err = store
        .split("loop-a", SplitInput {
            keep: None,
            new: vec![new_todo(None, "x")],
        })
        .unwrap_err();
    assert_eq!(err.code(), "invalid_request");
    assert_eq!(snapshot(&todograph), before);
}
