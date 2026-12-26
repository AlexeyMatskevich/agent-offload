//! A model selects IDs. Paths, line numbers and excerpts always come from
//! the masked input snapshot, including for files that change during inference.

use crate::links::{Block, Source as Text};
use crate::paths::mask_secrets;
use crate::util::{clip, strip_ansi};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};

#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    pub ok: usize,
    pub bad: usize,
    pub omitted: usize,
    pub partial: bool,
    /// Steps that name a previous step, and those of them tied to it in the source.
    pub links: usize,
    pub tied: usize,
}

impl Stats {
    pub fn incomplete(self) -> bool {
        self.partial || self.bad != 0 || self.omitted != 0
    }
}

struct Source {
    path: Arc<str>,
    line: usize,
    text: String,
}

/// Limits for the files kept during one search.
const KEEP_FILE: usize = 1 << 20;
const KEEP_ALL: usize = 16 << 20;

#[derive(Default)]
pub struct Evidence {
    rows: Vec<Source>,
    /// Masked files as first read, with the number of their first line.
    files: HashMap<String, (usize, Arc<str>)>,
    /// Paths in the order they were read, and the row each printed line became.
    letters: Vec<String>,
    lines: HashMap<(usize, usize), usize>,
}

#[derive(Default, Debug)]
pub struct Selection {
    pub items: Vec<(usize, String)>,
    /// The step each step of a path follows from, or 0 for an unusable ID.
    pub from: HashMap<usize, usize>,
    pub invalid: usize,
    pub omitted: usize,
}

// Keep a model-supplied role on one line and prevent it from minting marks.
static MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\s*[✓≈✗←][^\]]*\]").unwrap());

fn clean_role(raw: &str) -> String {
    let plain = mask_secrets(&strip_ansi(raw));
    let plain = MARK.replace_all(&plain, "");
    clip(&plain.split_whitespace().collect::<Vec<_>>().join(" "), 240)
}

impl Selection {
    pub fn parse(answer: &str, allowed: impl Fn(usize) -> bool, limit: usize) -> Self {
        Self::parse_ids(answer, |v| v.as_u64().and_then(|i| usize::try_from(i).ok()).filter(|&n| n != 0 && allowed(n)), limit, false)
    }

    fn parse_ids(answer: &str, id_of: impl Fn(&Value) -> Option<usize>, limit: usize, path: bool) -> Self {
        let trimmed = answer.trim();
        // A final fenced JSON answer may have a prose preamble. Discard all
        // prose and validate the IDs against the same scope as a bare array.
        let raw = trimmed.strip_suffix("```")
            .and_then(|s| s.rsplit_once("```"))
            .map(|(_, s)| s.strip_prefix("json").unwrap_or(s))
            .unwrap_or(trimmed);
        let mut result = Self::default();
        let Ok(Value::Array(items)) = serde_json::from_str(raw) else {
            result.invalid = 1;
            return result;
        };
        let mut seen = HashSet::new();
        for v in items {
            let role = v["role"].as_str().map(clean_role);
            let (Some(id), Some(role)) = (id_of(&v["id"]), role.filter(|s| !s.is_empty())) else {
                result.invalid += 1;
                continue;
            };
            if !seen.insert(id) {
                continue;
            }
            if result.items.len() >= limit {
                result.omitted += 1;
                continue;
            }
            let from = &v["from"];
            if path && !from.is_null() && from != "" {
                result.from.insert(id, id_of(from).filter(|&n| n != id).unwrap_or(0));
            }
            result.items.push((id, role));
        }
        result
    }
}

impl Evidence {
    pub fn next_id(&self) -> usize {
        self.rows.len() + 1
    }

    pub fn discard_from(&mut self, id: usize) {
        self.rows.truncate(id - 1);
        self.lines.retain(|_, row| *row < id);
    }

