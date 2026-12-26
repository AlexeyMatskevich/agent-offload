//! Bounded hints from the log and an optional results file. Neither
//! determines when to ask the model or invalidates an ongoing check.
use crate::util::{clip, mask_volatile, strip_ansi};
use regex::Regex;
use std::collections::VecDeque;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const WINDOW: u64 = 32 * 1024;
const LINES: usize = 12;

/// Only direct invocations. A shell command is opaque, and projects can
/// override the output directory in a config file. Use --progress-file there.
pub(super) fn mutants_path(cmd: &[String]) -> Option<PathBuf> {
    let program = Path::new(cmd.first()?).file_name()?.to_str()?;
    let args = match program {
        "cargo" if cmd.get(1)?.as_str() == "mutants" => &cmd[2..],
        "cargo-mutants" => &cmd[1..],
        _ => return None,
    };
    let mut out = std::env::var_os("CARGO_MUTANTS_OUTPUT").map(PathBuf::from).unwrap_or_default();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--" => break,
            "--output" | "-o" => out = iter.next()?.into(),
            s => {
                if let Some(path) = s.strip_prefix("--output=").or_else(|| s.strip_prefix("-o")) {
                    out = path.into();
                }
            }
        }
    }
    Some(out.join("mutants.out/outcomes.json"))
}

/// Observe writes and atomic replacements. Never load the (potentially huge,
/// half-written) report. An old result already present at launch doesn't count.
pub(super) struct Checkpoint {
    path: PathBuf,
    previous: Option<(u64, u64, i64, i64)>,
}

impl Checkpoint {
    pub(super) fn new(path: PathBuf) -> Self {
        let mut checkpoint = Self { path, previous: None };
        checkpoint.changed();
        checkpoint
    }

    pub(super) fn changed(&mut self) -> bool {
        let Ok(m) = self.path.symlink_metadata() else { return false };
        if !m.is_file() || m.len() == 0 {
            return false;
        }
        let fingerprint = (m.ino(), m.len(), m.mtime(), m.mtime_nsec());
        self.previous.replace(fingerprint) != Some(fingerprint)
    }
}

#[derive(Default)]
pub(super) struct Progress {
    pub(super) bytes: u64,
    pub(super) output_at: u64,
    pub(super) advanced_at: u64,
    pub(super) generation: u64,
    pub(super) checkpoints: u64,
    pub(super) checkpoint_at: Option<u64>,
    pub(super) repeats: u64,
    pub(super) tail: VecDeque<String>,
    recent: VecDeque<u64>,
    counter: Option<(u64, u64)>,
}

impl Progress {
    pub(super) fn counter(&self) -> Option<String> {
        self.counter.map(|(n, total)| format!("{n}/{total}"))
    }

    pub(super) fn sample(&mut self, log: &File, now: u64) -> std::io::Result<()> {
        let len = log.metadata()?.len();
        if len != self.bytes {
            let start = len.saturating_sub(WINDOW);
            let mut buf = vec![0; (len - start) as usize];
            log.read_exact_at(&mut buf, start)?;
            self.update(&buf, start, now);
        }
        Ok(())
    }

    pub(super) fn checkpoint(&mut self, now: u64) {
        self.checkpoints += 1;
        self.checkpoint_at = Some(now);
        self.generation += 1;
        self.advanced_at = now;
    }

