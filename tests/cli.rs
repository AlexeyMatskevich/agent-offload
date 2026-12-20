//! Tests of the built binary: things visible only from outside the process
//! (closed stdout, non-UTF-8 arguments).

use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_agent-offload");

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
        Command::new(BIN).current_dir(cwd).arg("digest").args(flags).arg("Что делает F7?")
            .env("QWEN_TOOLS_ROOTS", &dir)
            .env("QWEN_URL", "invalid")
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
        assert!(String::from_utf8_lossy(&res.stderr).contains("QWEN_URL"), "{res:?}");
    }
    let res = digest(&root, &["--glob", "*.log"]);
    assert!(res.status.success(), "{res:?}");
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn digest_rejects_discovery_flags_with_explicit_paths() {
    for flags in [["--root", "."], ["--glob", "*.md"]] {
        let res = Command::new(BIN).arg("digest").args(flags).args(["question", "README.md"])
            .env("QWEN_TOOLS_ROOTS", env!("CARGO_MANIFEST_DIR"))
            .env("QWEN_URL", "invalid")
            .output().unwrap();
        assert_eq!(res.status.code(), Some(2), "{res:?}");
    }
}

#[test]
fn failed_command_attempts_digest_and_keeps_exit_diagnostics_and_full_log() {
    let dir = std::env::temp_dir().join(format!("qt-cli-failure-{}", std::process::id()));
    let res = Command::new(BIN)
        .args(["run", "--tag", "failed", "--", "printf 'FAIL editor\nExpected: Список\nReceived: Списки\n'; exit 17"])
        .env("QRUN_DIR", &dir)
        .env("QWEN_URL", "invalid")
        .output().unwrap();
    let text = String::from_utf8_lossy(&res.stdout);
    assert_eq!(res.status.code(), Some(17), "{text}");
    assert!(text.contains("3 lines") && text.contains("1| FAIL editor") && text.contains("3| Received: Списки"), "{text}");
    assert!(text.contains("Qwen digest failed:") && text.contains("QWEN_URL"), "{text}");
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
            .env("QRUN_DIR", &dir)
            .env("QWEN_URL", "invalid")
            .output().unwrap();
        let text = String::from_utf8_lossy(&res.stdout);
        assert_eq!(res.status.code(), Some(code), "{flags:?}: {text}");
        assert_eq!(text.contains("Qwen digest failed:"), digest, "{flags:?}: {text}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

/// `qrun ... | head`: a closed pipe does not crash qrun, exit code is the command's.
#[test]
fn closed_stdout_keeps_the_exit_code() {
    let dir = std::env::temp_dir().join(format!("qt-cli-epipe-{}", std::process::id()));
    let mut child = Command::new(BIN)
        .args(["run", "--no-digest", "--tag", "epipe", "--tail", "200000", "--", "seq", "200000"])
        .env("QRUN_DIR", &dir)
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