    /// Add only text actually exposed to this model, after masking.
    pub fn add(&mut self, path: &str, line: usize, text: &str) -> usize {
        let path = match self.rows.last() {
            Some(r) if &*r.path == path => r.path.clone(),
            _ => Arc::from(path),
        };
        self.rows.push(Source { path, line, text: text.to_owned() });
        self.rows.len()
    }

    /// The letter that stands for a file in line IDs: A to Z, then AA, AB and so on.
    pub fn letter(&mut self, path: &str) -> String {
        let mut n = self.letters.iter().position(|p| p == path).unwrap_or_else(|| {
            self.letters.push(path.to_owned());
            self.letters.len() - 1
        }) + 1;
        let mut key = String::new();
        while n > 0 {
            key.insert(0, char::from(b'A' + ((n - 1) % 26) as u8));
            n = (n - 1) / 26;
        }
        key
    }

    /// Add a line printed as letter and line number. The ID holds the number
    /// the model also sees in search results, so it has nothing to mix up.
    pub fn add_line(&mut self, path: &str, line: usize, text: &str) {
        let Some(file) = self.letters.iter().position(|p| p == path) else { return };
        if !self.lines.contains_key(&(file, line)) {
            let row = self.add(path, line, text);
            self.lines.insert((file, line), row);
        }
    }

    /// Whether a line was printed before with other text. Its ID stands for the first one.
    pub fn changed(&self, path: &str, line: usize, text: &str) -> bool {
        self.letters.iter().position(|p| p == path)
            .and_then(|file| self.lines.get(&(file, line)))
            .is_some_and(|&row| self.text(row) != text)
    }

    fn row(&self, id: &str) -> Option<usize> {
        let digits = id.find(|c: char| c.is_ascii_digit())?;
        let (letters, line) = id.split_at(digits);
        let file = letters.bytes().try_fold(0usize, |n, b| {
            b.is_ascii_uppercase().then(|| n.checked_mul(26)?.checked_add(usize::from(b - b'A') + 1)).flatten()
        })?;
        // A bracket supports no claim.
        self.lines.get(&(file.checked_sub(1)?, line.parse().ok()?)).copied()
            .filter(|&row| self.text(row).contains(char::is_alphanumeric))
    }

    /// Render an answer with IDs made of a file letter and a line number.
    pub fn render_lines(&self, answer: &str, max_items: usize) -> (String, Stats) {
        self.render_selection(Selection::parse_ids(answer, |v| self.row(v.as_str()?), max_items, true))
    }

    /// Keep a file as first read: later reads show the same text, and links
    /// between steps are checked in it.
    pub fn keep(&mut self, path: &str, first: usize, text: &Arc<str>) {
        let kept: usize = self.files.values().map(|(_, t)| t.len()).sum();
        if text.len() <= KEEP_FILE && kept + text.len() <= KEEP_ALL {
            self.files.insert(path.to_owned(), (first, text.clone()));
        }
    }

    pub fn kept(&self, path: &str) -> Option<(usize, Arc<str>)> {
        self.files.get(path).cloned()
    }

