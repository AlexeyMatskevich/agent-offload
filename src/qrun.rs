//! qrun: run a command (tests, build, checks), wait for it to finish, save
//! the full log and print a short summary. On failure, the log is analyzed by Qwen.
//! qrun's exit code equals the command's exit code (124 means timeout).

use crate::client::Error;
use crate::digest::{FileRef, digest};
use crate::privdir::{Private, open_in, private_in, tmp_root};
use crate::util::{NewErrors, clip, say, slug, stamp, strip_ansi};
use regex::Regex;
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

pub const USAGE: &str = "qrun [--tag NAME] [--question \"question\"] [--digest|--no-digest] [--timeout SEC] [--tail N] -- command [args]

Runs the command, writes all output to a log and prints a summary: exit code,
time, test summary lines, and error lines that were not in the previous run
with the same tag. If the command failed (or --digest is given), Qwen reads
the log and answers briefly with `log:line` quotes checked against the file.
A single string after -- is run with bash -o pipefail -c.

Logs: $QRUN_DIR (default $TMPDIR/qrun or /tmp/qrun)/<tag>/, plus last.log and prev.log.";

/// Summary lines of known runners (node:test, vitest, jest, playwright, mocha, pytest, cargo, tsc).
static SUMMARY: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)^\s*[#ℹ]\s*(tests|suites|pass|fail|cancelled|skipped|todo)\s+\d+",
        r"(?i)\b\d+\s+(passed|failed|failing|passing|skipped|pending|flaky|did not run)\b",
        r"(?i)^\s*(Tests?|Test Files|Test Suites):\s",
        r"\bFound \d+ errors?\b",
        r"^test result:",
        r"^=+ .*\b(passed|failed|error)\b.* =+$",
    ]
    .iter()
    .map(|r| Regex::new(r).unwrap())
    .collect()
});

/// Longest --timeout: one week. Anything longer is almost certainly a typo.
const MAX_TIMEOUT: u64 = 7 * 24 * 3600;
/// Longer lines are not kept in memory in full (the report gets the start of the line).
const MAX_LINE_BYTES: usize = 64 << 10;
/// How many trailing bytes of the previous log are used to compare error lines.
const PREV_LIMIT: u64 = 16 << 20;
/// Runner summaries are searched for in the last lines of the log.
const SUMMARY_WINDOW: usize = 400;

struct Args {
    tag: Option<String>,
    question: Option<String>,
    want: &'static str,
    timeout: u64,
    tail: usize,
    cmd: Vec<String>,
}

/// Parses arguments before running the command. Ok(None) means print help;
/// Err means an invalid argument (exit code 2).
fn parse_args(argv: &[String]) -> Result<Option<Args>, String> {
    let mut a = Args { tag: None, question: None, want: "auto", timeout: 0, tail: 0, cmd: Vec::new() };
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--" => {
                a.cmd = argv[i + 1..].to_vec();
                break;
            }
            "--tag" => {
                i += 1;
                a.tag = argv.get(i).cloned();
            }
            "--question" | "-q" => {
                i += 1;
                a.question = argv.get(i).cloned();
            }
            "--digest" => a.want = "always",
            "--no-digest" => a.want = "never",
            "--timeout" => {
                i += 1;
                a.timeout = crate::num_arg(argv.get(i))
                    .filter(|&t| t <= MAX_TIMEOUT)
                    .ok_or(format!("--timeout needs whole seconds from 0 to {MAX_TIMEOUT}"))?;
            }
            "--tail" => {
                i += 1;
                a.tail = crate::num_arg(argv.get(i)).ok_or("--tail needs a number of lines")?;
            }
            "-h" | "--help" => return Ok(None),
            _ => {
                a.cmd = argv[i..].to_vec();
                break;
            }
        }
        i += 1;
    }
    if a.cmd.is_empty() {
        return Err("no command given".into());
    }
    Ok(Some(a))
}

/// Lines from `r` one at a time (without "\n", at most `max` bytes, without terminal
/// colors): a log of any size is read in constant memory.
fn for_each_line<R: BufRead>(mut r: R, max: usize, mut f: impl FnMut(&str)) {
    let mut line: Vec<u8> = Vec::new();
    let mut emit = |line: &[u8]| f(&strip_ansi(&String::from_utf8_lossy(line)));
    loop {
        let chunk = match r.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        };
        if chunk.is_empty() {
            if !line.is_empty() {
                emit(&line);
            }
            break;
        }
        let eol = chunk.iter().position(|&b| b == b'\n');
        let part = &chunk[..eol.unwrap_or(chunk.len())];
        let room = max.saturating_sub(line.len());
        line.extend_from_slice(&part[..part.len().min(room)]);
        let used = eol.map_or(chunk.len(), |i| i + 1);
        r.consume(used);
        if eol.is_some() {
            emit(&line);
            line.clear();
        }
    }
}

