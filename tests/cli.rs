//! Tests of the built binary: things visible only from outside the process
//! (closed stdout, non-UTF-8 arguments).

use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::process::{Command, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_agent-offload");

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
