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
        (r#"(/private)?/(tmp|var/folders)/[^\s'"]+"#, "<tmp>"),
        (r"\d+(\.\d+)?\s?(ms|s|m|сек|мс)\b", "<dur>"),
        (r"\d+", "N"),
    ]
    .iter()
    .map(|(r, t)| (Regex::new(r).unwrap(), *t))
    .collect()
});

/// Mask for comparing lines across runs: numbers, times, hashes, temp paths.
pub fn mask_volatile(line: &str) -> String {
    let mut s = std::borrow::Cow::Borrowed(line);
    for (re, to) in MASKS.iter() {
        if let std::borrow::Cow::Owned(next) = re.replace_all(&s, *to) {
            s = std::borrow::Cow::Owned(next);
        }
    }
    let mut out = String::with_capacity(s.len());
    for word in s.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

pub struct ErrLine {
    pub line: usize,
    pub text: String,
}

// Bound both the table size and the retained text of each log. Keep actual
// normalized strings so a hash collision cannot hide a distinct failure.
const MAX_SIGNATURES: usize = 4096;
const SIGNATURE_BYTES: usize = 512 << 10;

#[derive(Default)]
struct Signatures {
    rows: std::collections::HashSet<Box<str>>,
    bytes: usize,
}

impl Signatures {
    /// Ok(true) for a new row, Ok(false) for a duplicate. Only a distinct
    /// row can overflow. Always allow the first few examples: a 64 KiB
    /// input row may expand during normalization or UTF-8 replacement.
    fn insert(&mut self, row: String, examples: usize) -> Result<bool, ()> {
        let bytes = self.bytes + row.len();
        if self.rows.len() >= MAX_SIGNATURES || (bytes > SIGNATURE_BYTES && self.rows.len() >= examples) {
            return if self.rows.contains(row.as_str()) { Ok(false) } else { Err(()) };
        }
        if self.rows.insert(row.into_boxed_str()) {
            self.bytes = bytes;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

/// Distinct current errors, excluding previous ones when the baseline fits.
#[derive(Default)]
pub struct NewErrors {
    base: Signatures,
    seen: Signatures,
    pub base_incomplete: bool,
    pub incomplete: bool,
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
        if !self.base_incomplete && ERRORISH.is_match(l) && self.base.insert(mask_volatile(l), 0).is_err() {
            // A partial comparison would mislabel old errors as new.
            self.base = Signatures::default();
            self.base_incomplete = true;
        }
    }

    /// Line number `n` (1-based) of the current log.
    pub fn push(&mut self, n: usize, l: &str) {
        if self.incomplete || !ERRORISH.is_match(l) {
            return;
        }
        let m = mask_volatile(l);
        if self.base.rows.contains(m.as_str()) {
            return;
        }
        match self.seen.insert(m, self.limit) {
            Ok(false) => return,
            Ok(true) => {}
            // This row is distinct. Include it in the lower bound, then stop
            // normalizing later errors. The log scanner keeps counting lines.
            Err(()) => self.incomplete = true,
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
    fn exact_at_capacity_and_lower_bound_on_first_untracked_signature() {
        let mut ne = NewErrors::new(8);
        for i in 0..MAX_SIGNATURES {
            // Digits and hex strings are normalized. Use distinct letters.
            ne.push(i + 1, &format!("Error: {}", char::from_u32(0x4e00 + i as u32).unwrap()));
        }
        ne.push(MAX_SIGNATURES + 1, "Error: 一");
        assert!(!ne.incomplete);
        assert_eq!(ne.total, MAX_SIGNATURES);
        ne.push(MAX_SIGNATURES + 2, "Error: overflow");
        ne.push(MAX_SIGNATURES + 3, "Error: later");
        assert!(ne.incomplete);
        assert_eq!(ne.total, MAX_SIGNATURES + 1);
        assert_eq!(ne.items.len(), 8);
        assert_eq!(ne.items[7].line, 8);
    }

    #[test]
    fn oversized_baseline_disables_comparison_and_keeps_current_examples() {
        let mut ne = NewErrors::new(8);
        let row = |c: char| format!("Error: {c}{}", "x".repeat((64 << 10) - 8));
        for c in 'a'..='j' {
            ne.add_base(&row(c));
        }
        assert!(ne.base_incomplete);
        assert!(ne.base.rows.is_empty());
        for (i, c) in ('a'..='h').enumerate() {
            ne.push(i + 1, &row(c));
        }
        ne.push(9, &row('a'));
        assert_eq!(ne.items.len(), 8);
        assert!(!ne.incomplete);
        ne.push(10, "Error: another");
        assert!(ne.incomplete);
        assert_eq!(ne.total, 9);
        assert_eq!(ne.seen.bytes, SIGNATURE_BYTES);
    }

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
