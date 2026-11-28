//! Automatic workspace discovery against real Git linked worktrees.

use std::{
    fs,
    path::Path,
    process::{Command, Stdio},
};

use serde_json::Value;
use todograph::{
    mcp,
    model::TodoStatus,
    store::{CreateInput, GraphStore},
};

struct Repo {
    root: tempfile::TempDir,
    main: std::path::PathBuf,
    linked: std::path::PathBuf,
}

fn git(dir: &Path, args: &[&str]) {
    let output = Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn linked_repo() -> Option<Repo> {
    if Command::new("git").arg("--version").output().is_err() {
        return None;
    }
    let root = tempfile::tempdir().expect("temp repo root");
    let main = root.path().join("main");
    let linked = root.path().join("linked");
    fs::create_dir(&main).expect("main directory");
    git(&main, &["init", "-q"]);
    git(&main, &["config", "user.name", "Test"]);
    git(&main, &["config", "user.email", "test@example.com"]);
    fs::write(main.join("tracked"), "base\n").expect("tracked file");
    git(&main, &["add", "tracked"]);
    git(&main, &["commit", "-qm", "base"]);
    git(&main, &[
        "worktree",
        "add",
        "-q",
        "--detach",
        linked.to_str()?,
    ]);
    Some(Repo { root, main, linked })
}

fn create(workspace: &Path, id: &str) {
    let mut store = GraphStore::load(workspace).expect("load workspace");
    store
        .create(CreateInput {
            id: id.to_owned(),
            description: format!("{id} work"),
            ..CreateInput::default()
        })
        .expect("create todo");
}

fn run(cwd: &Path, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_todograph"))
        .current_dir(cwd)
        .args(args)
        .output()
        .expect("run todograph")
}

#[test]
fn cli_and_mcp_resolve_the_main_workspace_from_a_linked_worktree() {
    let Some(repo) = linked_repo() else { return };
    let main_workspace = fs::canonicalize(&repo.main)
        .expect("canonical main worktree")
        .join(".agents/todograph");
    let linked_workspace = repo.linked.join(".agents/todograph");
    GraphStore::init(&main_workspace).expect("main init");
    GraphStore::init(&linked_workspace).expect("decoy init");
    create(&main_workspace, "main-task");
    create(&linked_workspace, "linked-task");
    let nested = repo.linked.join("nested/deeper");
    fs::create_dir_all(&nested).expect("nested directory");

    let output = run(&nested, &["--json", "list"]);
    assert!(output.status.success(), "{output:?}");
    let list: Value = serde_json::from_slice(&output.stdout).expect("list json");
    assert_eq!(list["todos"][0]["meta"]["id"], "main-task");
    assert_eq!(list["todos"].as_array().map(Vec::len), Some(1));

    let output = run(&nested, &["create", "shared", "-d", "shared work"]);
    assert!(output.status.success(), "{output:?}");
    assert!(main_workspace.join("shared.md").is_file());
    assert!(!linked_workspace.join("shared.md").exists());

    assert_eq!(mcp::resolve_dir(&nested, None).unwrap(), main_workspace);
    assert_eq!(
        mcp::resolve_dir(&nested, Some(&repo.linked)).unwrap(),
        linked_workspace
    );

    // Explicit `--dir` remains an exact project override, even inside a linked worktree.
    let output = run(&nested, &[
        "--dir",
        repo.linked.to_str().unwrap(),
        "--json",
        "list",
    ]);
    assert!(output.status.success(), "{output:?}");
    let list: Value = serde_json::from_slice(&output.stdout).expect("override json");
    assert_eq!(list["todos"][0]["meta"]["id"], "linked-task");
    assert_eq!(list["todos"].as_array().map(Vec::len), Some(1));
}

#[test]
fn automatic_init_in_a_linked_worktree_initializes_the_main_workspace() {
    let Some(repo) = linked_repo() else { return };
    let nested = repo.linked.join("nested");
    fs::create_dir(&nested).expect("nested directory");

    let output = run(&nested, &["--json", "init"]);
    assert!(output.status.success(), "{output:?}");
    assert!(repo.main.join(".agents/todograph/config.toml").is_file());
    assert!(!repo.linked.join(".agents").exists());
    assert_eq!(
        mcp::resolve_dir(&nested, None).unwrap(),
        fs::canonicalize(&repo.main)
            .expect("canonical main worktree")
            .join(".agents/todograph")
    );
}

#[test]
fn linked_worktree_claims_are_shared_and_process_locked() {
    let Some(repo) = linked_repo() else { return };
    let main_workspace = repo.main.join(".agents/todograph");
    GraphStore::init(&main_workspace).expect("main init");
    create(&main_workspace, "shared");

    let spawn_claim = |cwd: &Path, assignee: &str| {
        Command::new(env!("CARGO_BIN_EXE_todograph"))
            .current_dir(cwd)
            .args(["pick", "--ids", "shared", "--assignee", assignee])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn claim")
    };
    let main = spawn_claim(&repo.main, "main-lane");
    let linked = spawn_claim(&repo.linked, "linked-lane");
    let main = main.wait_with_output().expect("main claim output");
    let linked = linked.wait_with_output().expect("linked claim output");
    assert_eq!(
        [main.status.success(), linked.status.success()]
            .into_iter()
            .filter(|success| *success)
            .count(),
        1,
        "main: {main:?}; linked: {linked:?}"
    );
    let loser = if main.status.success() { &linked } else { &main };
    assert!(
        String::from_utf8_lossy(&loser.stderr).contains("already_claimed"),
        "loser: {loser:?}"
    );

    let store = GraphStore::load(&main_workspace).expect("load claimed workspace");
    let claimed = store.get("shared").expect("claimed todo");
    assert_eq!(claimed.status, TodoStatus::InProgress);
    let winner = if main.status.success() { "main-lane" } else { "linked-lane" };
    assert_eq!(claimed.assignee.as_deref(), Some(winner));
    assert!(!repo.linked.join(".agents/todograph").exists());

    // A worktree created after the claim reads it without a Git commit publishing the state.
    let later = repo.root.path().join("later");
    git(&repo.main, &[
        "worktree",
        "add",
        "-q",
        "--detach",
        later.to_str().expect("UTF-8 worktree path"),
    ]);
    let output = run(&later, &["--json", "show", "shared"]);
    assert!(output.status.success(), "{output:?}");
    let shown: Value = serde_json::from_slice(&output.stdout).expect("show json");
    assert_eq!(shown["todos"][0]["meta"]["status"], "in_progress");
    assert_eq!(shown["todos"][0]["meta"]["assignee"], winner);
}

#[test]
fn linked_worktree_discovery_uses_metadata_without_git() {
    let Some(repo) = linked_repo() else { return };
    let main_workspace = repo.main.join(".agents/todograph");
    let linked_workspace = repo.linked.join(".agents/todograph");
    GraphStore::init(&main_workspace).expect("main init");
    GraphStore::init(&linked_workspace).expect("decoy init");
    create(&main_workspace, "main-task");
    create(&linked_workspace, "private-task");

    let output = Command::new(env!("CARGO_BIN_EXE_todograph"))
        .current_dir(&repo.linked)
        .env("PATH", "")
        .args(["--json", "list"])
        .output()
        .expect("run without git");
    assert!(output.status.success(), "{output:?}");
    let list: Value = serde_json::from_slice(&output.stdout).expect("list json");
    assert_eq!(list["todos"][0]["meta"]["id"], "main-task");
    assert_eq!(list["todos"].as_array().map(Vec::len), Some(1));
}

#[test]
fn unresolvable_linked_worktree_metadata_is_an_explicit_error() {
    let root = tempfile::tempdir().expect("tempdir");
    let linked = root.path().join("linked");
    let admin = root.path().join("custom-git/worktrees/lane");
    fs::create_dir_all(&admin).expect("worktree admin");
    fs::create_dir(&linked).expect("linked root");
    fs::write(admin.join("commondir"), "../..\n").expect("commondir");
    fs::write(
        linked.join(".git"),
        format!("gitdir: {}\n", admin.display()),
    )
    .expect("git marker");

    let output = Command::new(env!("CARGO_BIN_EXE_todograph"))
        .current_dir(&linked)
        .env("PATH", "")
        .arg("list")
        .output()
        .expect("run without git");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("workspace_resolution"), "{stderr}");
    assert!(stderr.contains("--dir"), "{stderr}");
}