    fn update(&mut self, bytes: &[u8], start: u64, now: u64) {
        let old = self.bytes;
        self.bytes = start + bytes.len() as u64;
        self.output_at = now;
        self.tail.clear();
        if bytes.contains(&0) {
            return;
        }
        // Drop a cut first row. Mask before clipping, across lines. If the BEGIN
        // marker fell outside our window, hide orphaned key material as well.
        let skip = if start == 0 {
            0
        } else {
            bytes.iter().position(|b| matches!(b, b'\n' | b'\r')).map_or(bytes.len(), |i| i + 1)
        };
        let raw = &bytes[skip..];
        let mut text = strip_ansi(&String::from_utf8_lossy(raw).replace('\r', "\n"));
        if start > 0 {
            static ORPHAN: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"(?m)^[ \t]*[A-Za-z0-9+/]{16,}={0,2}[ \t]*$").unwrap());
            if let Some(end) = text.find("-----END ") {
                text.replace_range(..end, &"\n".repeat(text[..end].matches('\n').count()));
            }
            text = ORPHAN.replace_all(&text, "<redacted>").into_owned();
        }
        static HEADERS: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r#"(?im)\b((?:proxy-)?authorization|(?:set-)?cookie|x-api-key)["']?[ \t]*[:=][^\n]*"#).unwrap()
        });
        let text = crate::paths::mask_secrets(&HEADERS.replace_all(&text, "$1: <redacted>"));
        // Map sanitized lines to original offsets, including CR progress redraws.
        let mut end = start + skip as u64;
        for (line, chunk) in text.split('\n').zip(raw.split_inclusive(|b| matches!(b, b'\r' | b'\n'))) {
            end += chunk.len() as u64;
            let line: String = line.chars().filter(|c| !c.is_control()).collect();
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if end > old {
                self.observe(line, now);
            }
            if self.tail.len() == LINES {
                self.tail.pop_front();
            }
            self.tail.push_back(clip(line, 200));
        }
    }

    fn observe(&mut self, line: &str, now: u64) {
        static COUNTER: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)\b([0-9]{1,12})\s*(?:%|(?:/|of\s+)([0-9]{1,12})\b)").unwrap());
        static UUID: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"(?i)\b[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}\b").unwrap());
        static NON_WORK: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"(?i)\b(?:retry(?:ing)?|retries|attempts?|backoff|cpu|gpu|memory|usage|попытк\w*|повтор\w*)\b")
                .unwrap()
        });
        let signature = super::fnv(&mask_volatile(&UUID.replace_all(line, "<uuid>")));
        let novel = !self.recent.contains(&signature);
        if novel {
            if self.recent.len() == 64 {
                self.recent.pop_front();
            }
            self.recent.push_back(signature);
        }
        let suspect = NON_WORK.find(line);
        let mut advanced = false;
        for caps in COUNTER.captures_iter(line) {
            // Increasing attempt numbers and resource usage are not work
            // completed. Keep a leading work counter in "47/84 retry 3".
            if suspect.is_some_and(|marker| marker.start() < caps.get(0).unwrap().start()) {
                break;
            }
            let n = caps[1].parse::<u64>().unwrap();
            let total = caps.get(2).map_or(100, |m| m.as_str().parse().unwrap());
            if n <= total
                && total > 0
                && self.counter.is_none_or(|(last, size)| size == total && n > last || size != total && novel)
            {
                self.counter = Some((n, total));
                advanced = true;
            }
        }
        if advanced || novel {
            self.advanced_at = now;
            self.generation += 1;
            self.repeats = 0;
        } else {
            self.repeats += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counter_and_result_updates_are_independent_hints() {
        let mut p = Progress::default();
        p.update(b"object 1/70\n", 0, 1);
        p.checkpoint(3);
        p.update(b"object 1/70\nobject 2/70\n", 0, 6);
        assert_eq!(p.checkpoint_at, Some(3));
        assert_eq!(p.advanced_at, 6);
        assert_eq!(p.counter().as_deref(), Some("2/70"));
    }

    #[test]
    fn retry_counters_cannot_postpone_the_deadline_or_hide_a_stale_checkpoint() {
        let mut p = Progress::default();
        p.update(b"Retry 1/99\n", 0, 1);
        p.update(b"Retry 1/99\nRetry 2/99\n", 0, 6);
        assert_eq!(p.advanced_at, 1);
        p.checkpoint(8);
        p.update(b"Retry 1/99\nRetry 2/99\n1/10\n", 0, 11);
        p.update(b"Retry 1/99\nRetry 2/99\n1/10\n2/10\n", 0, 13);
        assert_eq!(p.checkpoint_at, Some(8));
        assert_eq!(p.advanced_at, 13);
    }

    #[test]
    fn direct_mutant_commands_and_output_directory() {
        let path = |cmd: &str| mutants_path(&cmd.split_whitespace().map(String::from).collect::<Vec<_>>());
        for cmd in ["cargo mutants -j1 -o run", "/bin/cargo mutants --output=run", "cargo-mutants mutants --output run"]
        {
            assert_eq!(path(cmd), Some("run/mutants.out/outcomes.json".into()));
        }
        assert!(path("cargo test").is_none());
        assert!(path("bash -c cargo mutants").is_none());
    }

    #[test]
    fn track_checkpoints_across_replacement_without_reading_contents() {
        let path = std::env::temp_dir().join(crate::util::run_id());
        std::fs::write(&path, "old").unwrap();
        let mut c = Checkpoint::new(path.clone());
        assert!(!c.changed());
        std::fs::write(path.with_extension("new"), "new").unwrap();
        std::fs::rename(path.with_extension("new"), &path).unwrap();
        assert!(c.changed());
        assert!(!c.changed());
        std::fs::remove_file(path).unwrap();
        assert!(!c.changed());
        let mut p = Progress::default();
        p.checkpoint(15);
        p.observe("new output", 19);
        assert_eq!(p.checkpoint_at, Some(15));
        assert_eq!(p.advanced_at, 19);
    }

    #[test]
    fn retry_loop_with_timestamps_is_not_progress() {
        let mut p = Progress::default();
        p.update(b"12:02 47/84 retry 1\n", 0, 1);
        p.update(b"12:02 47/84 retry 1\n12:03 47/84 retry 2\n", 0, 12);
        assert_eq!((p.output_at, p.advanced_at, p.repeats), (12, 1, 1));
        p.update(b"12:02 47/84 retry 1\n12:03 47/84 retry 2\n12:04 48/84 retry 3\r", 0, 18);
        assert_eq!(p.counter().as_deref(), Some("48/84"));
        assert_eq!((p.advanced_at, p.repeats), (18, 0));
    }

    #[test]
    fn varying_request_ids_and_temp_paths_do_not_hide_a_loop() {
        let mut p = Progress::default();
        p.observe("47/84 retry id=aa112233-abcd-4012-9371-abcdef012345 /tmp/foo", 1);
        p.observe("47/84 retry id=bb998811-dead-4132-8490-deadbeef0234 /tmp/bar", 2);
        assert_eq!((p.advanced_at, p.repeats), (1, 1));
        p.observe("48/84 retry id=bb998811-dead-4132-8490-deadbeef0234 /tmp/bar", 2);
        assert_eq!((p.advanced_at, p.repeats), (2, 0));
    }

    #[test]
    fn mask_before_clipping_and_limit_report() {
        let mut p = Progress::default();
        p.update(
            format!("{}\rpassword=abcdefghijk\n-----BEGIN PRIVATE KEY-----\nraw key\n", "обычный вывод\n".repeat(80))
                .as_bytes(),
            0,
            1,
        );
        assert_eq!(p.tail.len(), LINES);
        let out = format!("{:?}", p.tail);
        assert!(!out.contains("abcdefghijk") && !out.contains("raw key"), "{out}");
        p.update(b"cutsecret\nYWJjZGVmZ2hpamtsbW5vcA==\n-----END PRIVATE KEY-----\nclean\n", 99, 2);
        assert!(!format!("{:?}", p.tail).contains("YWJj"));
        assert_eq!(p.tail.back().unwrap(), "clean");
        p.update(b"Authorization: Bearer raw-token\nCookie: id=x\n", 0, 3);
        let out = format!("{:?}", p.tail);
        assert!(!out.contains("raw-token") && !out.contains("id=x"), "{out}");
    }
}
