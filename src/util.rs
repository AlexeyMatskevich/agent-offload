//! Small helpers shared by the CLI and MCP.

use regex::Regex;
use std::sync::LazyLock;

static ANSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(\x07|\x1b\\)|\r([^\n]|$)").unwrap());

/// Strip terminal colors and \r "redraws" (progress bars).
pub fn strip_ansi(s: &str) -> String {
    ANSI.replace_all(s, |c: &regex::Captures| c.get(2).map(|m| m.as_str().to_string()).unwrap_or_default())
        .into_owned()
}

/// First n characters (not bytes) of a string.
pub fn clip(s: &str, n: usize) -> String {
    match s.char_indices().nth(n) {
        Some((i, _)) => format!("{}…", &s[..i]),
        None => s.to_string(),
    }
}

/// Lines that look like an error or a test failure.
pub static ERRORISH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(error|errors|fail|failed|failing|failure|exception|panic|panicked|assert(ion)?|timeout|timed out|traceback|uncaught|unhandled|not ok)\b|[✗✘✖×]|\bERR!").unwrap()
});

static MASKS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"\b\d{4}-\d\d-\d\dT[\d:.]+Z?\b", "<ts>"),
        (r"\b\d\d:\d\d:\d\d(\.\d+)?\b", "<t>"),
        (r"(?i)\b0x[0-9a-f]+\b", "<hex>"),
        (r"(?i)\b[0-9a-f]{7,40}\b", "<sha>"),
        (r#"/tmp/[^\s'"]+"#, "<tmp>"),
        (r"\d+(\.\d+)?\s?(ms|s|m|сек|мс)\b", "<dur>"),
        (r"\d+", "N"),
    ]
    .iter()
    .map(|(r, t)| (Regex::new(r).unwrap(), *t))
    .collect()
});

/// Mask for comparing lines across runs: numbers, times, hashes, temp paths.
pub fn mask_volatile(line: &str) -> String {
    let mut s = line.to_string();
    for (re, to) in MASKS.iter() {
        s = re.replace_all(&s, *to).into_owned();
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

pub struct ErrLine {
    pub line: usize,
    pub text: String,
}

/// Error lines of the current log that were not in the baseline (by mask). Lines
/// are fed one at a time: the log is never held in memory whole.
#[derive(Default)]
pub struct NewErrors {
    base: std::collections::HashSet<String>,
    seen: std::collections::HashSet<String>,
    pub total: usize,
    pub items: Vec<ErrLine>,
    limit: usize,
}

impl NewErrors {
    pub fn new(limit: usize) -> Self {
        NewErrors { limit, ..Default::default() }
    }

    /// A line of the baseline (previous) log.
    pub fn add_base(&mut self, l: &str) {
        if ERRORISH.is_match(l) {
            self.base.insert(mask_volatile(l));
        }
    }

    /// Line number `n` (1-based) of the current log.
    pub fn push(&mut self, n: usize, l: &str) {
        if !ERRORISH.is_match(l) {
            return;
        }
        let m = mask_volatile(l);
        if self.base.contains(&m) || !self.seen.insert(m) {
            return;
        }
        self.total += 1;
        if self.items.len() < self.limit {
            self.items.push(ErrLine { line: n, text: clip(l.trim(), 240) });
        }
    }
}

pub fn slug(s: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for ch in s.to_lowercase().chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            dash = false;
        } else if !dash && !out.is_empty() {
            out.push('-');
            dash = true;
        }
    }
    let out: String = out.trim_end_matches('-').chars().take(40).collect();
    if out.is_empty() { "run".into() } else { out }
}

/// UTC time as YYYYMMDD-HHMMSS without external libraries.
pub fn stamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // civil_from_days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + if m <= 2 { 1 } else { 0 };
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Unique tag for the session id (the model server keeps the conversation in a slot by it).
pub fn run_id() -> String {
    let n = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.subsec_nanos()).unwrap_or(0);
    format!("{}-{:x}", std::process::id(), n)
}

pub fn fmt_tok(n: u64) -> String {
    if n >= 1000 { format!("{:.1}K", n as f64 / 1000.0) } else { n.to_string() }
}

/// Line to stdout. A closed pipe (`| head`) is not an error: println! would panic
/// (Rust ignores SIGPIPE), and the command's exit code would be lost.
pub fn say(s: &str) {
    use std::io::Write;
    let mut o = std::io::stdout().lock();
    let _ = writeln!(o, "{s}").and_then(|()| o.flush());
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn basics() {
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m ok"), "red ok");
        assert_eq!(slug("node --test tests/a.mjs"), "node-test-tests-a-mjs");
        assert_eq!(mask_volatile("fail 12 at 0x1f (34ms)"), mask_volatile("fail 3 at 0xff (7ms)"));
        let mut ne = NewErrors::new(5);
        ne.add_base("Error: boom 7");
        for (i, l) in ["ok", "Error: boom 1", "Error: new", "Error: new"].iter().enumerate() {
            ne.push(i + 1, l);
        }
        assert_eq!(ne.total, 1);
        assert_eq!(ne.items[0].line, 3);
        assert_eq!(stamp().len(), 15);
        assert_eq!(clip("абвгд", 3), "абв…");
    }
}
