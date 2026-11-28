//! End-to-end stdio session against the real `todograph mcp` binary.

use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};
use todograph::store::GraphStore;

/// Long enough for a cold start, short enough to fail fast on a hang.
const RECV: Duration = Duration::from_secs(5);
/// Long enough for the live store's debounce (100ms) and recovery poll (250ms) in the worst case.
const LIVE: Duration = Duration::from_secs(10);
/// Interval between two probes while waiting for a live reload to surface.
const POLL: Duration = Duration::from_millis(100);

const TOOL_NAMES: [&str; 10] = [
    "todograph_graph",
    "todograph_pick",
    "todograph_unpick",
    "todograph_done",
    "todograph_show",
    "todograph_create",
    "todograph_update",
    "todograph_split",
    "todograph_list",
    "todograph_doctor",
];

/// The first text block of a tool result.
fn text(result: &Value) -> &str {
    result["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_default()
}

/// One JSON-RPC message per line; a reader thread feeds a channel so every wait is bounded. The
/// reader also counts lines that are not JSON-RPC 2.0 frames, for the stdout purity checks.
struct Session {
    child: Child,
    stdin: ChildStdin,
    rx: mpsc::Receiver<Value>,
    bad_lines: Arc<AtomicUsize>,
}

impl Session {
    /// Spawns `todograph mcp --dir <project>`.
    fn spawn(project: &Path) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_todograph"))
            .arg("mcp")
            .arg("--dir")
            .arg(project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn todograph mcp");
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        let (tx, rx) = mpsc::channel();
        let bad_lines = Arc::new(AtomicUsize::new(0));
        let violations = Arc::clone(&bad_lines);
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines() {
                let Ok(line) = line else { break };
                match serde_json::from_str::<Value>(&line) {
                    Ok(value) => {
                        if value.get("jsonrpc") != Some(&json!("2.0")) {
                            violations.fetch_add(1, Ordering::Relaxed);
                        }
                        if tx.send(value).is_err() {
                            break;
                        }
                    },
                    Err(_) => {
                        violations.fetch_add(1, Ordering::Relaxed);
                    },
                }
            }
        });
        Self {
            child,
            stdin,
            rx,
            bad_lines,
        }
    }

    fn send(&mut self, message: &Value) {
        let mut line = message.to_string();
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .expect("write to server");
        self.stdin.flush().expect("flush server stdin");
    }

    /// The next response with the given id; server-initiated messages are skipped.
    fn expect_response(&self, id: u64, timeout: Duration) -> Value {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(!remaining.is_zero(), "no response for request {id}");
            let message = self
                .rx
                .recv_timeout(remaining)
                .unwrap_or_else(|err| panic!("waiting for response {id}: {err}"));
            match message.get("id").and_then(Value::as_u64) {
                Some(response_id) if response_id == id => return message,
                _ => {},
            }
        }
    }

    /// Sends a tool call and returns its response.
    fn call(&mut self, id: u64, name: &str, arguments: &Value) -> Value {
        self.send(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "tools/call",
            "params": {"name": name, "arguments": arguments},
        }));
        self.expect_response(id, RECV)
    }

    /// Panics when the server wrote non-protocol bytes to stdout during this session.
    fn assert_stdout_pure(&self) {
        let bad = self.bad_lines.load(Ordering::Relaxed);
        assert_eq!(bad, 0, "{bad} stdout line(s) were not JSON-RPC 2.0 frames");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A project directory with an initialized `.agents/todograph/`.
fn workspace() -> tempfile::TempDir {
    let project = tempfile::tempdir().expect("temp project");
    let store_dir = project.path().join(".agents/todograph");
    GraphStore::init(&store_dir).expect("init workspace");
    project
}

/// Performs the `initialize` handshake and returns the next unused request id.
fn handshake(session: &mut Session) -> u64 {
    session.send(&json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "integration test", "version": "0"},
        }
    }));
    let initialized = session.expect_response(1, RECV);
    assert_eq!(
        initialized["result"]["serverInfo"]["name"], "todograph",
        "{initialized}"
    );
    session.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
    2
}

/// Polls `todograph_list` until `check` accepts its text, bounded by `timeout`.
fn await_list(
    session: &mut Session,
    id: &mut u64,
    timeout: Duration,
    check: impl Fn(&str) -> bool,
) {
    let deadline = Instant::now() + timeout;
    loop {
        *id += 1;
        let result = session.call(*id, "todograph_list", &json!({}));
        let listing = text(&result);
        if check(listing) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "live reload did not surface in time; last listing:\n{listing}"
        );
        thread::sleep(POLL);
    }
}