/// What from the log goes into the report.
struct Scan {
    lines: usize,
    summary: Vec<String>,
    errors: NewErrors,
    tail: Vec<String>,
}

/// A single pass over the log: line count, runner summaries from the last 400 lines,
/// new error lines (compared to `prev`) and the last `tail` lines.
fn scan(log: impl Read, prev: Option<std::fs::File>, tail: usize) -> Scan {
    let mut errors = NewErrors::new(8);
    if let Some(mut p) = prev {
        // Only the end of the previous log: drop the start of the truncated line.
        let len = p.metadata().map(|m| m.len()).unwrap_or(0);
        let skip = len.saturating_sub(PREV_LIMIT);
        let mut first = skip == 0;
        if p.seek(SeekFrom::Start(skip)).is_ok() {
            for_each_line(BufReader::new(p), MAX_LINE_BYTES, |l| {
                if first {
                    errors.add_base(l);
                }
                first = true;
            });
        }
    }
    let keep = tail.max(SUMMARY_WINDOW);
    let mut ring: VecDeque<(usize, String)> = VecDeque::new();
    let mut n = 0;
    for_each_line(BufReader::new(log), MAX_LINE_BYTES, |l| {
        n += 1;
        errors.push(n, l);
        if ring.len() == keep {
            ring.pop_front();
        }
        ring.push_back((n, l.to_string()));
    });
    let summary = ring
        .iter()
        .filter(|(i, _)| *i + SUMMARY_WINDOW > n)
        .filter(|(_, l)| SUMMARY.iter().any(|re| re.is_match(l)))
        .take(8)
        .map(|(i, l)| format!("  {i}| {}", clip(l.trim(), 200)))
        .collect();
    let tail = ring.iter().skip(ring.len().saturating_sub(tail)).map(|(_, l)| format!("  {l}")).collect();
    Scan { lines: n, summary, errors, tail }
}

/// Rotation: last.log -> prev.log, last.log is a symlink to the new log (a copy would double
/// disk usage; a hard link won't do: in /tmp a file with nlink > 1 cannot
/// be read). At most 10 logs per tag. Everything goes through the directory descriptor.
fn rotate(dir: &Private, log_name: &str) {
    if dir.exists("last.log") {
        let _ = dir.rename("last.log", "prev.log");
    }
    if dir.exists("last.log") {
        let _ = dir.remove("last.log");
    }
    let _ = dir.symlink(log_name, "last.log");
    if let Ok(names) = dir.names() {
        let mut old: Vec<_> = names
            .into_iter()
            .filter(|n| n.len() > 15 && n.as_bytes()[8] == b'-' && n.ends_with(".log") && n[..8].bytes().all(|b| b.is_ascii_digit()))
            .collect();
        old.sort();
        let excess = old.len().saturating_sub(10);
        for n in &old[..excess] {
            let _ = dir.remove(n);
        }
    }
}

/// Previous log: prev.log is a symlink to a log in the same directory (or a regular file
/// left over from older versions).
fn open_prev(dir: &Private) -> Option<std::fs::File> {
    let name = dir.link_target("prev.log").unwrap_or_else(|| "prev.log".into());
    dir.open_read(&name).ok()
}