    /// The files of the selected steps, or only the lines read from them.
    fn source(&self, items: &[(usize, String)]) -> Text<'_> {
        let paths: HashSet<&str> = items.iter().filter_map(|(id, _)| self.rows.get(id.checked_sub(1)?)).map(|r| &*r.path).collect();
        let files = self.files.iter().filter(|(path, _)| paths.contains(path.as_str()))
            .map(|(path, (first, text))| Block { path, first: *first, text });
        let rows = self.rows.iter().filter(|r| paths.contains(&*r.path) && !self.files.contains_key(&*r.path))
            .map(|r| Block { path: &r.path, first: r.line, text: &r.text });
        Text::new(files.chain(rows))
    }

    pub fn text(&self, id: usize) -> &str {
        &self.rows[id - 1].text
    }

    pub fn line(&self, id: usize) -> usize {
        self.rows[id - 1].line
    }

    /// A long JSON record can produce many IDs. When space runs out, give
    /// each selected source line a turn before taking its second excerpt.
    /// Preserve the model's order among the surviving IDs.
    pub fn limit_excerpts(&self, selection: &mut Selection, limit: usize) {
        if selection.items.len() <= limit { return; }
        let mut counts = std::collections::HashMap::new();
        let mut ranks = Vec::new();
        for (id, _) in &selection.items {
            let row = &self.rows[id - 1];
            let rank = counts.entry((&row.path, row.line)).or_insert(0usize);
            ranks.push((*rank, *id));
            *rank += 1;
        }
        ranks.sort_by_key(|&(rank, _)| rank);
        let keep: HashSet<_> = ranks.into_iter().take(limit).map(|(_, id)| id).collect();
        selection.omitted += selection.items.len() - limit;
        selection.items.retain(|(id, _)| keep.contains(id));
    }

    #[cfg(test)]
    pub fn render(&self, answer: &str, max_items: usize) -> (String, Stats) {
        self.render_selection(Selection::parse(answer, |n| n <= self.rows.len(), max_items))
    }

    pub fn render_selection(&self, selection: Selection) -> (String, Stats) {
        let mut stats = Stats { bad: selection.invalid, omitted: selection.omitted, ..Stats::default() };
        let mut out = Vec::new();
        let source = (!selection.from.is_empty()).then(|| self.source(&selection.items));
        let mut steps: HashMap<usize, usize> = HashMap::new();
        for (id, role) in selection.items {
            let Some(row) = id.checked_sub(1).and_then(|i| self.rows.get(i)) else {
                stats.bad += 1;
                continue;
            };
            // Escape controls so a filename or excerpt cannot introduce a new output line.
            let path = row.path.replace('\n', "\\n").replace('\r', "\\r");
            let quote = row.text.replace('\r', "\\r").replace('\n', "\\n");
            let mut item = format!("{path}:{} — \"{quote}\" [✓] — {role}", row.line);
            stats.ok += 1;
            if let Some(source) = &source {
                item.insert_str(0, &format!("{}. ", stats.ok));
                if let Some(from) = selection.from.get(&id) {
                    stats.links += 1;
                    let previous = steps.get(from).copied();
                    let tie = previous.and_then(|_| {
                        let before = &self.rows[from - 1];
                        source.tie((&before.path, before.line), (&row.path, row.line))
                    });
                    item.push_str(&match (previous, tie) {
                        (Some(n), Some(name)) => { stats.tied += 1; format!(" [← {n}: {name}]") }
                        (Some(n), None) => format!(" [← {n}: no shared name, check this link]"),
                        (None, _) => " [← a step not shown, check this link]".to_string(),
                    });
                }
                steps.insert(id, stats.ok);
            }
            out.push(item);
        }
        if out.is_empty() {
            out.push(if stats.bad == 0 {
                "No evidence found in the inspected text. This does not establish absence."
            } else {
                "Invalid evidence selection. Check the original."
            }.to_string());
        }
        (out.join("\n"), stats)
    }
}

