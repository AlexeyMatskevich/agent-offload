//! run-summary: run a command (tests, build, checks), wait for it to finish, save
//! the full log and print a short summary. The local model analyzes failures by default.
//! The exit code equals the command's exit code (124 means timeout).

use crate::client::Error;
use crate::digest::{FileRef, digest_run};
use crate::names::{names, setting_os};
use crate::privdir::{Private, open_in, private_in, tmp_root};
use crate::util::{ErrLine, NewErrors, clip, say, slug, stamp, strip_ansi};
use regex::{Regex, RegexSet};
use rustix::process::{Pid, Signal, kill_process_group, test_kill_process_group};
use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::LazyLock;
use std::time::{Duration, Instant};

mod events;
mod history;
mod progress;
mod retention;
mod telemetry;
mod watch;

const USAGE: &str = "{run} [--tag NAME] [--question \"question\"] [--digest|--no-digest] [--timeout SEC] [--tail N] [--watch ID|--no-watch] [--progress-file FILE] -- command [args]

Saves the full log and prints the exit status, time, log size, test summary,
first failure details and new error signatures compared with the previous run.
The local model analyzes failures automatically. --digest or --question (-q) requests
analysis even on success. --no-digest disables it even on failure. The last
explicit --digest or --no-digest wins, including when a question is given.
A single string after -- is run with bash -o pipefail -c.

Watch long runs automatically. Use --watch ID for a fresh, known ID and
bwait {wait} ID [--after N] [--max SEC] in a second shell sharing RUN_SUMMARY_DIR.
An alert (76) leaves the command running. Only --timeout stops it.
--no-watch disables monitoring. --no-digest also suppresses watch model calls.
--progress-file FILE tracks result updates without reading the file. Automatic
for cargo mutants (mutants.out/outcomes.json in the output directory).
First check after RUN_SUMMARY_WATCH_AFTER=60 seconds, then every 30s for delayed
short jobs, 2m for medium jobs, 5m for hour-scale jobs (based on successful
tag history and elapsed time). Set RUN_SUMMARY_WATCH_INTERVAL for a fixed period.
RUN_SUMMARY_WATCH_LIMIT=600 seconds without observed progress forces an alert.

Logs: $RUN_SUMMARY_DIR (default $TMPDIR/{run} or /tmp/{run})/<tag>/, plus last.log and prev.log.
Keep up to ten logs per tag and 1 GiB across tags (RUN_SUMMARY_MAX_LOG_BYTES, 0 disables
the byte limit). Protect running jobs and always keep the current log in full.";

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
    digest_override: Option<bool>,
    timeout: u64,
    tail: usize,
    watch: watch::Mode,
    progress: Option<PathBuf>,
    cmd: Vec<String>,
}

