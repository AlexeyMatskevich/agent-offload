//! A private, per-run snapshot shared with bwait. A heartbeat retains the latest
//! alert so that a waiter attaching after the alert can still see it.

use crate::names::names;
use crate::privdir::Private;
use crate::util::{clip, run_id, say, stamp};
use serde_json::{Value, json};
use std::io::{self, BufReader, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

const DIR: &str = ".watch";
const STALE: Duration = Duration::from_secs(30);
const START_GRACE: Duration = Duration::from_secs(10);
const RETAIN: Duration = Duration::from_secs(7 * 86400);
const USAGE: &str = "bwait {wait} ID [--after N] [--max SEC]  ({run} --wait ID ...)
Wait for an alert (76) or command exit (0 success, 1 failure).
Use --after N to skip an alert already seen. Missing or stale state returns 4.
Wait budget in seconds: 0 checks once, default 280, maximum 604800. Still running returns 75.";

fn valid(id: &str) -> bool {
    (1..=64).contains(&id.len())
        && !matches!(id, "--help" | "-h")
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn cleanup(dir: &Private) {
    // Expire completed runs and abandoned state, including a temporary file
    // left by a killed writer. Live jobs refresh their mtime every few seconds.
    let Ok(names) = dir.names() else { return };
    for name in names {
        if !name.strip_suffix(".json").or_else(|| name.strip_suffix(".tmp")).is_some_and(valid) {
            continue;
        }
        if let Ok(f) = dir.open_read(&name)
            && let Ok(time) = f.metadata().and_then(|m| m.modified())
            && time.elapsed().is_ok_and(|age| age > RETAIN)
        {
            let _ = dir.remove(&name);
        }
    }
}

pub(super) struct Events {
    dir: Private,
    file: String,
    state: Value,
}

impl Events {
    pub(super) fn start(id: &str, log: &Path) -> Result<Self, String> {
        if !valid(id) {
            return Err("--watch needs a unique ID of 1–64 ASCII letters, digits, '-' or '_'".into());
        }
        Self::create(super::log_dir(DIR)?, id, log)
    }

    fn create(dir: Private, id: &str, log: &Path) -> Result<Self, String> {
        // One starter sweeps per day. The marker expires like the other .tmp files.
        if dir.create_new(&format!("gc-{}.tmp", &stamp()[..8])).is_ok() {
            cleanup(&dir);
        }
        let state = json!({"status":"running", "event":0, "log":log.to_string_lossy()});
        let this = Self { dir, file: format!("{id}.json"), state };
        this.publish(true).map_err(|e| match e.kind() {
            io::ErrorKind::AlreadyExists => format!("watch ID {id} already used, choose a new ID"),
            _ => format!("cannot register watch {id}: {e}"),
        })?;
        Ok(this)
    }

    fn publish(&self, first: bool) -> io::Result<()> {
        let tmp = format!("{}.tmp", run_id());
        let mut file = self.dir.create_new(&tmp)?;
        let result = file.write_all(self.state.to_string().as_bytes()).and_then(|_| {
            if first {
                // Exclusive creation and atomic publication, even with concurrent starters.
                self.dir.dir.hard_link(&tmp, &self.dir.dir, &self.file)
            } else {
                self.dir.rename(&tmp, &self.file)
            }
        });
        if first || result.is_err() {
            let _ = self.dir.remove(&tmp);
        }
        result
    }

    pub(super) fn heartbeat(&mut self) -> Result<(), String> {
        self.publish(false).map_err(|e| format!("cannot update {}: {e}", self.file))
    }

    pub(super) fn alert(&mut self, report: &str) -> Result<(), String> {
        self.state["status"] = json!("attention");
        self.state["event"] = json!(self.state["event"].as_u64().unwrap_or(0) + 1);
        self.state["report"] = json!(clip(report, 4096));
        self.heartbeat()
    }

    pub(super) fn done(&mut self, code: i32) -> Result<(), String> {
        self.state["status"] = json!("done");
        self.state["code"] = json!(code);
        self.state["report"] = Value::Null;
        self.heartbeat()
    }
}

// Read one inode for both the heartbeat and the snapshot. No PIDs or process
// namespaces need to match between the launching and waiting sandboxes.
fn read(dir: &Private, file: &str) -> io::Result<(Value, Duration)> {
    let f = dir.open_read(file)?;
    let age = f.metadata()?.modified()?.elapsed().unwrap_or_default();
    let data: Value = serde_json::from_reader(BufReader::new(f.take(64 * 1024)))?;
    Ok((data, age))
}

fn poll(dir: &Private, id: &str, after: u64, budget: Duration) -> Result<i32, String> {
    let name = format!("{id}.json");
    let start = Instant::now();
    loop {
        match read(dir, &name) {
            Ok((state, age)) => {
                let log = state["log"].as_str().ok_or("invalid watch log")?.replace(['\r', '\n'], " ");
                let event = state["event"].as_u64().ok_or("invalid watch event")?;
                match state["status"].as_str() {
                    Some("done") => {
                        let code = state["code"].as_i64().ok_or("invalid watch exit code")?;
                        say(&format!("bwait: DONE {id} · exit {code}\nlog: {log}"));
                        return Ok(i32::from(code != 0));
                    }
                    Some("running" | "attention") => {}
                    _ => return Err("invalid watch status".into()),
                }
                if age >= STALE {
                    say(&format!(
                        "bwait: LOST {id} · no heartbeat for {} s. Check the original call.\nlog: {log}",
                        age.as_secs()
                    ));
                    return Ok(4);
                }
                if after > event {
                    return Err(format!("--after {after} exceeds the latest event {event} for {id}"));
                }
                if state["status"] == "attention" && event > after {
                    let report = state["report"].as_str().ok_or("invalid watch report")?;
                    say(&format!(
                        "bwait: ATTENTION {id} · event {event} · command still running\nlog: {log}\n{report}\nResume: bwait {} {id} --after {event}",
                        names().wait
                    ));
                    return Ok(76);
                }
                if start.elapsed() >= budget {
                    say(&format!("bwait: STILL RUNNING {id}. Run the same wait command again.\nlog: {log}"));
                    return Ok(75);
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if start.elapsed() >= budget.min(START_GRACE) {
                    say(&format!(
                        "bwait: LOST {id} · no state in {}. Check ID, RUN_SUMMARY_DIR and the original call.",
                        dir.path.display()
                    ));
                    return Ok(4);
                }
            }
            Err(e) => return Err(format!("cannot read watch {id}: {e}")),
        }
        let delay = if start.elapsed().as_secs() < 30 { 250 } else { 1000 };
        std::thread::sleep(Duration::from_millis(delay).min(budget.saturating_sub(start.elapsed())));
    }
}

pub(super) fn wait(argv: &[String]) -> i32 {
    if matches!(argv, [arg] if arg == "--help" || arg == "-h") {
        say(&names().fill(USAGE));
        return 0;
    }
    let invalid = || {
        say(&names().fill(&format!("bwait: invalid arguments\n{USAGE}")));
        2
    };
    let Some((id, args)) = argv.split_first().filter(|(s, _)| valid(s)) else { return invalid() };
    let (mut after, mut max) = (None, None);
    for pair in args.chunks(2) {
        let [flag, value] = pair else { return invalid() };
        let Ok(n) = value.parse::<u64>() else { return invalid() };
        match flag.as_str() {
            "--after" if after.is_none() => after = Some(n),
            "--max" if max.is_none() && n <= super::MAX_TIMEOUT => max = Some(n),
            _ => return invalid(),
        }
    }
    let budget = Duration::from_secs(max.unwrap_or(280));
    super::log_dir(DIR).and_then(|dir| poll(&dir, id, after.unwrap_or(0), budget)).unwrap_or_else(|e| {
        say(&format!("bwait: {e}"));
        2
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::SystemTime;

    fn fixture() -> Private {
        let tmp = std::env::temp_dir().join(format!("qt-watch-{}", run_id()));
        super::super::log_dir_at(&tmp, DIR).unwrap()
    }

    #[test]
    fn alerts_survive_heartbeat_and_completion_wins() {
        let dir = fixture();
        let root = dir.path.parent().unwrap().to_owned();
        let start = || Events::create(super::super::log_dir_at(&root, DIR).unwrap(), "id", Path::new("a b.log"));
        let mut events = start().unwrap();
        let check = |n| poll(&dir, "id", n, Duration::ZERO).unwrap();
        assert!(start().is_err());
        assert_eq!(check(0), 75);
        events.alert("first").unwrap();
        events.heartbeat().unwrap();
        assert_eq!(check(0), 76);
        assert_eq!(check(1), 75);
        events.alert("second").unwrap();
        assert_eq!(check(1), 76);
        events.done(17).unwrap();
        assert_eq!(check(1), 1);
        assert_eq!(read(&dir, "id.json").unwrap().0["code"], 17);
        assert!(start().is_err());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stale_missing_and_unsafe_state() {
        let dir = fixture();
        let file = "id.json";
        assert_eq!(poll(&dir, "id", 0, Duration::ZERO), Ok(4));
        let mut events = Events::create(dir, "id", Path::new("log")).unwrap();
        let dir = &events.dir;
        dir.open_read(file).unwrap().set_modified(SystemTime::now() - RETAIN - STALE).unwrap();
        assert_eq!(poll(dir, "id", 0, Duration::ZERO), Ok(4));
        cleanup(dir);
        assert!(!dir.exists(file));
        events.done(0).unwrap();
        assert_eq!(poll(&events.dir, "id", 0, Duration::ZERO), Ok(0));
        events.dir.symlink(file, "bad.json").unwrap();
        assert!(poll(&events.dir, "bad", 0, Duration::ZERO).is_err());
        std::fs::remove_dir_all(events.dir.path.parent().unwrap()).unwrap();
    }

    #[test]
    fn arguments_are_bounded() {
        for s in ["", "../id", "id --max", "id --max 604801", "id --max -1", "id --after foo", "id --max 1 --max 2"] {
            let args: Vec<_> = s.split_whitespace().map(String::from).collect();
            assert_eq!(wait(&args), 2);
        }
        assert!(!valid(&"x".repeat(65)));
    }
}
