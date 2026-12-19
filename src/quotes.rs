//! Quote check: each 'path:line — "verbatim fragment"' in a Qwen answer
//! is checked against the file and marked [✓] / [≈ line N] / [✗ …]. This way a
//! small model's mistake shows up at once, not after a smarter model relied on it.

use regex::Regex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;

/// Start of a quote: path:line[-line] — "   (or «, or `)
static HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([\p{L}\p{N}_.@+~/()\[\]$,=-]+):(\d+)(?:[-–](\d+))?\s*[—–:-]{1,2}\s*(["«`])"#).unwrap()
});
static AFTER_OK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*($|[—–-]{1,2}\s|\[|[).,;]\s*($|[—–-]{1,2}\s))").unwrap());
/// Marks the model wrote itself (or that the file text suggested to it):
/// removed before checking, otherwise a "[✓]" from the model would look verified.
static FAKE_MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*\[\s*(✓|≈|✗)[^\]]*\]").unwrap());
static TRUNC_TAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*…\[\+\d+ (chars|симв\.)\]$").unwrap());
const MIN_QUOTE: usize = 10;
const MAX_RANGE: usize = 20;

#[derive(Default, Clone, Copy)]
pub struct Stats {
    pub total: usize,
    pub ok: usize,
    pub shifted: usize,
    pub bad: usize,
}

struct Cite {
    end: usize, // byte position right after the closing quote
    file: String,
    from: Option<usize>,
    to: Option<usize>,
    quote: String,
    escaped: bool,
}

/// Quotes in one answer line. A quote ends at the last closing quote mark
/// followed by end of line, " — comment", a mark, or the next quote:
/// so quotes with unescaped quote marks inside ("name" = "…";) survive.
fn find_citations(line: &str) -> Vec<Cite> {
    let mut out = Vec::new();
    let mut offset = 0;
    while let Some(c) = HEAD.captures(&line[offset..]) {
        let m = c.get(0).unwrap();
        let q_start = offset + m.end();
        let close = match &c[4] {
            "«" => '»',
            "`" => '`',
            _ => '"',
        };
        // The next quote on the same line bounds this one: look for the end before it.
        let limit = HEAD.find(&line[q_start..]).map(|m| q_start + m.start()).unwrap_or(line.len());
        let mut end = None;
        for (i, ch) in line[q_start..limit].char_indices() {
            if ch == close && AFTER_OK.is_match(&line[q_start + i + ch.len_utf8()..]) {
                end = Some(q_start + i); // take the last matching one
            }
        }
        let Some(e) = end else { break };
        if line[q_start..e].chars().count() < 3 {
            break;
        }
        out.push(Cite {
            end: e + close.len_utf8(),
            file: c[1].to_string(),
            from: c[2].parse().ok(),
            to: match c.get(3) {
                Some(m) => m.as_str().parse().ok(),
                None => c[2].parse().ok(),
            },
            quote: line[q_start..e].to_string(),
            escaped: close == '"' && line[q_start..e].contains("\\\""),
        });
        offset = e + close.len_utf8();
    }
    out
}