/// Parses arguments before running the command. Ok(None) means print help;
/// Err means an invalid argument (exit code 2).
fn parse_args(argv: &[String]) -> Result<Option<Args>, String> {
    let mut a = Args {
        tag: None, question: None, digest_override: None, timeout: 0, tail: 0,
        watch: watch::Mode::Auto, progress: None, cmd: Vec::new(),
    };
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
                let q = argv.get(i).filter(|q| !q.trim().is_empty() && !matches!(q.as_str(),
                    "--" | "--tag" | "--question" | "-q" | "--digest" | "--no-digest" | "--timeout" | "--tail" |
                    "--watch" | "--no-watch" | "--progress-file" | "-h" | "--help"
                )).ok_or("--question needs a non-empty question")?;
                a.question = Some(q.clone());
            }
            "--digest" => a.digest_override = Some(true),
            "--no-digest" => a.digest_override = Some(false),
            "--progress-file" => {
                i += 1;
                let file = argv.get(i).filter(|s| !s.is_empty() && !s.starts_with("--")).ok_or("--progress-file needs a path")?;
                if a.progress.replace(PathBuf::from(file)).is_some() {
                    return Err("choose one --progress-file".into());
                }
            }
            "--watch" | "--no-watch" => {
                if !matches!(a.watch, watch::Mode::Auto) {
                    return Err("choose --watch ID or --no-watch once".into());
                }
                a.watch = if argv[i] == "--watch" {
                    i += 1;
                    watch::Mode::Named(argv.get(i).filter(|s| !s.starts_with("--")).ok_or("--watch needs a unique ID")?.clone())
                } else {
                    watch::Mode::Off
                };
            }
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
    if a.progress.is_some() && matches!(a.watch, watch::Mode::Off) {
        return Err("--progress-file needs monitoring enabled".into());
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

// Capture the first occurrence of each kind independently of the previous run.
// A repeated failure can have different assertion values or a different location.
static FAILURE_DETAILS: LazyLock<RegexSet> = LazyLock::new(|| {
    RegexSet::new([
        r"(?i)^\s*(?:\[fail(?:ed)?\]|fail(?:ed)?\s+\S|not ok\b|test .+ \.\.\. failed\b|[✗✘✖×]\s*\S|\d+\)\s+\S)",
        r"(?i)^\s*(?:error\b|exception\b|panic(?:ked)?\b|thread .+ panicked at|[\w.]+Error\b|ошибка\b)",
        r"(?i)^\s*(?:\[assert\]|assert(?:ion)?(?:error)?\b|E\s+assert\b|expect\()",
        r"(?i)^\s*[-+]?\s*(?:expected|left|ожидалось)\s*[:=]",
        r"(?i)^\s*[-+]?\s*(?:received|actual|right|получено)\s*[:=]",
        r"^\s*(?:-->\s+|❯\s+|File .+, line \d+|[^\s:]+\.\w+:\d+)",
        r"^\s*at\s+.+:\d+",
    ]).unwrap()
});

/// Preserve isolated log diagnostics for the final digest even when a model
/// reading one chunk cannot answer the entire question.
pub(crate) fn diagnostic_row(row: &str) -> bool {
    static FAILURE: LazyLock<RegexSet> = LazyLock::new(|| RegexSet::new([
        r"(?i)\bexit(?: code|_code)?[ :=]+-?[1-9]\d*\b",
        r"(?i)\b(?:npm (?:err!|error)|fatal error:|error\[E\d+\]|error: )",
        r#"(?i)"(?:status|level|result|outcome|severity)"\s*:\s*"(?:fail(?:ed|ure)?|error|fatal)""#,
        r#"(?i)"(?:error|assertion|exception)"\s*:\s*"[^"]+"#,
    ]).unwrap());
    FAILURE_DETAILS.is_match(row) || FAILURE.is_match(row) || SUMMARY.iter().any(|re| re.is_match(row))
}

/// What from the log goes into the report.
struct Scan {
    lines: usize,
    summary: Vec<ErrLine>,
    details: Vec<ErrLine>,
    errors: NewErrors,
    tail: Vec<String>,
}

impl Scan {
    fn diagnostics(&self, has_base: bool, failed: bool) -> Vec<String> {
        let mut out = Vec::new();
        let mut shown = std::collections::HashSet::new();
        for (label, items) in [
            ("summary lines from the log:", &self.summary),
            ("first failure details:", &self.details),
            ("error lines:", &self.errors.items),
        ] {
            let mut first = true;
            for item in items {
                if !shown.insert(item.line) {
                    continue;
                }
                if first {
                    out.push(label.into());
                    first = false;
                }
                out.push(format!("  {}| {}", item.line, crate::paths::mask_secrets(&item.text)));
            }
        }
        if self.errors.base_incomplete {
            out.push("previous log exceeded the signature budget, comparison skipped".into());
        }
        let compared = has_base && !self.errors.base_incomplete;
        let prefix = if self.errors.incomplete { "at least " } else { "" };
        if compared && (failed || self.errors.total > 0) {
            out.push(format!("new error signatures vs previous log (normalized, last 16 MiB): {prefix}{}", self.errors.total));
        } else if !compared && (self.errors.incomplete || self.errors.total > self.errors.items.len()) {
            out.push(format!("error signatures (normalized): {prefix}{} total", self.errors.total));
        }
        out
    }
}

/// A single pass over the log: line count, runner summaries from the last 400 lines,
/// failure details, new error signatures and the requested tail.
fn scan(log: impl Read, prev: Option<std::fs::File>, tail: usize, failed: bool) -> Scan {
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
    let mut details = Vec::new();
    let mut started = false;
    let mut seen = if failed { vec![false; FAILURE_DETAILS.len()] } else { Vec::new() };
    for_each_line(BufReader::new(log), MAX_LINE_BYTES, |l| {
        n += 1;
        errors.push(n, l);
        if seen.contains(&false) {
            let mut new = false;
            for kind in FAILURE_DETAILS.matches(l).iter() {
                // Discard locations from warnings preceding the first failure.
                if !started && kind < 3 {
                    details.clear();
                    seen.fill(false);
                    started = true;
                }
                new |= !seen[kind];
                seen[kind] = true;
            }
            if new {
                details.push(ErrLine { line: n, text: clip(l.trim(), 240) });
            }
        }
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
        .map(|(i, l)| ErrLine { line: *i, text: clip(l.trim(), 200) })
        .collect();
    let tail = ring.iter().skip(ring.len().saturating_sub(tail)).map(|(_, l)| format!("  {l}")).collect();
    Scan { lines: n, summary, details, errors, tail }
}

/// Rotation: last.log -> prev.log, last.log is a symlink to the new log (a copy would double
/// disk usage; a hard link won't do: in /tmp a file with nlink > 1 cannot
/// be read). Retention runs separately under the same lock.
fn rotate(dir: &Private, log_name: &str) {
    if dir.exists("last.log") {
        let _ = dir.rename("last.log", "prev.log");
    }
    if dir.exists("last.log") {
        let _ = dir.remove("last.log");
    }
    let _ = dir.symlink(log_name, "last.log");
}

/// Previous log: prev.log is a symlink to a log in the same directory (or a regular file
/// left over from older versions).
fn open_prev(dir: &Private) -> Option<std::fs::File> {
    let name = dir.link_target("prev.log").unwrap_or_else(|| "prev.log".into());
    dir.open_read(&name).ok()
}

pub fn main(argv: Vec<String>) -> i32 {
    if argv.first().is_some_and(|arg| arg == "--wait") {
        return events::wait(&argv[1..]);
    }
    let Args { tag, question, digest_override, timeout, tail, watch, progress, cmd } = match parse_args(&argv) {
        Ok(Some(a)) => a,
        Ok(None) => {
            say(&names().fill(USAGE));
            return 0;
        }
        Err(e) => {
            eprintln!("{}: {e}\n{}", names().run, names().fill(USAGE));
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
    let limit = match retention::limit() {
        Ok(n) => n,
        Err(e) => {
            eprintln!("{}: {e}", names().run);
            return 2;
        }
    };
    let (root, dir) = match directories(&tag) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("{}: {e}", names().run);
            return 2;
        }
    };
    // PID namespaces can share a log directory, so include sub-second time too.
    let log_name = format!("{}-{}.log", stamp(), crate::util::run_id());
    let log_path = dir.path.join(&log_name);
    let prev_path = dir.path.join("prev.log");
    let log = match retention::create(&root, &dir, &log_name) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("{}: {}: {e}", names().run, log_path.display());
            return 2;
        }
    };

    let checkpoint = progress.or_else(|| progress::mutants_path(&cmd));
    let expected = if matches!(watch, watch::Mode::Off) { None } else { history::expected(&dir) };
    let mut observer = match watch::Observer::prepare(watch, &log_path, digest_override != Some(false), checkpoint, expected) {
        Ok(o) => o,
        Err(e) => {
            let _ = dir.remove(&log_name);
            eprintln!("{}: {e}", names().run);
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
            let _ = (&log).write_all(format!("{}: failed to start: {e}\n", names().run).as_bytes());
            (127, "failed to start".to_string(), false)
        }
        Ok(mut child) => {
            let pg = Pid::from_raw(child.id() as i32);
            if let Some(o) = &mut observer {
                o.attach(child.id(), dir.open_read(&log_name).ok(), command.get_program());
            }
            let deadline = (timeout > 0).then(|| started.checked_add(Duration::from_secs(timeout))).flatten();
            let mut timed_out = false;
            let status = loop {
                match child.try_wait() {
                    Ok(Some(s)) => break s,
                    Ok(None) => {}
                    Err(e) => {
                        eprintln!("{}: {e}", names().run);
                        if let Some(o) = observer {
                            o.finish(2);
                        }
                        return 2;
                    }
                }
                if let Some(d) = deadline
                    && !timed_out
                    && Instant::now() >= d
                {
                    timed_out = true;
                    stop_group(&mut child, pg);
                } else if let Some(o) = &mut observer
                    && let Err(e) = o.tick(started.elapsed().as_secs())
                {
                    eprintln!("{}: monitoring stopped: {e}", names().run);
                    observer = None;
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
    if let Some(o) = observer {
        o.finish(code);
        if code == 0 {
            history::record(&dir, secs.ceil() as u64);
        }
    }
    let bytes = log.metadata().map(|m| m.len()).unwrap_or(0);
    let prev = retention::publish(&root, &dir, &log_name, bytes, limit);
    let has_base = prev.is_some();
    let previous_retained = has_base && dir.exists("prev.log");
    let result = match dir.open_read(&log_name) {
        Ok(f) => scan(f, prev, tail, code != 0),
        Err(_) => scan(std::io::empty(), prev, tail, code != 0),
    };

    let mut report = vec![
        format!("{}: {status_text} in {secs:.1} s · {} lines, {} KiB", names().run, result.lines, bytes / 1024),
        format!(
            "log: {}{}",
            log_path.display(),
            if previous_retained { format!("  (previous run: {})", prev_path.display()) } else { String::new() }
        ),
    ];
    report.extend(result.diagnostics(has_base, code != 0));
    if tail > 0 {
        report.push(format!("last {tail} lines:"));
        report.extend(result.tail);
    }
    say(&report.join("\n"));

    if digest_override.unwrap_or(code != 0 || question.is_some()) {
        let q = question.as_deref().unwrap_or(if code == 0 {
            "Which checks ran, and what results, warnings or retries does the log report?"
        } else {
            "Which checks failed? Show the first error, assertion values and code location for each when present. Do not infer a cause."
        });
        let file = FileRef { display: format!("{tag}/{}", log_path.file_name().unwrap().to_string_lossy()), real: log_path.clone() };
        let diagnostics: Vec<_> = result.details.iter().chain(&result.summary).chain(&result.errors.items).map(|row| row.line).collect();
        match digest_run(q, file, &tag, &diagnostics) {
            Ok(o) => say(&format!("\n{}", o.text)),
            Err(Error::Blocked(_)) => say(&format!(
                "\nDigest: this sandbox blocks the model server. For a digest call MCP {} with paths=[\"{}\"] and your question.",
                names().ask_tool,
                log_path.display()
            )),
            Err(e @ (Error::Down(_) | Error::NotReady(_))) => {
                say(&format!("\nDigest skipped: {e}"));
                say(&format!(
                    "digest later: MCP {} with paths=[\"{log}\"] or {} \"question\" {log}",
                    names().ask_tool,
                    names().ask,
                    log = log_path.display()
                ));
            }
            Err(e) => say(&format!("\nDigest failed: {e}")),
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

/// Tag's log directory: <RUN_SUMMARY_DIR or $TMPDIR/run-summary or /tmp/run-summary>/<tag>, both levels private
/// (0700, owned by us, not a symlink), otherwise refuse with a hint.
fn log_dir(tag: &str) -> Result<Private, String> {
    directories(tag).map(|(_, dir)| dir)
}

fn directories(tag: &str) -> Result<(Private, Private), String> {
    let root = setting_os("RUN_SUMMARY_DIR").filter(|v| !v.is_empty()).map(PathBuf::from).unwrap_or_else(|| tmp_root().join(names().run));
    directories_at(&root, tag)
}

#[cfg(test)]
fn log_dir_at(root: &Path, tag: &str) -> Result<Private, String> {
    directories_at(root, tag).map(|(_, dir)| dir)
}

fn directories_at(root: &Path, tag: &str) -> Result<(Private, Private), String> {
    let fix = "set TMPDIR (or RUN_SUMMARY_DIR) to a directory that only you can write, e.g. TMPDIR=$XDG_RUNTIME_DIR";
    let (Some(parent), Some(name)) = (root.parent(), root.file_name().and_then(|n| n.to_str())) else {
        return Err(format!("bad log directory {}; {fix}", root.display()));
    };
    let parent = if parent.as_os_str().is_empty() { Path::new(".") } else { parent };
    // The parent ($TMPDIR itself or the directory from RUN_SUMMARY_DIR) is created the ordinary way:
    // the user chose it. Everything below goes through Dir.
    if !parent.is_dir() {
        std::fs::create_dir_all(parent).map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    let top = open_in(parent, name, fix)?;
    let child = private_in(&top.dir, &top.path, tag, fix)?;
    Ok((top, child))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn log_dir_must_be_private() {
        let base = std::env::temp_dir().join(format!("qt-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("real")).unwrap();
        let d = log_dir_at(&base.join("logs"), "tag").unwrap();
        assert!(d.path.ends_with("logs/tag"));
        // log directory is a symlink
        std::os::unix::fs::symlink(base.join("real"), base.join("link")).unwrap();
        let e = log_dir_at(&base.join("link"), "tag").err().unwrap();
        assert!(e.contains("not a private directory") && e.contains("set TMPDIR"), "{e}");
        // directory is world-writable
        std::fs::set_permissions(base.join("real"), std::fs::Permissions::from_mode(0o777)).unwrap();
        let e = log_dir_at(&base.join("real"), "tag").err().unwrap();
        assert!(e.contains("writable by group or others") && e.contains("set TMPDIR"), "{e}");
        // tag directory inside is a symlink
        std::os::unix::fs::symlink(base.join("real"), base.join("logs/evil")).unwrap();
        assert!(log_dir_at(&base.join("logs"), "evil").is_err());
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

    #[test]
    fn last_explicit_digest_switch_wins() {
        let override_for = |flags: &[&str]| {
            let mut args = v(flags);
            args.extend(v(&["--", "false"]));
            parse_args(&args).unwrap().unwrap().digest_override
        };
        assert_eq!(override_for(&[]), None);
        assert_eq!(override_for(&["--digest"]), Some(true));
        assert_eq!(override_for(&["--no-digest", "-q", "which test?"]), Some(false));
        assert_eq!(override_for(&["-q", "which test?", "--digest", "--no-digest"]), Some(false));
        assert_eq!(override_for(&["--no-digest", "--digest"]), Some(true));
        assert!(parse_args(&v(&["-q", "", "--", "true"])).is_err());
        assert!(parse_args(&v(&["-q", "--no-digest", "--", "true"])).is_err());
        assert!(parse_args(&v(&["-q", "--", "true"])).is_err());
    }

    #[test]
    fn warning_location_does_not_hide_the_first_error_location() {
        let input = b"warning: unused\n --> old.rs:1:1\nerror[E001]: bad\n --> bad.rs:9:1\n";
        let s = scan(&input[..], None, 0, true);
        assert_eq!(s.details.iter().map(|e| e.line).collect::<Vec<_>>(), vec![3, 4]);
    }

    #[test]
    fn first_failure_details_are_bounded_and_deduplicated() {
        let input = format!(
            "FAIL paste.spec.ts\nAssertionError: paste\n  Expected: Список\n  Received: Списки\n    at paste (src/editor.ts:22:3)\n{}{}Tests: 1 failed\n",
            "    at extra (src/other.ts:41:4)\n".repeat(50), "ok\n".repeat(500)
        );
        let mut s = scan(input.as_bytes(), None, 0, true);
        assert_eq!(s.details.len(), 5);
        let printed = s.diagnostics(false, true).join("\n");
        for expected in ["1| FAIL paste.spec.ts", "2| AssertionError: paste", "3| Expected: Список", "4| Received: Списки",
                         "5| at paste (src/editor.ts:22:3)", "556| Tests: 1 failed"] {
            assert_eq!(printed.matches(expected).count(), 1, "{printed}");
        }
        assert!(!printed.contains("extra"));
        // An unchanged signature must not suppress the details of a repeated failure.
        s.errors = NewErrors::new(8);
        let printed = s.diagnostics(true, true).join("\n");
        assert!(printed.contains("Expected: Список") && printed.contains("new error signatures"));
        assert!(scan(input.as_bytes(), None, 0, false).details.is_empty());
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
        let d = log_dir_at(&base.join("logs"), "t").unwrap();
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
        let s = scan(d.open_read("20260101-000001-1.log").unwrap(), open_prev(&d), 2, true);
        assert_eq!(s.lines, 5);
        assert_eq!(s.errors.total, 1);
        assert_eq!((s.errors.items[0].line, s.errors.items[0].text.as_str()), (2, "Error: brand new"));
        assert_eq!(s.summary.len(), 1);
        assert_eq!((s.summary[0].line, s.summary[0].text.as_str()), (4, "Tests: 3 passed"));
        assert_eq!(s.tail, vec!["  Tests: 3 passed".to_string(), "  last line".to_string()]);
        // a long line is truncated in memory
        let s = scan(d.open_read("20260101-000001-1.log").unwrap(), None, 5, true);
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
            if !cfg!(target_os = "linux") {
                return rustix::process::test_kill_process(Pid::from_raw(pid.parse().unwrap()).unwrap()).is_err();
            }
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
