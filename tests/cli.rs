//! Integration tests of the binary: usage handling that needs no workspace, plus end-to-end
//! drives of `main` against a real temporary workspace. Store internals are covered in
//! `store.rs` and are not repeated here.

use std::{
    fs,
    io::Write as _,
    path::Path,
    process::{Command, Stdio},
};

use serde_json::{Value, json};

/// Runs the binary with `args`.
fn run(args: &[&str]) -> (Option<i32>, String, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_todograph"))
        .args(args)
        .output()
        .expect("the binary runs");
    (
        output.status.code(),
        String::from_utf8(output.stdout).expect("stdout is UTF-8"),
        String::from_utf8(output.stderr).expect("stderr is UTF-8"),
    )
}

#[test]
fn help_and_version_exit_zero() {
    for args in [
        vec!["--help"],
        vec!["-h"],
        vec!["help"],
        vec!["graph", "--help"],
        vec!["--json", "graph", "--help"],
    ] {
        let (code, stdout, stderr) = run(&args);
        assert_eq!(code, Some(0), "args: {args:?}");
        assert!(stdout.contains("Usage:"), "args: {args:?}");
        assert!(stderr.is_empty(), "args: {args:?}");
    }
    for args in [vec!["--version"], vec!["-V"]] {
        let (code, stdout, stderr) = run(&args);
        assert_eq!(code, Some(0), "args: {args:?}");
        assert!(stdout.starts_with("todograph "), "args: {args:?}");
        assert!(stderr.is_empty(), "args: {args:?}");
    }
}

#[test]
fn usage_errors_exit_two() {
    // Missing arguments, unknown values and conflicting flags.
    for args in [
        vec!["no-such-command"],
        vec!["list", "--all", "--status", "open"],
        vec!["update", "a", "--assignee", "me", "--clear-assignee"],
        vec!["create", "a", "-d", "s", "--priority", "9"],
        vec!["graph", "--format", "bogus"],
        vec!["show"],
    ] {
        let (code, stdout, stderr) = run(&args);
        assert_eq!(code, Some(2), "args: {args:?}");
        assert_eq!(stdout, "", "args: {args:?}");
        assert!(stderr.contains("error:"), "args: {args:?}");
    }
    // No subcommand at all prints the help on stderr instead of an error.
    let (code, stdout, stderr) = run(&[]);
    assert_eq!(code, Some(2));
    assert_eq!(stdout, "");
    assert!(stderr.contains("Usage:"));
}

/// Runs the binary with `--dir project` so the tests need no working directory.
fn run_in(project: &Path, args: &[&str]) -> (Option<i32>, String, String) {
    let mut full = vec!["--dir"];
    let dir = project.to_string_lossy().into_owned();
    full.push(dir.as_str());
    full.extend_from_slice(args);
    run(&full)
}