#[test]
fn missing_linked_worktree_commondir_is_an_explicit_error() {
    let root = tempfile::tempdir().expect("tempdir");
    let linked = root.path().join("linked");
    let admin = root.path().join("main/.git/worktrees/lane");
    fs::create_dir_all(&admin).expect("worktree admin");
    fs::create_dir(&linked).expect("linked root");
    fs::write(
        linked.join(".git"),
        format!("gitdir: {}\n", admin.display()),
    )
    .expect("git marker");

    let output = Command::new(env!("CARGO_BIN_EXE_todograph"))
        .current_dir(&linked)
        .env("PATH", "")
        .arg("list")
        .output()
        .expect("run without git");
    assert_eq!(output.status.code(), Some(1), "{output:?}");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("workspace_resolution"), "{stderr}");
    assert!(stderr.contains("commondir"), "{stderr}");
    assert!(!linked.join(".agents/todograph").exists());
}

#[test]
fn automatic_discovery_works_without_git() {
    let project = tempfile::tempdir().expect("temp project");
    let output = Command::new(env!("CARGO_BIN_EXE_todograph"))
        .current_dir(project.path())
        .env("PATH", "")
        .args(["init"])
        .output()
        .expect("run without git");
    assert!(output.status.success(), "{output:?}");
    let output = Command::new(env!("CARGO_BIN_EXE_todograph"))
        .current_dir(project.path())
        .env("PATH", "")
        .args(["create", "a", "-d", "work"])
        .output()
        .expect("create without git");
    assert!(output.status.success(), "{output:?}");
    assert!(project.path().join(".agents/todograph/a.md").is_file());
}