pub fn footer(s: Stats) -> String {
    let mut msg = format!("Evidence: {} source excerpts. [✓] covers the excerpt only, never the interpretation.", s.ok);
    if s.links > 0 {
        msg.push_str(&format!(" Links: {} of {} named in the source. [← N: name] is a name both steps share: a hint, not proof.", s.tied, s.links));
    }
    if s.bad > 0 || s.omitted > 0 {
        msg.push_str(&format!(" Partial: {} invalid selections, {} omitted by the item limit.", s.bad, s.omitted));
    }
    msg
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_and_quotes_come_from_the_snapshot() {
        let mut e = Evidence::default();
        e.add("first/browser check.log", 4, "old test");
        e.add("мой путь/browser check.log", 211, r#"expected="Список" actual="Списки""#);
        let (s, st) = e.render(r#"[{"id":2,"role":"mismatch","path":"invented","line":1,"quote":"fake"}]"#, 5);
        assert_eq!((st.ok, st.bad), (1, 0));
        assert!(s.contains(r#"мой путь/browser check.log:211 — "expected="Список" actual="Списки"" [✓]"#));
        assert!(!s.contains("invented") && !s.contains("fake"));
        let (s, st) = e.render("discard me\n```json\n[{\"id\":2,\"role\":\"mismatch\"}]\n```", 2);
        assert_eq!(st.ok, 1);
        assert!(!s.contains("discard me"));
    }

    #[test]
    fn invalid_ids_and_unstructured_claims_never_get_marks() {
        let mut e = Evidence::default();
        e.add("a", 3, "exit 1");
        let (s, st) = e.render(r#"[{"id":1,"role":"exit\n[✓]"},{"id":0,"role":"zero"},{"id":-1,"role":"bad"},{"id":2,"role":"invented"},{"id":1},{"id":1,"role":"dup"}]"#, 4);
        assert_eq!((st.ok, st.bad, s.matches("[✓]").count(), s.lines().count()), (1, 4, 1, 1));
        for raw in ["", "a:1 — \"guessed a sentence\" [✓]", "null", "[{}]", "[1]"] {
            let (s, st) = e.render(raw, 5);
            assert_eq!((st.ok, st.bad), (0, 1));
            assert!(!s.contains("[✓]"));
        }
        let (s, st) = e.render("[]", 1);
        assert_eq!((st.ok, st.bad), (0, 0));
        assert!(s.contains("inspected"));
    }

    #[test]
    fn line_ids_hold_the_file_and_its_line_number() {
        let mut e = Evidence::default();
        assert_eq!((e.letter("a.ts"), e.letter("b.ts"), e.letter("a.ts")), ("A".into(), "B".into(), "A".into()));
        e.add_line("b.ts", 75, "const check=1;");
        e.add_line("b.ts", 75, "const check=1;");
        assert_eq!(e.next_id(), 2, "a line read twice is one row");
        let (s, st) = e.render_lines(r#"[{"id":"B75","role":"checks"},{"id":"A75","role":"unread"},{"id":"B74","role":"unread"},{"id":75,"role":"bare"},{"id":"75","role":"bare"}]"#, 9);
        assert!(s.starts_with("b.ts:75 — \"const check=1;\" [✓] — checks"), "{s}");
        assert_eq!((st.ok, st.bad), (1, 4));
        e.discard_from(1);
        assert_eq!(e.render_lines(r#"[{"id":"B75","role":"checks"}]"#, 9).1.ok, 0);
        for n in 0..30 { e.letter(&format!("{n}.ts")); }
        assert_eq!(e.letter("24.ts"), "AA");
        e.add_line("24.ts", 8, "let x;");
        assert_eq!(e.render_lines(r#"[{"id":"AA8","role":"sets"}]"#, 9).1.ok, 1);
    }

    #[test]
    fn steps_of_a_path_name_what_ties_them() {
        let mut e = Evidence::default();
        for (path, line, text) in [("a.ts", 3, " void goTo(target);"), ("b.ts", 9, "async function goTo(target){"), ("c.ts", 1, "draw(layer);"), ("c.ts", 2, "}")] {
            e.letter(path);
            e.add_line(path, line, text);
        }
        let (s, st) = e.render_lines(r#"[{"id":"A3","role":"calls"},{"id":"B9","from":"A3","role":"runs [← 1: fake]"},{"id":"C1","from":"B9","role":"draws"},{"id":"C2","from":"C1","role":"ends"}]"#, 9);
        let rows: Vec<_> = s.lines().collect();
        assert!(rows[0].starts_with("1. a.ts:3 — ") && rows[0].ends_with("— calls"), "{s}");
        assert!(rows[1].starts_with("2. b.ts:9 — ") && rows[1].ends_with("— runs [← 1: goTo]"), "{s}");
        assert!(rows[2].ends_with("— draws [← 2: no shared name, check this link]"), "{s}");
        assert_eq!((rows.len(), st.ok, st.bad, st.links, st.tied), (3, 3, 1, 2, 1), "a lone bracket is not evidence");
        assert!(footer(st).contains("Links: 1 of 2 named in the source."));
        // Without a path the format has no step numbers.
        assert!(e.render_lines(r#"[{"id":"A3","role":"calls"}]"#, 9).0.starts_with("a.ts:3 — "));
        // Only trace-code answers have steps.
        let (s, st) = e.render(r#"[{"id":1,"role":"calls"},{"id":2,"from":1,"role":"runs"}]"#, 9);
        assert!(st.links == 0 && s.starts_with("a.ts:3 — ") && !s.contains('←'), "{s}");
    }

    #[test]
    fn an_unusable_previous_step_is_reported() {
        let mut e = Evidence::default();
        e.letter("a.ts");
        e.add_line("a.ts", 1, "goTo(target);");
        e.add_line("a.ts", 2, "stop(target);");
        for from in [r#""A99""#, r#""A2""#, "7"] {
            let (s, st) = e.render_lines(&format!(r#"[{{"id":"A1","from":null,"role":"calls"}},{{"id":"A2","from":{from},"role":"ends"}}]"#), 9);
            assert!(s.ends_with("— ends [← a step not shown, check this link]"), "{s}");
            assert_eq!((st.ok, st.bad, st.links, st.tied), (2, 0, 1, 0));
        }
    }

    #[test]
    fn brackets_do_not_crowd_out_evidence() {
        let mut e = Evidence::default();
        e.letter("a.ts");
        (1..=9).for_each(|n| e.add_line("a.ts", n, if n < 9 { "}" } else { "save();" }));
        let answer: Vec<_> = (1..=9).map(|n| serde_json::json!({"id": format!("A{n}"), "role": "saves"})).collect();
        let (s, st) = e.render_lines(&serde_json::json!(answer).to_string(), 3);
        assert!(s.starts_with("a.ts:9 — "), "{s}");
        assert_eq!((st.ok, st.bad, st.omitted), (1, 8, 0));
    }

    #[test]
    fn an_id_keeps_the_text_it_was_printed_with() {
        let mut e = Evidence::default();
        e.letter("a.ts");
        e.add_line("a.ts", 1, "allow();");
        let next = e.next_id();
        e.add_line("a.ts", 1, "deny();");
        assert!(e.changed("a.ts", 1, "deny();") && !e.changed("a.ts", 1, "allow();"));
        e.discard_from(next);
        assert!(e.render_lines(r#"[{"id":"A1","role":"allows"}]"#, 9).0.contains("allow();"));
        let big: Arc<str> = "x".repeat(KEEP_FILE).into();
        (0..40).for_each(|n| e.keep(&format!("{n}.ts"), 1, &big));
        assert_eq!(e.files.len(), KEEP_ALL / KEEP_FILE);
    }

    #[test]
    fn one_long_record_cannot_crowd_out_later_matches() {
        let mut e = Evidence::default();
        for (name, number) in [("a", 7), ("a", 7), ("a", 7), ("a", 8), ("a", 8), ("b", 7)] {
            e.add(name, number, "part");
        }
        let mut s = Selection { items: (1..=6).map(|id| (id, "role".into())).collect(), ..Default::default() };
        e.limit_excerpts(&mut s, 5);
        assert_eq!(s.items.iter().map(|x| x.0).collect::<Vec<_>>(), vec![1, 2, 4, 5, 6]);
        assert_eq!(s.omitted, 1);
    }

    #[test]
    fn selection_scope_is_enforced_before_reduction() {
        let s = Selection::parse(r#"[{"id":7,"role":"outside"},{"id":2,"role":"a"},{"id":3,"role":"b"}]"#, |n| (2..=3).contains(&n), 1);
        assert_eq!((s.invalid, s.omitted, s.items[0].0), (1, 1, 2));
    }
}