pub fn main(argv: Vec<String>) -> i32 {
    let Args { tag, question, want, timeout, tail, cmd } = match parse_args(&argv) {
        Ok(Some(a)) => a,
        Ok(None) => {
            say(USAGE);
            return 0;
        }
        Err(e) => {
            eprintln!("qrun: {e}\n{USAGE}");
            return 2;
        }
    };
    let cmdline = cmd.join(" ");
    // Without --tag: the first words of the command + a short hash of the directory and the whole command,
    // so that identical "npm test" runs in different projects are not compared with each other.
    let tag = match tag {
        Some(t) => slug(&t),
        None => {
            let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
            let h = fnv(&format!("{cwd}\0{cmdline}"));
            format!("{}-{:06x}", slug(&cmdline.split_whitespace().take(3).collect::<Vec<_>>().join(" ")), h & 0xffffff)
        }
    };
    let dir = match log_dir(&tag) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("qrun: {e}");
            return 2;
        }
    };
    // Name includes the pid: two runs with the same tag in the same second won't overwrite each other.
    let log_name = format!("{}-{}.log", stamp(), std::process::id());
    let log_path = dir.path.join(&log_name);
    let prev_path = dir.path.join("prev.log");
    let log = match dir.create_new(&log_name).map(cap_std::fs::File::into_std) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("qrun: {}: {e}", log_path.display());
            return 2;
        }
    };

    let mut command = if cmd.len() == 1 {
        let mut c = Command::new("bash");
        c.args(["-o", "pipefail", "-c", &cmd[0]]);
        c
    } else {
        let mut c = Command::new(&cmd[0]);
        c.args(&cmd[1..]);
        c
    };
    // Own process group: on timeout, kill the whole tree, not just bash.
    command.process_group(0).stdin(Stdio::null()).stdout(log.try_clone().unwrap()).stderr(log.try_clone().unwrap());
    let started = Instant::now();
    let (code, status_text, timed_out) = match command.spawn() {
        Err(e) => {
            let _ = (&log).write_all(format!("qrun: failed to start: {e}\n").as_bytes());
            (127, "failed to start".to_string(), false)
        }
        Ok(mut child) => {
            let pg = Pid::from_raw(child.id() as i32);
            let deadline = (timeout > 0).then(|| started.checked_add(Duration::from_secs(timeout))).flatten();
            let mut timed_out = false;
            let status = loop {
                match child.try_wait() {
                    Ok(Some(s)) => break s,
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("qrun: {e}");
                        return 2;
                    }
                }
                if let Some(d) = deadline
                    && !timed_out
                    && Instant::now() >= d
                {
                    timed_out = true;
                    stop_group(&mut child, pg);
                }
                std::thread::sleep(Duration::from_millis(50));
            };
            let (code, text) = match (status.code(), status.signal()) {
                (Some(c), _) => (c, format!("exit {c}")),
                (None, Some(s)) => (128 + s, format!("signal {s}")),
                _ => (128, "unknown status".into()),
            };
            if timed_out { (124, format!("timeout {timeout} s"), true) } else { (code, text, false) }
        }
    };
    let secs = started.elapsed().as_secs_f64();
    drop(log);

    rotate(&dir, &log_name);
    let bytes = dir.open_read(&log_name).and_then(|f| f.metadata()).map(|m| m.len()).unwrap_or(0);
    let prev = open_prev(&dir);
    let has_base = prev.is_some();
    let Scan { lines, summary, errors, tail: tail_lines } = match dir.open_read(&log_name) {
        Ok(f) => scan(f, prev, tail),
        Err(_) => scan(std::io::empty(), prev, tail),
    };
    let (fresh_total, fresh) = (errors.total, errors.items);

    let mut report = vec![
        format!("qrun: {status_text} in {secs:.1} s · {lines} lines, {} KiB", bytes / 1024),
        format!(
            "log: {}{}",
            log_path.display(),
            if has_base { format!("  (previous run: {})", prev_path.display()) } else { String::new() }
        ),
    ];
    if !summary.is_empty() {
        report.push("summary lines from the log:".into());
        report.extend(summary);
    }
    // With no previous run there is nothing to compare against: show error lines as is.
    if fresh_total > 0 {
        report.push(if has_base {
            format!("error lines not seen in the previous run: {fresh_total}")
        } else {
            format!("error lines (no previous run with tag \"{tag}\" to compare with): {fresh_total}")
        });
        report.extend(fresh.iter().map(|e| format!("  {}| {}", e.line, e.text)));
    } else if has_base && code != 0 {
        report.push("no new error lines compared with the previous run".into());
    }
    if tail > 0 {
        report.push(format!("last {tail} lines:"));
        report.extend(tail_lines);
    }
    say(&report.join("\n"));

    if want == "always" || (want == "auto" && code != 0) {
        let base_q = "Why did the command fail? For each failure: which check or test, the first error line, the code location (file:line, if the log has it), and whether it looks like a timeout or flakiness.";
        let q = question.unwrap_or_else(|| {
            if has_base {
                format!("{base_q} Also note which failures are new compared with the previous run (see the list of new error lines).")
            } else {
                base_q.into()
            }
        });
        let extra = if !has_base {
            String::new()
        } else if fresh_total > 0 {
            let mut s = String::from("Error lines not seen in the previous run (log line number | text):\n");
            s += &fresh.iter().map(|e| format!("{}| {}", e.line, e.text)).collect::<Vec<_>>().join("\n");
            if fresh_total > fresh.len() {
                s += &format!("\n...and {} more", fresh_total - fresh.len());
            }
            s + "\nAll other error lines were also in the previous run."
        } else {
            "No new error lines compared with the previous run: the failures look the same.".into()
        };
        let file = FileRef { display: format!("{tag}/{}", log_path.file_name().unwrap().to_string_lossy()), real: log_path.clone() };
        match digest(&q, &[file], &extra, 15) {
            Ok(o) => say(&format!("\n{}", o.text)),
            Err(Error::Down(why)) => {
                say(&format!("\nQwen digest skipped: {}", Error::Down(why)));
                say(&format!("digest later: MCP qwen_digest with paths=[\"{}\"] or qdigest \"question\" {}", log_path.display(), log_path.display()));
            }
            Err(e) => say(&format!("\nQwen digest failed: {e}")),
        }
    }
    if timed_out { 124 } else { code }
}