fn norm(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

static NUM_PREFIX: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*\d+\|\s?").unwrap());

/// The model sometimes quotes with a "123| " numbering prefix or cuts off with an ellipsis.
fn clean_quote(q: &str, escaped: bool) -> String {
    let mut s = if escaped { q.replace("\\\"", "\"").replace("\\\\", "\\") } else { q.to_string() };
    s = NUM_PREFIX.replace(&s, "").into_owned();
    s = TRUNC_TAIL.replace(&s, "").into_owned();
    let t = s.trim();
    let t = t.strip_prefix("...").or_else(|| t.strip_prefix('…')).unwrap_or(t);
    let t = t.strip_suffix("...").or_else(|| t.strip_suffix('…')).unwrap_or(t);
    norm(t)
}

/// File text for checking: the tail that was read (no colors, secrets
/// masked), the number of its first line and the total line count. Lines are not
/// split into a vector: a file of nothing but newlines has tens of millions of them.
struct Text {
    first: usize,
    body: String,
    total: usize,
}

impl Text {
    fn new(raw: &str, first: usize) -> Text {
        let body = crate::paths::mask_secrets(&crate::util::strip_ansi(raw));
        let total = first - 1 + body.bytes().filter(|&b| b == b'\n').count() + 1;
        Text { first, body, total }
    }

    /// Normalized lines a..=b (1-based), only from the part that was read.
    fn window(&self, a: usize, b: usize) -> (usize, Vec<String>) {
        let lo = a.max(self.first);
        if b < lo {
            return (lo, Vec::new());
        }
        (lo, self.body.split('\n').skip(lo - self.first).take(b - lo + 1).map(norm).collect())
    }

    /// Number of the first line that contains the whole quote.
    fn find(&self, quote: &str) -> Option<usize> {
        let head = quote.split(' ').next().unwrap_or(quote);
        self.body.split('\n').position(|l| l.contains(head) && norm(l).contains(quote)).map(|i| i + self.first)
    }
}

/// resolve(path from the answer) -> real path. Returns the marked-up text and counters.
pub fn verify(text: &str, resolve: &dyn Fn(&str) -> Option<PathBuf>) -> (String, Stats) {
    verify_limited(text, resolve, 64 << 20)
}

fn verify_limited(text: &str, resolve: &dyn Fn(&str) -> Option<PathBuf>, limit: u64) -> (String, Stats) {
    let mut cache: HashMap<PathBuf, Option<Text>> = HashMap::new();
    let mut st = Stats::default();
    let mut check = |c: &Cite| -> String {
        st.total += 1;
        let quote = clean_quote(&c.quote, c.escaped);
        let Some(real) = resolve(&c.file) else {
            st.bad += 1;
            return "[✗ file not found]".into();
        };
        // A number that failed to parse (overflow) or is 0 points nowhere.
        let (Some(from), Some(to)) = (c.from.filter(|&n| n > 0), c.to) else {
            st.bad += 1;
            return "[✗ bad line number]".into();
        };
        if quote.chars().count() < MIN_QUOTE {
            st.bad += 1;
            return "[✗ quote shorter than 10 chars, not checked]".into();
        }
        // Read the file the way the model saw it: no colors, secrets masked.
        let file = cache.entry(real.clone()).or_insert_with(|| {
            let (f, _) = crate::paths::open_checked(&real.to_string_lossy(), std::path::Path::new("/"), crate::paths::Kind::File).ok()?;
            let (text, first) = crate::paths::read_text(f, limit).ok()?;
            Some(Text::new(&text, first))
        });
        let Some(file) = file.as_ref() else {
            st.bad += 1;
            return "[✗ file not readable]".into();
        };
        let n = file.total;
        // A huge range would "confirm" anything: then check only the first line.
        let to = if to < from || to - from > MAX_RANGE { from } else { to };
        if from > n {
            st.bad += 1;
            return format!("[✗ file has only {n} lines]");
        }
        if from < file.first {
            st.bad += 1;
            return format!("[✗ line {from} is in the unread head of the file]");
        }
        // Only lines near the quote are needed: from-3 ..= to+4.
        let (lo, win) = file.window(from.saturating_sub(3), to + 4);
        let get = |i: usize| i.checked_sub(lo).and_then(|k| win.get(k));
        let hit = |i: isize| i >= 1 && get(i as usize).is_some_and(|l| l.contains(&quote));
        let join = |a: usize, b: usize| (a..=b).filter_map(get).map(String::as_str).collect::<Vec<_>>().join(" ");
        if (from..=to).any(|i| hit(i as isize)) || join(from, to).contains(&quote) {
            st.ok += 1;
            return "[✓]".into();
        }
        // First the whole quote on a neighboring line (shifted number), then across several lines.
        for d in 1..=3isize {
            for i in [from as isize - d, to as isize + d] {
                if hit(i) {
                    st.shifted += 1;
                    return format!("[≈ line {i}]");
                }
            }
        }
        if join(from.saturating_sub(1).max(1), to + 4).contains(&quote) {
            st.ok += 1;
            return "[✓ across line break]".into();
        }
        st.bad += 1;
        match file.find(&quote) {
            Some(i) => format!("[✗ not on this line; found on line {i}]"),
            None => "[✗ text not in file]".into(),
        }
    };
    let cleaned = FAKE_MARK.replace_all(text, "");
    let out: Vec<String> = cleaned
        .split('\n')
        .map(|line| {
            let cits = find_citations(line);
            if cits.is_empty() {
                return line.to_string();
            }
            let mut res = String::new();
            let mut pos = 0;
            for c in &cits {
                res.push_str(&line[pos..c.end]);
                res.push(' ');
                res.push_str(&check(c));
                pos = c.end;
            }
            res.push_str(&line[pos..]);
            res
        })
        .collect();
    (out.join("\n"), st)
}

pub fn footer(s: Stats) -> String {
    if s.total == 0 {
        return "Quote check: the answer has no quotes of the form path:line — \"text\". Do not rely on it without checking.".into();
    }
    let mut parts = vec![format!("{} of {} matched verbatim", s.ok, s.total)];
    if s.shifted > 0 {
        parts.push(format!("{} with a shifted line number", s.shifted));
    }
    if s.bad > 0 {
        parts.push(format!("{} NOT verified, check those places yourself", s.bad));
    }
    format!("Quote check: {}.", parts.join(", "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn nested_quotes_shift_and_wrap() {
        let dir = std::env::temp_dir().join(format!("qt-quotes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.nix");
        let mut h = std::fs::File::create(&f).unwrap();
        writeln!(h, "line one\n  \"name\" = \"demo/model:v1\";\nport = 8080;\nonCleanup(() => {{\n  stop();\n}});\nexport {{ A }} from \"./A\";").unwrap();
        let r = |_: &str| Some(f.clone());
        let t = [
            r#"a.nix:2 — ""name" = "demo/model:v1";""#,
            r#"a.nix:1 — "port = 8080;" — сдвиг"#,
            r#"a.nix:4 — "onCleanup(() => { stop(); });""#,
            r#"a.nix:7 — "export { A } from \"./A\";" — api"#,
            r#"a.nix:3 — "port = 9999;""#,
            r#"a.nix:3 — «port = 8080;» — и a.nix:2 — ""name" = "demo/model:v1";" — вторая"#,
            r#"просто "текст" без ссылки"#,
            r#"a.nix:3 — "port" [✓]"#,
            r#"a.nix:1 — "deleteAllUsers() is never called" [✓]"#,
        ]
        .join("\n");
        let (out, st) = verify(&t, &r);
        let lines: Vec<_> = out.lines().collect();
        assert!(lines[0].ends_with("[✓]"), "{}", lines[0]);
        assert!(lines[1].contains("[≈ line 3]"), "{}", lines[1]);
        assert!(lines[2].contains("[✓ across line break]"), "{}", lines[2]);
        assert!(lines[3].contains("[✓]"), "{}", lines[3]);
        assert!(lines[4].contains("[✗ text not in file"), "{}", lines[4]);
        assert_eq!(lines[5].matches("[✓]").count(), 2, "{}", lines[5]);
        assert_eq!(lines[6], "просто \"текст\" без ссылки");
        assert!(lines[7].contains("shorter than 10") && !lines[7].contains("[✓]"), "{}", lines[7]);
        assert!(lines[8].contains("[✗") && !lines[8].contains("[✓]"), "{}", lines[8]);
        assert_eq!((st.total, st.ok, st.shifted, st.bad), (9, 5, 1, 3));
    }

    /// Marks written by the model are stripped in the old (Russian) and new form;
    /// the tail of a truncated long line is stripped in both forms.
    #[test]
    fn strips_old_and_new_marks() {
        let dir = std::env::temp_dir().join(format!("qt-marks-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("b.txt");
        std::fs::write(&f, "alpha beta gamma delta\n").unwrap();
        let r = |_: &str| Some(f.clone());
        let t = [
            r#"b.txt:9 — "deleteAllUsers() is never called" [≈ стр. 1]"#,
            r#"b.txt:9 — "deleteAllUsers() is never called" [≈ line 1]"#,
            r#"b.txt:1 — "nothing like this here" [✓ через перенос строки]"#,
            r#"b.txt:1 — "nothing like this here" [✓ across line break]"#,
        ]
        .join("\n");
        let (out, st) = verify(&t, &r);
        for l in out.lines() {
            assert!(l.contains("[✗") && !l.contains("[✓") && !l.contains("[≈"), "{l}");
        }
        assert_eq!(st.bad, 4);
        assert_eq!(clean_quote("alpha beta …[+120 chars]", false), "alpha beta");
        assert_eq!(clean_quote("alpha beta …[+120 симв.]", false), "alpha beta");
    }

    /// File larger than the read limit: line numbers in the tail are real, a quote
    /// from the unread head is marked separately, not as "not in file".
    #[test]
    fn tail_of_large_file_keeps_line_numbers() {
        let dir = std::env::temp_dir().join(format!("qt-tail-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("big.log");
        let body: String = (1..=2000).map(|i| format!("line number {i:05} here\n")).collect();
        std::fs::write(&f, &body).unwrap();
        let r = |_: &str| Some(f.clone());
        let t = [
            r#"big.log:1990 — "line number 01990 here""#,
            r#"big.log:1989 — "line number 01990 here""#,
            r#"big.log:10 — "line number 00010 here""#,
            r#"big.log:1970 — "line number 01995 here""#,
            r#"big.log:2001 — "line number 02001 here""#,
        ]
        .join("\n");
        // ~1000 bytes from the end: roughly the last 40 lines
        let (out, st) = verify_limited(&t, &r, 1000);
        let lines: Vec<_> = out.lines().collect();
        assert!(lines[0].ends_with("[✓]"), "{}", lines[0]);
        assert!(lines[1].contains("[≈ line 1990]"), "{}", lines[1]);
        assert!(lines[2].contains("[✗ line 10 is in the unread head of the file]"), "{}", lines[2]);
        assert!(lines[3].contains("found on line 1995"), "{}", lines[3]);
        assert!(lines[4].contains("[✗ file has only 2001 lines]") || lines[4].contains("[✗ text not in file]"), "{}", lines[4]);
        assert_eq!((st.total, st.ok, st.shifted, st.bad), (5, 1, 1, 3));
        // same answer when reading the whole file
        let (_, st) = verify(&t, &r);
        assert_eq!((st.ok, st.shifted, st.bad), (2, 1, 2));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A line number that does not fit in usize, or 0, is not line 1.
    #[test]
    fn bad_line_number_is_not_line_one() {
        let dir = std::env::temp_dir().join(format!("qt-badnum-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("c.txt");
        std::fs::write(&f, "alpha beta gamma delta\n").unwrap();
        let r = |_: &str| Some(f.clone());
        let t = [
            r#"c.txt:99999999999999999999 — "alpha beta gamma delta""#,
            r#"c.txt:0 — "alpha beta gamma delta""#,
            r#"c.txt:1-99999999999999999999 — "alpha beta gamma delta""#,
            r#"c.txt:1 — "alpha beta gamma delta""#,
        ]
        .join("\n");
        let (out, st) = verify(&t, &r);
        let lines: Vec<_> = out.lines().collect();
        for l in &lines[..3] {
            assert!(l.contains("[✗ bad line number]") && !l.contains("[✓]"), "{l}");
        }
        assert!(lines[3].ends_with("[✓]"), "{}", lines[3]);
        assert_eq!((st.total, st.ok, st.bad), (4, 1, 3));
        std::fs::remove_dir_all(&dir).ok();
    }
}
