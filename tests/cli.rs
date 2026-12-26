//! Tests of the built binary: things visible only from outside the process
//! (closed stdout, non-UTF-8 arguments).

use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_agent-offload");

#[test]
fn duration_history_is_per_tag_and_excludes_failed_or_unmonitored_commands() {
    use std::fs;
    let dir = std::env::temp_dir().join(format!("qt-cli-history-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let run = |tag: &str, args: &[&str]| {
        Command::new(BIN).args(["run", "--tag", tag, "--no-digest"]).args(args)
            .env("RUN_SUMMARY_DIR", dir.join("jobs")).current_dir(&dir).output().unwrap().status.code()
    };
    let path = dir.join("jobs/first/.durations.json");
    assert_eq!(run("first", &["--", "true"]), Some(0));
    let sample = fs::read(&path).unwrap();
    assert_eq!(run("first", &["--", "exit 17"]), Some(17));
    assert_eq!(run("first", &["--no-watch", "--", "true"]), Some(0));
    assert_eq!(run("second", &["--", "true"]), Some(0));
    assert_eq!(fs::read(&path).unwrap(), sample);
    assert_eq!(run("first", &["--watch", "named", "--", "true"]), Some(0));
    let durations: Vec<u64> = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(durations.len(), 2);
    assert!(durations.iter().all(|&s| s > 0));
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn bounded_error_counts_are_explicit_and_evicted_previous_log_still_compares() {
    use std::fs;
    let dir = std::env::temp_dir().join(format!("qt-cli-bounds-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let run = |budget: &str, command: &str| {
        Command::new(BIN).current_dir(&dir).args(["run", "--no-digest", "--tag", "one", "--", command])
            .env("RUN_SUMMARY_DIR", dir.join("jobs")).env("RUN_SUMMARY_MAX_LOG_BYTES", budget).output().unwrap()
    };
    let bad = run("1.5", "touch not-run");
    assert_eq!(bad.status.code(), Some(2));
    assert!(!dir.join("not-run").exists());
    let many: String = (0..5000).map(|i| format!("Error {}\n", char::from_u32(0x4e00 + i).unwrap())).collect();
    fs::write(dir.join("source"), many).unwrap();
    let first = run("0", "cat source");
    assert!(String::from_utf8_lossy(&first.stdout).contains("at least 4097"), "{first:?}");
    let second = run("12", "echo 'Error kept'");
    let output = String::from_utf8_lossy(&second.stdout);
    assert!(output.contains("comparison skipped") && !output.contains("vs previous log"), "{output}");
    let last = run("12", "echo 'Error kept'; exit 17");
    let text = String::from_utf8_lossy(&last.stdout);
    assert_eq!(last.status.code(), Some(17));
    assert!(text.contains("vs previous log (normalized, last 16 MiB): 0") && !text.contains("previous run:"), "{text}");
    assert_eq!(fs::read_to_string(dir.join("jobs/one/last.log")).unwrap(), "Error kept\n");
    assert!(fs::symlink_metadata(dir.join("jobs/one/prev.log")).is_err());
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn watcher_wakes_a_separate_waiter_without_stopping_the_command() {
    use std::fs;

    let dir = std::env::temp_dir().join(format!("qt-cli-watch-{}", std::process::id()));
    fs::create_dir(&dir).unwrap();
    let run = || {
        let mut cmd = Command::new(BIN);
        cmd.arg("run").current_dir(&dir).env("RUN_SUMMARY_DIR", dir.join("runs"))
            .env("OFFLOAD_URL", "invalid").env("RUN_SUMMARY_WATCH_AFTER", "1")
            .env("RUN_SUMMARY_WATCH_INTERVAL", "1").env("RUN_SUMMARY_WATCH_LIMIT", "2");
        cmd
    };
    // The command stays blocked until we release it. Bound its lifetime even
    // if the observer fails. The fallback has to work without a model server.
    let mut child = run()
        .args(["--watch", "slow", "--timeout", "15", "--",
            "echo started; while [ ! -f release ]; do sleep 0.1; done; exit 17"])
        .stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    let alert = run().args(["--wait", "slow", "--max", "9"]).output().unwrap();
    let poll = run().args(["--wait", "slow", "--after", "1", "--max", "0"]).output().unwrap();
    let running = child.try_wait().unwrap().is_none();
    fs::write(dir.join("release"), "").unwrap();
    let done = run().args(["--wait", "slow", "--after", "1", "--max", "5"]).output().unwrap();
    let result = child.wait_with_output().unwrap();
    assert_eq!(alert.status.code(), Some(76), "{alert:?} {result:?}");
    assert!(String::from_utf8_lossy(&alert.stdout).contains("ATTENTION slow · event 1"), "{alert:?}");
    assert_eq!(poll.status.code(), Some(75), "{poll:?}");
    assert!(running);
    assert_eq!(result.status.code(), Some(17), "{result:?}");
    assert_eq!(done.status.code(), Some(1), "{done:?}");
    assert!(String::from_utf8_lossy(&done.stdout).contains("DONE slow · exit 17"), "{done:?}");

    let ok = run().args(["--watch", "fast", "--", "true"]).output().unwrap();
    assert!(ok.status.success(), "{ok:?}");
    let done = run().args(["--wait", "fast", "--max", "0"]).output().unwrap();
    assert!(done.status.success() && String::from_utf8_lossy(&done.stdout).contains("DONE fast · exit 0"), "{done:?}");
    let duplicate = run().args(["--watch", "fast", "--", "touch should-not-run"]).output().unwrap();
    assert!(!duplicate.status.success() && !dir.join("should-not-run").exists(), "{duplicate:?}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn digest_discovers_documents_from_the_question_and_respects_the_project_boundary() {
    use std::fs;

    let dir = std::env::temp_dir().join(format!("qt-cli-discovery-{}", std::process::id()));
    let root = dir.join("project");
    fs::create_dir(&dir).unwrap();
    fs::create_dir(&root).unwrap();
    fs::write(dir.join("outside.md"), "F7").unwrap();
    std::os::unix::fs::symlink("../outside.md", root.join("link.md")).unwrap();
    fs::write(root.join(".ignore"), "ignored.md\n").unwrap();
    fs::write(root.join("ignored.md"), "F7").unwrap();
    fs::write(root.join(".hidden.md"), "F7").unwrap();
    fs::write(root.join("handler.ts"), "F7").unwrap();

    // Both the project and its sibling are allowed. Only visible documents under
    // the requested root should trigger a model request, even with an rg glob.
    let digest = |cwd: &std::path::Path, flags: &[&str]| {
        Command::new(BIN).current_dir(cwd).arg("ask-files").args(flags).arg("Что делает F7?")
            .env("OFFLOAD_ROOTS", &dir)
            .env("OFFLOAD_URL", "invalid")
            .output().unwrap()
    };
    for res in [digest(&root, &[]), digest(&dir, &["--root", "project", "--glob", "*.md"])] {
        assert!(res.status.success(), "{res:?}");
        assert!(String::from_utf8_lossy(&res.stdout).contains("0/0 files scanned"), "{res:?}");
    }

    // The invalid URL lets the test observe the request without a running server.
    fs::write(root.join("Проверка текста.md"), "F7").unwrap();
    for res in [digest(&root, &[]), digest(&dir, &["--root", "project"])] {
        assert_eq!(res.status.code(), Some(1), "{res:?}");
        assert!(String::from_utf8_lossy(&res.stderr).contains("OFFLOAD_URL"), "{res:?}");
    }
    let res = digest(&root, &["--glob", "*.log"]);
    assert!(res.status.success(), "{res:?}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn digest_rejects_discovery_flags_with_explicit_paths() {
    for flags in [["--root", "."], ["--glob", "*.md"]] {
        let res = Command::new(BIN).arg("ask-files").args(flags).args(["question", "README.md"])
            .env("OFFLOAD_ROOTS", env!("CARGO_MANIFEST_DIR"))
            .env("OFFLOAD_URL", "invalid")
            .output().unwrap();
        assert_eq!(res.status.code(), Some(2), "{res:?}");
    }
}

#[test]
fn failed_command_attempts_digest_and_keeps_exit_diagnostics_and_full_log() {
    let dir = std::env::temp_dir().join(format!("qt-cli-failure-{}", std::process::id()));
    let res = Command::new(BIN)
        .args(["run", "--tag", "failed", "--", "printf 'FAIL editor\nExpected: Список\nReceived: Списки\n'; exit 17"])
        .env("RUN_SUMMARY_DIR", &dir)
        .env("OFFLOAD_URL", "invalid")
        .output().unwrap();
    let text = String::from_utf8_lossy(&res.stdout);
    assert_eq!(res.status.code(), Some(17), "{text}");
    assert!(text.contains("3 lines") && text.contains("1| FAIL editor") && text.contains("3| Received: Списки"), "{text}");
    assert!(text.contains("Digest failed:") && text.contains("OFFLOAD_URL"), "{text}");
    assert_eq!(std::fs::read_to_string(dir.join("failed/last.log")).unwrap(), "FAIL editor\nExpected: Список\nReceived: Списки\n");
    std::fs::remove_dir_all(dir).unwrap();
}

#[test]
fn digest_on_success_is_explicit_and_failure_can_opt_out() {
    let dir = std::env::temp_dir().join(format!("qt-cli-digest-{}", std::process::id()));
    for (index, (flags, code, digest)) in [
        (&[][..], 0, false),
        (&["--digest"], 0, true),
        (&["--question", "Which checks ran?"], 0, true),
        (&["--no-digest"], 17, false),
        (&["--no-digest", "-q", "What failed?"], 17, false),
    ].into_iter().enumerate() {
        // An invalid URL makes a digest attempt observable without a listener.
        let res = Command::new(BIN)
            .arg("run").args(flags).args(["--tag", &format!("case-{index}"), "--"])
            .arg(format!("echo test-output; exit {code}"))
            .env("RUN_SUMMARY_DIR", &dir)
            .env("OFFLOAD_URL", "invalid")
            .output().unwrap();
        let text = String::from_utf8_lossy(&res.stdout);
        assert_eq!(res.status.code(), Some(code), "{flags:?}: {text}");
        assert_eq!(text.contains("Digest failed:"), digest, "{flags:?}: {text}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// `run-summary ... | head`: a closed pipe does not crash it, exit code is the command's.
#[test]
fn closed_stdout_keeps_the_exit_code() {
    let dir = std::env::temp_dir().join(format!("qt-cli-epipe-{}", std::process::id()));
    let mut child = Command::new(BIN)
        .args(["run", "--no-digest", "--tag", "epipe", "--tail", "200000", "--", "seq", "200000"])
        .env("RUN_SUMMARY_DIR", &dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut first = [0u8; 16];
    out.read_exact(&mut first).unwrap();
    drop(out);
    let res = child.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&res.stderr);
    assert!(!err.contains("panicked"), "{err}");
    assert_eq!(res.status.code(), Some(0), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Non-UTF-8 argument: a clear error and exit code 2, not a panic (code 101).
#[test]
fn non_utf8_argument_exits_2() {
    let bad = std::ffi::OsString::from_vec(vec![b'x', 0xff]);
    let res = Command::new(BIN).args(["run", "--no-digest", "--", "ls"]).arg(bad).stdin(Stdio::null()).output().unwrap();
    let err = String::from_utf8_lossy(&res.stderr);
    assert_eq!(res.status.code(), Some(2), "{err}");
    assert!(err.contains("not valid UTF-8") && !err.contains("panicked"), "{err}");
}

/// Started by a name from before 0.3, the program keeps the old names, log directory
/// and MCP tools; settings work under both names.
#[test]
fn old_names_keep_their_own_vocabulary() {
    let dir = std::env::temp_dir().join(format!("qt-cli-names-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("bin")).unwrap();
    let link = |name: &str| {
        let path = dir.join("bin").join(name);
        std::os::unix::fs::symlink(BIN, &path).unwrap();
        path
    };
    for (name, url) in [("run-summary", "OFFLOAD_URL"), ("qrun", "QWEN_URL")] {
        let res = Command::new(link(name)).args(["--tag", "t", "--", "echo FAIL; exit 3"])
            .env("TMPDIR", &dir).env(url, "invalid")
            .env_remove("RUN_SUMMARY_DIR").env_remove("QRUN_DIR").output().unwrap();
        let text = String::from_utf8_lossy(&res.stdout);
        assert_eq!(res.status.code(), Some(3), "{text}");
        assert!(text.starts_with(&format!("{name}: exit 3")) && text.contains("Digest failed: OFFLOAD_URL"), "{text}");
        assert!(dir.join(name).join("t/last.log").exists(), "{text}");
    }
    for (name, server, tools) in [
        ("offload-mcp", "offload", ["ask_files", "trace_code", "model_status"]),
        ("qwen-mcp", "qwen", ["qwen_digest", "qwen_locate", "qwen_status"]),
    ] {
        let mut child = Command::new(link(name)).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
        let request = |id: u8, method: &str| format!("{{\"jsonrpc\":\"2.0\",\"id\":{id},\"method\":\"{method}\",\"params\":{{}}}}\n");
        let input = request(1, "initialize") + &request(2, "tools/list");
        std::io::Write::write_all(&mut child.stdin.take().unwrap(), input.as_bytes()).unwrap();
        let out = String::from_utf8(child.wait_with_output().unwrap().stdout).unwrap();
        assert!(out.contains(&format!("\"name\":\"{server}\"")), "{out}");
        assert!(tools.iter().all(|t| out.contains(&format!("\"name\":\"{t}\""))), "{out}");
        assert!(!out.contains("{ask_tool}") && !out.contains("{run}"), "{out}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