/// Timeout: TERM to the whole process group, then, if after 5 s anyone in the group is still
/// alive (including descendants that outlived the leader), KILL the whole group. Signals are sent
/// via a system call, without the external kill program.
fn stop_group(child: &mut std::process::Child, pg: Option<Pid>) {
    let Some(pg) = pg else {
        let _ = child.kill();
        return;
    };
    let _ = kill_process_group(pg, Signal::TERM);
    let grace = Instant::now() + Duration::from_secs(5);
    loop {
        // Reap the leader, otherwise the zombie would keep the group "alive".
        let _ = child.try_wait();
        if test_kill_process_group(pg).is_err() {
            return;
        }
        if Instant::now() >= grace {
            let _ = kill_process_group(pg, Signal::KILL);
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn fnv(s: &str) -> u64 {
    s.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ b as u64).wrapping_mul(0x100000001b3))
}

/// Tag's log directory: <QRUN_DIR or $TMPDIR/qrun or /tmp/qrun>/<tag>, both levels private
/// (0700, owned by us, not a symlink), otherwise refuse with a hint.
fn log_dir(tag: &str) -> Result<Private, String> {
    let root = std::env::var_os("QRUN_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| tmp_root().join("qrun"));
    log_dir_at(&root, tag)
}

fn log_dir_at(root: &Path, tag: &str) -> Result<Private, String> {
    let fix = "set TMPDIR (or QRUN_DIR) to a directory that only you can write, e.g. TMPDIR=$XDG_RUNTIME_DIR";
    let (Some(parent), Some(name)) = (root.parent(), root.file_name().and_then(|n| n.to_str())) else {
        return Err(format!("bad log directory {}; {fix}", root.display()));
    };
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    // The parent ($TMPDIR itself or the directory from QRUN_DIR) is created the ordinary way:
    // the user chose it. Everything below goes through Dir.
    if !parent.is_dir() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let top = open_in(parent, name, fix)?;
    private_in(&top.dir, &top.path, tag, fix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn log_dir_must_be_private() {
        let base = std::env::temp_dir().join(format!("qt-qrun-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("real")).unwrap();
        let d = log_dir_at(&base.join("qrun"), "tag").unwrap();
        assert!(d.path.ends_with("qrun/tag"));
        // log directory is a symlink
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        let e = log_dir_at(&base.join("link"), "tag").err().unwrap();
        assert!(e.contains("not a private directory") && e.contains("set TMPDIR"), "{e}");
        // directory is world-writable
        std::fs::set_permissions(base.join("real"), std::fs::Permissions::from_mode(0o777)).unwrap();
        let e = log_dir_at(&base.join("real"), "tag").err().unwrap();
        assert!(e.contains("writable by group or others") && e.contains("set TMPDIR"), "{e}");
        // tag directory inside is a symlink
        std::os::unix::fs::symlink(base.join("real"), base.join("qrun/evil")).unwrap();
        assert!(log_dir_at(&base.join("qrun"), "evil").is_err());
        // directory owned by another user (if one exists nearby): refused
        if let Some(n) = ["tmp", "nix", "usr", "etc"].into_iter().find(|n| {
            std::fs::symlink_metadata(Path::new("/").join(n)).is_ok_and(|m| m.is_dir() && std::os::unix::fs::MetadataExt::uid(&m) != crate::paths::uid())
        }) {
            let e = log_dir_at(&Path::new("/").join(n), "x").err().unwrap();
            assert!(e.contains("is owned by uid") && e.contains("set TMPDIR"), "{e}");
        }
        std::fs::set_permissions(base.join("real"), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&base).ok();
    }

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// Non-numeric or huge --timeout/--tail: exit code 2 before running the command,
    /// not a silently disabled timeout or a panic after it starts.
    #[test]
    fn bad_numbers_are_rejected_before_spawn() {
        for bad in [
            &["--timeout", "1.5", "--", "true"][..],
            &["--timeout", "10s", "--", "true"],
            &["--timeout", "18446744073709551615", "--", "true"],
            &["--timeout", "604801", "--", "true"],
            &["--tail", "x", "--", "true"],
            &["--tail"],
            &["--timeout"],
        ] {
            assert!(parse_args(&v(bad)).is_err(), "{bad:?}");
        }
        let a = parse_args(&v(&["--timeout", "604800", "--tail", "5", "--", "sleep", "1"])).unwrap().unwrap();
        assert_eq!((a.timeout, a.tail, a.cmd), (604800, 5, v(&["sleep", "1"])));
        assert!(parse_args(&v(&["--help"])).unwrap().is_none());
        assert_eq!(main(v(&["--no-digest", "--timeout", "1.5", "--", "true"])), 2);
    }

    /// last.log is a symlink to the new log, not a copy; prev.log is read through
    /// the symlink; the report is built by a pass over the log without loading it whole.
    #[test]
    fn rotation_links_and_streaming_scan() {
        let base = std::env::temp_dir().join(format!("qt-rot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let d = log_dir_at(&base.join("qrun"), "t").unwrap();
        let write = |name: &str, body: &[u8]| {
            let mut f = d.create_new(name).unwrap();
            f.write_all(body).unwrap();
        };
        write("20260101-000000-1.log", b"Error: old one 17\nok\n");
        rotate(&d, "20260101-000000-1.log");
        assert!(open_prev(&d).is_none());
        let long = "y".repeat(MAX_LINE_BYTES * 2);
        write("20260101-000001-1.log", format!("Error: old one 99\n\x1b[31mError: brand new\x1b[0m\n{long}\nTests: 3 passed\nlast line").as_bytes());
        rotate(&d, "20260101-000001-1.log");
        let md = std::fs::symlink_metadata(d.path.join("last.log")).unwrap();
        assert!(md.file_type().is_symlink());
        assert_eq!(std::fs::read_link(d.path.join("last.log")).unwrap(), Path::new("20260101-000001-1.log"));
        assert_eq!(std::os::unix::fs::MetadataExt::nlink(&std::fs::metadata(d.path.join("20260101-000001-1.log")).unwrap()), 1);
        let s = scan(d.open_read("20260101-000001-1.log").unwrap(), open_prev(&d), 2);
        assert_eq!(s.lines, 5);
        assert_eq!(s.errors.total, 1);
        assert_eq!((s.errors.items[0].line, s.errors.items[0].text.as_str()), (2, "Error: brand new"));
        assert_eq!(s.summary, vec!["  4| Tests: 3 passed".to_string()]);
        assert_eq!(s.tail, vec!["  Tests: 3 passed".to_string(), "  last line".to_string()]);
        // a long line is truncated in memory
        let s = scan(d.open_read("20260101-000001-1.log").unwrap(), None, 5);
        assert_eq!(s.tail[2].len(), 2 + MAX_LINE_BYTES);
        std::fs::remove_dir_all(&base).ok();
    }

    /// On timeout the whole group dies, even a process that ignores TERM
    /// and outlived the group leader.
    #[test]
    fn timeout_kills_survivors_of_the_group() {
        let base = std::env::temp_dir().join(format!("qt-kill-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let pidfile = base.join("pid");
        let tag = format!("qt-kill-{}", std::process::id());
        let cmd = format!("bash -c 'trap \"\" TERM; echo $$ > {}; exec sleep 41' & sleep 30", pidfile.display());
        let started = Instant::now();
        assert_eq!(main(v(&["--no-digest", "--tag", &tag, "--timeout", "1", "--", &cmd])), 124);
        assert!(started.elapsed() < Duration::from_secs(15), "{:?}", started.elapsed());
        let pid = std::fs::read_to_string(&pidfile).unwrap().trim().to_string();
        let gone = || {
            std::fs::read_to_string(format!("/proc/{pid}/stat")).map_or(true, |s| s.rsplit(')').next().is_some_and(|r| r.trim_start().starts_with('Z')))
        };
        let wait = Instant::now();
        while !gone() && wait.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(gone(), "process {pid} survived the timeout");
        if let Ok(d) = log_dir(&tag) {
            let _ = std::fs::remove_dir_all(&d.path);
        }
        std::fs::remove_dir_all(&base).ok();
    }
}