/// Runs the binary with `args` and the supplied stdin bytes.
fn run_with_stdin(args: &[&str], input: &str) -> (Option<i32>, String, String) {
    let mut child = Command::new(env!("CARGO_BIN_EXE_todograph"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn the binary");
    child
        .stdin
        .take()
        .expect("piped stdin")
        .write_all(input.as_bytes())
        .expect("write stdin");
    let output = child.wait_with_output().expect("wait for the binary");
    (
        output.status.code(),
        String::from_utf8(output.stdout).expect("stdout is UTF-8"),
        String::from_utf8(output.stderr).expect("stderr is UTF-8"),
    )
}

/// Runs the binary with `--json --dir project` and returns the parsed stdout object.
fn run_json(project: &Path, args: &[&str]) -> Value {
    let mut full = vec!["--json"];
    full.extend_from_slice(args);
    let (code, stdout, stderr) = run_in(project, &full);
    assert_eq!(code, Some(0), "args: {args:?}; stderr: {stderr}");
    serde_json::from_str(&stdout).unwrap_or_else(|error| panic!("stdout: {stdout}: {error}"))
}

/// A fresh initialized workspace; `.agents/todograph` sits inside.
fn initialized() -> (tempfile::TempDir, std::path::PathBuf) {
    let project = tempfile::tempdir().expect("tempdir");
    let workspace = project.path().join(".agents/todograph");
    let (code, _, stderr) = run_in(project.path(), &["init"]);
    assert_eq!(code, Some(0), "{stderr}");
    (project, workspace)
}

/// Creates a todo in `project`, failing the test on error.
fn create(project: &Path, args: &[&str]) {
    let mut full = vec!["create"];
    full.extend_from_slice(args);
    let (code, stdout, stderr) = run_in(project, &full);
    assert_eq!(code, Some(0), "stdout: {stdout}; stderr: {stderr}");
}

#[test]
fn init_creates_config_and_second_init_reports_existing() {
    let (project, workspace) = initialized();
    assert!(workspace.join("config.toml").is_file());

    let (code, stdout, stderr) = run_in(project.path(), &["init"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.starts_with("Already initialized: "), "{stdout}");

    let json = run_json(project.path(), &["init"]);
    assert_eq!(json["created"], Value::from(false));
    assert_eq!(
        json["dir"],
        Value::from(workspace.to_string_lossy().into_owned())
    );
}

#[test]
fn pick_claims_ready_todos_as_in_progress() {
    let (project, _workspace) = initialized();
    create(project.path(), &["a", "-d", "first"]);
    create(project.path(), &["b", "-d", "blocked", "--deps", "a"]);

    let json = run_json(project.path(), &["pick"]);
    let picked = json["picked"].as_array().expect("picked is a list");
    assert_eq!(picked.len(), 1);
    assert_eq!(picked[0]["meta"]["id"], "a");
    assert_eq!(picked[0]["meta"]["status"], "in_progress");
    assert_eq!(json["issues"], Value::from(0));

    // Claimed todos are no longer pickable.
    let json = run_json(project.path(), &["pick"]);
    assert_eq!(json["picked"].as_array().unwrap().len(), 0);
}

#[test]
fn explicit_pick_and_unpick_note_flow_through_the_cli() {
    let (project, _workspace) = initialized();
    create(project.path(), &["a", "-d", "work", "--body", "base"]);

    let json = run_json(project.path(), &["pick", "--ids", "a", "--assignee", "ada"]);
    assert_eq!(json["picked"][0]["meta"]["status"], "in_progress");
    assert_eq!(json["picked"][0]["meta"]["assignee"], "ada");

    for args in [
        &["update", "a", "--assignee", "other"][..],
        &["update", "a", "--status", "open"][..],
    ] {
        let (code, _, stderr) = run_in(project.path(), args);
        assert_eq!(code, Some(1), "args: {args:?}");
        assert!(stderr.contains("already_claimed"), "{stderr}");
    }
    let json = run_json(project.path(), &["show", "a"]);
    assert_eq!(json["todos"][0]["meta"]["assignee"], "ada");
    assert_eq!(json["todos"][0]["meta"]["status"], "in_progress");

    let json = run_json(project.path(), &["unpick", "a", "--note", "\npaused\n"]);
    assert_eq!(json["unpicked"][0]["status"], "open");
    assert_eq!(json["unpicked"][0]["assignee"], Value::Null);
    let json = run_json(project.path(), &["show", "a"]);
    assert_eq!(json["todos"][0]["body"], "base\npaused\n");
}

#[test]
fn body_and_note_files_resolve_at_execution_including_stdin() {
    let (project, _workspace) = initialized();
    let body = project.path().join("body.md");
    fs::write(&body, "from file").expect("write body");
    create(project.path(), &[
        "a",
        "-d",
        "work",
        "--body-file",
        body.to_str().expect("UTF-8 path"),
    ]);
    let json = run_json(project.path(), &["show", "a"]);
    assert_eq!(json["todos"][0]["body"], "from file");

    fs::write(&body, "replacement").expect("write replacement");
    let (code, _, stderr) = run_in(project.path(), &[
        "update",
        "a",
        "--body-file",
        body.to_str().expect("UTF-8 path"),
    ]);
    assert_eq!(code, Some(0), "{stderr}");
    fs::write(&body, "\nappended\n").expect("write append");
    let (code, _, stderr) = run_in(project.path(), &[
        "update",
        "a",
        "--append-body-file",
        body.to_str().expect("UTF-8 path"),
    ]);
    assert_eq!(code, Some(0), "{stderr}");
    let json = run_json(project.path(), &["show", "a"]);
    assert_eq!(json["todos"][0]["body"], "replacement\nappended\n");

    let dir = project.path().to_string_lossy().into_owned();
    let (code, _, stderr) = run_with_stdin(
        &[
            "--dir",
            &dir,
            "create",
            "b",
            "-d",
            "stdin",
            "--body-file",
            "-",
        ],
        "stdin body\n",
    );
    assert_eq!(code, Some(0), "{stderr}");
    let json = run_json(project.path(), &["show", "b"]);
    assert_eq!(json["todos"][0]["body"], "stdin body\n");

    let (code, _, stderr) = run_in(project.path(), &["pick", "--ids", "b"]);
    assert_eq!(code, Some(0), "{stderr}");
    let (code, _, stderr) = run_with_stdin(
        &["--dir", &dir, "unpick", "b", "--note-file", "-"],
        "\nnote from stdin",
    );
    assert_eq!(code, Some(0), "{stderr}");
    let json = run_json(project.path(), &["show", "b"]);
    assert_eq!(json["todos"][0]["body"], "stdin body\n\nnote from stdin");

    let missing = project.path().join("missing.md");
    let (code, stdout, stderr) = run_in(project.path(), &[
        "update",
        "a",
        "--body-file",
        missing.to_str().expect("UTF-8 path"),
    ]);
    assert_eq!(code, Some(1));
    assert_eq!(stdout, "");
    assert!(stderr.contains("cannot read body file"), "{stderr}");
    assert!(stderr.contains("missing.md"), "{stderr}");
}

#[test]
fn done_lists_unlocked_by_type() {
    let (project, _workspace) = initialized();
    create(project.path(), &["a", "-d", "work"]);
    create(project.path(), &["b", "-d", "task", "--deps", "a"]);
    create(project.path(), &[
        "c", "-d", "decision", "--deps", "a", "--type", "decision",
    ]);
    create(project.path(), &[
        "d",
        "-d",
        "milestone",
        "--deps",
        "a",
        "--type",
        "milestone",
    ]);

    let json = run_json(project.path(), &["done", "a"]);
    assert_eq!(json["completed"][0]["id"], "a");
    assert_eq!(json["completed"][0]["status"], "done");
    let ids = |key: &str| {
        json["unlocked"][key]
            .as_array()
            .unwrap_or_else(|| panic!("unlocked.{key} is a list"))
            .iter()
            .map(|todo| todo["id"].clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(ids("tasks"), [Value::from("b")]);
    assert_eq!(ids("decisions"), [Value::from("c")]);
    assert_eq!(ids("milestones"), [Value::from("d")]);
    assert_eq!(json["issues"], Value::from(0));
}

#[test]
fn split_reports_kept_created_and_rewired() {
    let (project, _workspace) = initialized();
    create(project.path(), &["orig", "-d", "too big task"]);
    create(project.path(), &["dep", "-d", "wrap up", "--deps", "orig"]);

    // Human output: what became done, the created chain and the re-wired dependents. An empty
    // `<id>` generates the next free name, here `orig-3` because `orig-2` is taken.
    let (code, stdout, stderr) = run_in(project.path(), &[
        "split",
        "orig",
        "--keep",
        "first half done",
        "--new",
        "orig-2",
        "second half",
        "--new",
        "",
        "third part",
    ]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(
        stdout.contains("Done (kept part): orig: first half done\n"),
        "{stdout}"
    );
    assert!(stdout.contains("Created orig-2: second half\n"), "{stdout}");
    assert!(stdout.contains("Created orig-3: third part\n"), "{stdout}");
    assert!(stdout.contains("Rewired dependents: dep\n"), "{stdout}");

    // JSON output mirrors the outcome plus `issues`; the dependent moved to the chain's tail.
    let (project, _workspace) = initialized();
    create(project.path(), &["orig", "-d", "too big task"]);
    create(project.path(), &["dep", "-d", "wrap up", "--deps", "orig"]);
    let json = run_json(project.path(), &[
        "split", "orig", "--new", "next", "continue",
    ]);
    assert_eq!(json["kept"]["id"], "orig");
    assert_eq!(json["kept"]["status"], "done");
    assert_eq!(json["created"].as_array().map(Vec::len), Some(1));
    assert_eq!(json["created"][0]["id"], "next");
    assert_eq!(json["created"][0]["deps"], json!(["orig"]));
    assert_eq!(json["rewired"], json!(["dep"]));
    assert_eq!(json["issues"], Value::from(0));

    // The dependent waits on the tail now, and `orig` left the active list.
    let json = run_json(project.path(), &["show", "dep"]);
    assert_eq!(json["todos"][0]["meta"]["deps"], json!(["next"]));
    let json = run_json(project.path(), &["list", "--all"]);
    let orig = json["todos"]
        .as_array()
        .unwrap()
        .iter()
        .find(|todo| todo["meta"]["id"] == "orig")
        .cloned()
        .unwrap();
    assert_eq!(orig["meta"]["status"], "done");
    assert_eq!(orig["ready"], Value::from(false));
}

#[test]
fn list_limit_truncates_both_output_forms() {
    let (project, _workspace) = initialized();
    create(project.path(), &["a", "-d", "first"]);
    create(project.path(), &["b", "-d", "second"]);
    create(project.path(), &["c", "-d", "third"]);

    let (code, stdout, stderr) = run_in(project.path(), &["list", "--limit", "2"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("a  open"), "{stdout}");
    assert!(stdout.contains("b  open"), "{stdout}");
    assert!(!stdout.contains("c  open"), "{stdout}");
    assert!(
        stdout.contains("... and 1 more (raise --limit)"),
        "{stdout}"
    );

    let json = run_json(project.path(), &["list", "--limit", "2"]);
    assert_eq!(json["todos"].as_array().unwrap().len(), 2);
    assert_eq!(json["total"], Value::from(3));
    assert_eq!(json["truncated"], Value::from(true));

    // `--limit 0` is unlimited, like an omitted flag.
    let json = run_json(project.path(), &["list", "--limit", "0"]);
    assert_eq!(json["todos"].as_array().unwrap().len(), 3);
    assert_eq!(json["truncated"], Value::from(false));
}

#[test]
fn unpick_and_done_echo_every_skipped_id() {
    let (project, _workspace) = initialized();
    create(project.path(), &["a", "-d", "work"]);
    create(project.path(), &["b", "-d", "more"]);

    // Both output forms name each skipped id with its reason.
    let (code, stdout, stderr) = run_in(project.path(), &["unpick", "a", "ghost"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains("Nothing to unpick."), "{stdout}");
    assert!(
        stdout.contains("skipped a: not_in_progress\nskipped ghost: not_found"),
        "{stdout}"
    );
    let json = run_json(project.path(), &["unpick", "a", "ghost"]);
    assert_eq!(
        json["skipped"],
        json!([
            {"id": "a", "reason": "not_in_progress"},
            {"id": "ghost", "reason": "not_found"}
        ])
    );

    let (code, _, stderr) = run_in(project.path(), &["done", "a"]);
    assert_eq!(code, Some(0), "{stderr}");
    let (code, stdout, stderr) = run_in(project.path(), &["done", "a"]);
    assert_eq!(code, Some(0), "{stdout}{stderr}");
    assert!(stdout.contains("Nothing completed."), "{stdout}");
    assert!(stdout.contains("skipped a: already_done"), "{stdout}");
    let json = run_json(project.path(), &["done", "a"]);
    assert_eq!(
        json["skipped"],
        json!([{"id": "a", "reason": "already_done"}])
    );
}

#[test]
fn graph_focus_on_excluded_todos_names_the_status() {
    let (project, _workspace) = initialized();
    create(project.path(), &["a", "-d", "work"]);
    let (code, _, stderr) = run_in(project.path(), &["done", "a"]);
    assert_eq!(code, Some(0), "{stderr}");

    let (code, stdout, stderr) = run_in(project.path(), &["graph", "--focus", "a"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert_eq!(stdout, "", "{stdout}");
    assert!(
        stderr.contains("todograph error[invalid_request]"),
        "{stderr}"
    );
    assert!(
        stderr.contains("todo `a` is done; done and cancelled todos are excluded"),
        "{stderr}"
    );

    // A truly unknown id keeps the `not_found` code.
    let (code, _, stderr) = run_in(project.path(), &["graph", "--focus", "ghost"]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("todograph error[not_found]"), "{stderr}");
}

#[test]
fn split_rejections_exit_with_stable_codes() {
    let (project, _workspace) = initialized();
    create(project.path(), &["orig", "-d", "work"]);

    // A missing `--new` is a usage error.
    let (code, stdout, stderr) = run_in(project.path(), &["split", "orig"]);
    assert_eq!(code, Some(2));
    assert_eq!(stdout, "");
    assert!(stderr.contains("error:"), "{stderr}");

    // Unknown id and over-long descriptions exit 1 with their store codes.
    let (code, _, stderr) = run_in(project.path(), &[
        "--json", "split", "nope", "--new", "a", "x",
    ]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("\"not_found\""), "{stderr}");

    let long = "x".repeat(161);
    let (code, _, stderr) = run_in(project.path(), &[
        "split",
        "orig",
        "--keep",
        long.as_str(),
        "--new",
        "a",
        "x",
    ]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("description_too_long"), "{stderr}");
    // Nothing was written by the rejected splits.
    let (code, stdout, stderr) = run_in(project.path(), &["show", "orig"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("description: work\n"), "{stdout}");
}

#[test]
fn doctor_exits_one_and_json_carries_issue_count_on_errors() {
    let (project, workspace) = initialized();
    create(project.path(), &["a", "-d", "work"]);
    fs::write(workspace.join("bad.md"), "no frontmatter here\n").expect("write");

    let json = run_json(project.path(), &["list"]);
    assert_eq!(json["todos"].as_array().unwrap().len(), 1);
    assert!(json["issues"].as_u64().unwrap() > 0, "issues: {json}");

    let (code, stdout, stderr) = run_in(project.path(), &["--json", "doctor"]);
    assert_eq!(code, Some(1), "{stderr}");
    let json: Value = serde_json::from_str(&stdout).expect("doctor json");
    let diagnostics = json["diagnostics"].as_array().expect("diagnostics");
    assert!(
        diagnostics.iter().any(|entry| entry["severity"] == "error"),
        "{json}"
    );

    let (code, stdout, stderr) = run_in(project.path(), &["doctor"]);
    assert_eq!(code, Some(1), "{stdout}{stderr}");
    assert!(stdout.contains("bad.md"), "{stdout}");
}

#[test]
fn graph_renders_the_head_unless_full() {
    let (project, workspace) = initialized();
    for index in 0..35 {
        let id = format!("t{index:02}");
        fs::write(
            workspace.join(format!("{id}.md")),
            format!(
                "---\nid: {id}\ndescription: {id} work\ncreated_at: \
                 2025-01-01T00:00:00Z\nupdated_at: 2025-01-01T00:00:00Z\n---\n"
            ),
        )
        .expect("write todo");
    }

    // The head is the first 30 nodes in wave order; the rest is counted.
    let (code, stdout, stderr) = run_in(project.path(), &["graph"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("- [P2] t29 - t29 work\n"), "{stdout}");
    assert!(!stdout.contains("t30"), "{stdout}");
    assert!(stdout.ends_with("... and 5 more (`--full`)\n"), "{stdout}");

    let (code, stdout, stderr) = run_in(project.path(), &["graph", "--full"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert!(stdout.contains("- [P2] t34 - t34 work\n"), "{stdout}");
    assert!(!stdout.contains("--full"), "{stdout}");

    let json = run_json(project.path(), &["graph", "--format", "json"]);
    assert_eq!(json["graph"]["hidden_nodes"], Value::from(5));
    let json = run_json(project.path(), &["graph", "--format", "json", "--full"]);
    assert_eq!(json["graph"]["hidden_nodes"], Value::from(0));
}

#[test]
fn store_errors_exit_one_with_stable_codes() {
    // A directory without `.agents/todograph` is not a workspace.
    let project = tempfile::tempdir().expect("tempdir");
    let (code, stdout, stderr) = run_in(project.path(), &["list"]);
    assert_eq!(code, Some(1));
    assert_eq!(stdout, "");
    assert!(
        stderr.starts_with("todograph error[not_initialized]"),
        "{stderr}"
    );

    let (code, _, stderr) = run_in(project.path(), &["--json", "list"]);
    assert_eq!(code, Some(1));
    let json: Value = serde_json::from_str(&stderr).expect("error json");
    assert_eq!(json["error"]["code"], Value::from("not_initialized"));

    let (project, _workspace) = initialized();
    let (code, stdout, stderr) = run_in(project.path(), &["show", "no-such-id"]);
    assert_eq!(code, Some(1));
    assert_eq!(stdout, "");
    assert!(stderr.starts_with("todograph error[not_found]"), "{stderr}");
}