#[test]
fn stdio_session_handshake_tools_and_errors() {
    let project = workspace();
    let store_dir = project.path().join(".agents/todograph");
    let mut session = Session::spawn(project.path());
    let mut id = handshake(&mut session);

    // All ten tools are listed with object schemas.
    session.send(&json!({"jsonrpc": "2.0", "id": id, "method": "tools/list", "params": {}}));
    let listed = session.expect_response(id, RECV);
    id += 1;
    let tools = listed["result"]["tools"].as_array().expect("tools array");
    let mut names: Vec<String> = tools
        .iter()
        .map(|tool| tool["name"].as_str().expect("tool name").to_owned())
        .collect();
    names.sort_unstable();
    let mut expected: Vec<String> = TOOL_NAMES.iter().map(ToString::to_string).collect();
    expected.sort_unstable();
    assert_eq!(names, expected);
    for tool in tools {
        assert_eq!(tool["inputSchema"]["type"], "object", "{tool}");
        assert!(tool["inputSchema"].get("properties").is_some(), "{tool}");
        // Wire enums are plain strings: no schema keyword a client may turn into an unquoted
        // value.
        let schema = tool["inputSchema"].to_string();
        for keyword in ["\"$defs\"", "\"$ref\"", "\"anyOf\"", "\"enum\""] {
            assert!(
                !schema.contains(keyword),
                "{} has {keyword}: {schema}",
                tool["name"]
            );
        }
    }

    // Unknown tools are JSON-RPC method-not-found errors.
    let response = session.call(id, "todograph_bogus", &json!({}));
    id += 1;
    assert_eq!(response["error"]["code"], -32601, "{response}");

    // Arguments that do not match the schema become error results, not protocol errors.
    let response = session.call(id, "todograph_pick", &json!({"n": "many"}));
    id += 1;
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(
        text(&response).contains("failed to deserialize"),
        "{response}"
    );

    // Read-only tools answer against an empty workspace.
    let response = session.call(id, "todograph_list", &json!({}));
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let response = session.call(id, "todograph_doctor", &json!({}));
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");

    // A write tool succeeds against the real store and the session stays usable.
    let response = session.call(
        id,
        "todograph_create",
        &json!({"id": "probe", "description": "session probe"}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(text(&response).contains("Created probe"), "{response}");

    // A node type and a multi-line body pass through the wire.
    let response = session.call(
        id,
        "todograph_create",
        &json!({
            "id": "typed",
            "description": "typed probe",
            "type": "decision",
            "body": "# Notes\n\n- first\n- second",
        }),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let file = std::fs::read_to_string(store_dir.join("typed.md")).expect("typed.md");
    assert!(file.contains("\ntype: decision\n"), "{file}");
    assert!(
        file.ends_with("---\n# Notes\n\n- first\n- second"),
        "{file}"
    );
    // The type is validated on the server.
    let response = session.call(
        id,
        "todograph_create",
        &json!({"id": "bad", "description": "d", "type": "epic"}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(
        text(&response).contains("unknown variant `epic`"),
        "{response}"
    );

    session.send(&json!({"jsonrpc": "2.0", "id": id, "method": "ping"}));
    session.expect_response(id, RECV);
    id += 1;
    let response = session.call(id, "todograph_doctor", &json!({}));
    assert_eq!(response["result"]["isError"], false, "{response}");

    session.assert_stdout_pure();
}

#[test]
fn explicit_claims_notes_and_body_appends_flow_through_tools() {
    let project = workspace();
    let store_dir = project.path().join(".agents/todograph");
    let mut session = Session::spawn(project.path());
    let mut id = handshake(&mut session);

    for (todo, ty) in [("decide", "decision"), ("release", "milestone")] {
        let response = session.call(
            id,
            "todograph_create",
            &json!({"id": todo, "description": todo, "type": ty, "body": "base"}),
        );
        id += 1;
        assert_eq!(response["result"]["isError"], false, "{response}");
    }
    let response = session.call(
        id,
        "todograph_pick",
        &json!({"ids": ["decide", "release"], "assignee": "agent"}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    for todo in ["decide", "release"] {
        let file = std::fs::read_to_string(store_dir.join(format!("{todo}.md"))).unwrap();
        assert!(file.contains("status: in_progress\n"), "{file}");
        assert!(file.contains("assignee: agent\n"), "{file}");
    }

    let claimed = std::fs::read_to_string(store_dir.join("release.md")).unwrap();
    for patch in [
        json!({"id": "release", "assignee": "other"}),
        json!({"id": "release", "status": "open"}),
    ] {
        let response = session.call(id, "todograph_update", &patch);
        id += 1;
        assert_eq!(response["result"]["isError"], true, "{response}");
        assert!(text(&response).contains("already_claimed"), "{response}");
        assert_eq!(
            std::fs::read_to_string(store_dir.join("release.md")).unwrap(),
            claimed
        );
    }

    let response = session.call(
        id,
        "todograph_unpick",
        &json!({"ids": ["decide"], "note": "\nprogress\n"}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let file = std::fs::read_to_string(store_dir.join("decide.md")).unwrap();
    assert!(file.contains("status: open\n"), "{file}");
    assert!(!file.contains("assignee:"), "{file}");
    assert!(file.ends_with("---\nbase\nprogress\n"), "{file}");

    let response = session.call(
        id,
        "todograph_update",
        &json!({"id": "release", "append_body": "\nmore"}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let before = std::fs::read_to_string(store_dir.join("release.md")).unwrap();
    assert!(before.ends_with("---\nbase\nmore"), "{before}");

    let response = session.call(
        id,
        "todograph_update",
        &json!({"id": "release", "body": "replace", "append_body": "append"}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(text(&response).contains("mutually exclusive"), "{response}");
    assert_eq!(
        std::fs::read_to_string(store_dir.join("release.md")).unwrap(),
        before
    );

    let response = session.call(id, "todograph_pick", &json!({"ids": ["release"]}));
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(text(&response).contains("already_claimed"), "{response}");
    assert!(text(&response).contains("agent"), "{response}");

    session.assert_stdout_pure();
}

#[test]
fn graph_renders_the_head_unless_full() {
    let project = workspace();
    let mut session = Session::spawn(project.path());
    let mut id = handshake(&mut session);

    for index in 0..35 {
        let response = session.call(
            id,
            "todograph_create",
            &json!({"id": format!("t{index:02}"), "description": "d"}),
        );
        id += 1;
        assert_eq!(response["result"]["isError"], false, "{response}");
    }

    // The head is the first 30 nodes in wave order; the rest is counted.
    let response = session.call(id, "todograph_graph", &json!({}));
    id += 1;
    let head = text(&response);
    assert!(head.contains("- [P2] t29 - d\n"), "{head}");
    assert!(!head.contains("t30"), "{head}");
    assert!(head.ends_with("... and 5 more (`--full`)"), "{head}");

    let response = session.call(id, "todograph_graph", &json!({"full": true}));
    let full = text(&response);
    assert!(full.ends_with("- [P2] t34 - d"), "{full}");
    assert!(!full.contains("--full"), "{full}");

    session.assert_stdout_pure();
}

#[test]
fn todograph_split_rewires_dependents_and_rejects_bad_input() {
    let project = workspace();
    let mut session = Session::spawn(project.path());
    let mut id = handshake(&mut session);

    session.call(
        id,
        "todograph_create",
        &json!({
            "id": "orig", "description": "big task"
        }),
    );
    id += 1;
    let response = session.call(
        id,
        "todograph_create",
        &json!({
            "id": "dep", "description": "wrap up", "deps": ["orig"]
        }),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");

    // The absent id of the second new todo generates `orig-3`, after the explicit `orig-2`.
    let response = session.call(
        id,
        "todograph_split",
        &json!({
            "id": "orig", "keep": "first half",
            "new": [{"id": "orig-2", "description": "second half"}, {"description": "third"}]
        }),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let summary = text(&response);
    assert!(summary.contains("Done (kept part): orig."), "{response}");
    assert!(summary.contains("- orig-2 (P2): second half"), "{response}");
    assert!(summary.contains("- orig-3 (P2): third"), "{response}");
    assert!(summary.contains("Rewired dependents: dep."), "{response}");

    // Store errors become tool errors carrying `<code>: <message>`.
    let response = session.call(
        id,
        "todograph_split",
        &json!({
            "id": "missing", "new": [{"description": "x"}]
        }),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(text(&response).contains("not_found: "), "{response}");

    let response = session.call(id, "todograph_split", &json!({"id": "orig-2", "new": []}));
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(text(&response).contains("invalid_request: "), "{response}");

    session.assert_stdout_pure();
}

#[test]
fn tool_writes_reject_cycles_and_long_descriptions() {
    let project = workspace();
    let store_dir = project.path().join(".agents/todograph");
    let mut session = Session::spawn(project.path());
    let mut id = handshake(&mut session);

    // A dangling dep is allowed; the cycle only forms with the second node.
    let response = session.call(
        id,
        "todograph_create",
        &json!({"id": "a", "description": "first", "deps": ["b"]}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let response = session.call(
        id,
        "todograph_create",
        &json!({"id": "b", "description": "second", "deps": ["a"]}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(text(&response).contains("cycle"), "{}", text(&response));
    assert!(
        !store_dir.join("b.md").exists(),
        "rejected write reached disk"
    );

    // The description limit comes from the workspace config (160 by default).
    let response = session.call(
        id,
        "todograph_create",
        &json!({"id": "long", "description": "x".repeat(200)}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(
        text(&response).contains("description_too_long"),
        "{}",
        text(&response)
    );
    assert!(
        !store_dir.join("long.md").exists(),
        "rejected write reached disk"
    );

    // The session survives both rejections.
    let response = session.call(id, "todograph_doctor", &json!({}));
    assert_eq!(response["result"]["isError"], false, "{response}");

    session.assert_stdout_pure();
}

#[test]
fn manual_edits_do_not_block_and_live_recovery_unlocks_downstream() {
    let project = workspace();
    let store_dir = project.path().join(".agents/todograph");
    let mut session = Session::spawn(project.path());
    let mut id = handshake(&mut session);

    // Downstream nodes are created first; their dependency `broken` only exists on disk later.
    for (name, ty) in [("t", "task"), ("d", "decision"), ("m", "milestone")] {
        let response = session.call(
            id,
            "todograph_create",
            &json!({
                "id": name,
                "description": format!("downstream {name}"),
                "type": ty,
                "deps": ["broken"],
            }),
        );
        id += 1;
        assert_eq!(response["result"]["isError"], false, "{response}");
    }

    // A malformed manual write must not block any tool.
    std::fs::write(
        store_dir.join("broken.md"),
        "description without frontmatter\n",
    )
    .expect("write malformed todo");
    let response = session.call(id, "todograph_list", &json!({}));
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let response = session.call(id, "todograph_doctor", &json!({}));
    id += 1;
    let doctor = text(&response);
    assert!(doctor.contains("broken.md"), "{doctor}");
    assert!(doctor.contains("fix:"), "{doctor}");

    // Repairing the file on disk (no tool call) surfaces without a restart.
    std::fs::write(
        store_dir.join("broken.md"),
        "---\ndescription: recovered upstream\nstatus: open\ncreated_at: \
         2026-11-27T12:00:00Z\nupdated_at: 2026-11-27T12:00:00Z\n---\n",
    )
    .expect("repair todo on disk");
    await_list(&mut session, &mut id, LIVE, |listing| {
        listing.contains("broken [open P2] (ready)")
    });

    // Completing the dependency unlocks the task, decision and milestone behind it.
    let response = session.call(id, "todograph_done", &json!({"ids": ["broken"]}));
    let done = text(&response);
    assert!(done.contains("Unlocked tasks: t."), "{done}");
    assert!(done.contains("Unlocked decisions: d."), "{done}");
    assert!(done.contains("Unlocked milestones: m."), "{done}");

    session.assert_stdout_pure();
}

#[test]
fn mutations_carry_the_issue_reminder_and_skips_are_echoed() {
    // The reminder names the MCP tool, as every mutation result does.
    const REMINDER: &str = "1 issue(s) in the workspace; run `todograph_doctor`";

    let project = workspace();
    let mut session = Session::spawn(project.path());
    let mut id = handshake(&mut session);

    // `ghost` dangles, so every mutation result ends with the reminder, like the CLI.
    let response = session.call(
        id,
        "todograph_create",
        &json!({"id": "a", "description": "work", "deps": ["ghost"]}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(text(&response).contains(REMINDER), "{}", text(&response));

    let response = session.call(
        id,
        "todograph_update",
        &json!({"id": "a", "description": "work harder"}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(text(&response).contains(REMINDER), "{}", text(&response));

    // `a` is blocked by the dangling dep, `b` is picked and released again.
    let response = session.call(
        id,
        "todograph_create",
        &json!({"id": "b", "description": "free"}),
    );
    id += 1;
    assert!(text(&response).contains(REMINDER), "{}", text(&response));

    let response = session.call(id, "todograph_pick", &json!({"n": 5}));
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(text(&response).contains("- b (P2)"), "{}", text(&response));
    assert!(text(&response).contains(REMINDER), "{}", text(&response));

    let response = session.call(id, "todograph_unpick", &json!({"ids": ["b", "a"]}));
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(
        text(&response).contains("Released: b.\nskipped a: not_in_progress"),
        "{}",
        text(&response)
    );
    assert!(text(&response).contains(REMINDER), "{}", text(&response));

    let response = session.call(
        id,
        "todograph_split",
        &json!({"id": "b", "new": [{"description": "continues"}]}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(text(&response).contains(REMINDER), "{}", text(&response));

    // The split's tail is completed, and completing the done original is echoed as a skip.
    let response = session.call(id, "todograph_done", &json!({"ids": ["b-2"]}));
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(text(&response).contains(REMINDER), "{}", text(&response));
    let response = session.call(id, "todograph_done", &json!({"ids": ["b"]}));
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(
        text(&response).contains("skipped b: already_done"),
        "{}",
        text(&response)
    );
    assert!(text(&response).contains(REMINDER), "{}", text(&response));

    // A limit caps the listing and states how many more matched; `a` and `c` are active.
    let response = session.call(
        id,
        "todograph_create",
        &json!({"id": "c", "description": "another"}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    let response = session.call(id, "todograph_list", &json!({"limit": 1}));
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(
        text(&response).contains("... and 1 more (raise `limit`)"),
        "{}",
        text(&response)
    );

    session.assert_stdout_pure();
}

#[test]
fn mcp_starts_without_a_workspace_and_follows_init() {
    let parent = tempfile::tempdir().expect("tempdir");
    let missing = parent.path().join("no-such-workspace");
    let workspace = missing.join(".agents/todograph");
    let mut session = Session::spawn(&missing);
    let mut id = handshake(&mut session);

    // Reads answer without a workspace and name the missing directory.
    let response = session.call(id, "todograph_list", &json!({}));
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert_eq!(
        text(&response),
        format!(
            "`{}` is not an initialized workspace (run `todograph init`)\n",
            workspace.display()
        )
    );
    let response = session.call(id, "todograph_graph", &json!({}));
    id += 1;
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(
        text(&response).contains("not an initialized workspace"),
        "{response}"
    );
    let response = session.call(id, "todograph_doctor", &json!({}));
    id += 1;
    assert!(
        text(&response).contains("Run `todograph init`"),
        "{response}"
    );

    // Nothing is written before the workspace exists.
    let response = session.call(
        id,
        "todograph_create",
        &json!({"id": "a", "description": "work"}),
    );
    id += 1;
    assert_eq!(response["result"]["isError"], true, "{response}");
    assert!(
        text(&response).starts_with("not_initialized: "),
        "{}",
        text(&response)
    );
    assert!(
        !missing.join(".agents").exists(),
        "a rejected write reached disk"
    );

    // An `init` that ran meanwhile is followed without a restart.
    GraphStore::init(&workspace).expect("init workspace");
    await_list(&mut session, &mut id, LIVE, |listing| {
        listing == "No todos."
    });
    let response = session.call(
        id,
        "todograph_create",
        &json!({"id": "a", "description": "work"}),
    );
    assert_eq!(response["result"]["isError"], false, "{response}");
    assert!(workspace.join("a.md").is_file());

    session.assert_stdout_pure();
}

#[test]
fn usage_errors_exit_with_two_and_help_renders() {
    // A subcommand is required; unknown subcommands are usage errors.
    for args in [&[] as &[&str], &["bogus"], &["mcp", "--dir"]] {
        let output = Command::new(env!("CARGO_BIN_EXE_todograph"))
            .args(args)
            .stdin(Stdio::null())
            .output()
            .expect("run todograph");
        assert_eq!(output.status.code(), Some(2), "{args:?}: {output:?}");
    }

    let output = Command::new(env!("CARGO_BIN_EXE_todograph"))
        .args(["mcp", "--help"])
        .stdin(Stdio::null())
        .output()
        .expect("run todograph mcp --help");
    assert_eq!(output.status.code(), Some(0), "{output:?}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("stdio MCP"), "{stdout}");
    assert!(stdout.contains("--dir"), "{stdout}");
}
