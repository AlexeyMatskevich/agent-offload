//! A bounded, optional first pass over the same masked snapshot as the full digest.
//! Search physical lines before long lines are split into overlapping evidence rows.

use super::{Error, Input, Selection};
use regex::{Regex, RegexBuilder};
use std::collections::HashSet;
use std::fmt::Write;
use std::ops::Range;
use std::sync::LazyLock;

// Catch explicit requests before asking the model. The focused prompt covers
// other phrasings and languages. This is not a general intent classifier.
pub(super) static EXHAUSTIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?ix)\b(
        count|how\s+many|every|each\s+occurrence|(?:list|show|find|give|return)\s+(?:me\s+)?all|
        подсчитай|посчитай|сколько\s+всего|все\s+(?:совпадения|случаи|упоминания|вхождения)|
        (?:перечисли|покажи|найди|выведи|приведи)\s+все|полный\s+(?:список|перечень)
    )\b",
    )
    .unwrap()
});

pub fn compile(pattern: &str) -> Result<Regex, String> {
    if pattern.trim().is_empty() || pattern.len() > 1024 {
        return Err("prefilter needs a nonblank regex of at most 1024 bytes".into());
    }
    RegexBuilder::new(pattern)
        .case_insensitive(true)
        .size_limit(2 << 20)
        .build()
        .map_err(|e| format!("invalid prefilter: {e}"))
}

// Select entire paragraphs (including tables and lists), the two neighboring
// paragraphs on either side and the closest preceding Markdown heading.
fn context(text: &str, pattern: &Regex) -> Vec<bool> {
    let mut blocks: Vec<Range<usize>> = Vec::new();
    let mut keep = Vec::new();
    let mut heading = None;
    let mut until = 0;
    for (i, line) in text.lines().enumerate() {
        keep.push(false);
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let title = trimmed.starts_with('#') && trimmed.trim_start_matches('#').starts_with(' ');
        if title || blocks.last().is_none_or(|b| b.end != i) {
            blocks.push(i..i);
        }
        let block = blocks.len() - 1;
        if title {
            heading = Some(i);
        }
        let current = blocks.last_mut().unwrap();
        current.end = i + 1;
        if pattern.is_match(line) {
            if let Some(h) = heading {
                keep[h] = true;
            }
            // Fill the preceding ranges only once, even in a long table
            // with a match on every row.
            if until < block + 3 {
                for b in &blocks[block.saturating_sub(2)..] {
                    keep[b.clone()].fill(true);
                }
                until = block + 3;
            }
        }
        if block < until {
            keep[i] = true;
        }
    }
    keep
}

pub(super) struct Focus<'a> {
    pattern: &'a Regex,
    remaining: usize,
    source: String,
    allowed: HashSet<usize>,
    total: usize,
    files: Vec<Range<usize>>,
    bypass: Option<&'static str>,
}

impl<'a> Focus<'a> {
    pub fn new(pattern: &'a Regex, limit: usize, question: &str) -> Self {
        Self {
            pattern,
            remaining: limit,
            source: String::new(),
            allowed: HashSet::new(),
            total: 0,
            files: Vec::new(),
            bypass: EXHAUSTIVE.is_match(question).then_some("exhaustive question"),
        }
    }

    pub fn add(&mut self, input: &Input, start: usize, text: &str, first: usize) {
        if self.bypass.is_none() {
            self.bypass = self.add_file(input, start, text, first).err();
        }
    }

    // Never sample the first N hits. If any file lacks a match or all
    // candidates together exceed one chunk, use the ordinary digest.
    fn add_file(&mut self, input: &Input, start: usize, text: &str, first: usize) -> Result<(), &'static str> {
        if !input.gaps.is_empty() {
            return Err("source budget reached");
        }
        let chunks = &input.chunks[start..];
        let Some(head) = chunks.first() else {
            return Err("empty file");
        };
        let range = head.ids.start..chunks.last().unwrap().ids.end;
        let keep = context(text, self.pattern);
        if !keep.contains(&true) {
            return Err("no match in at least one file");
        }
        self.total += range.len();
        let mut offset = self.source.len();
        let _ = writeln!(self.source, "File: {}", head.file);
        let mut last = 0;
        for id in range.clone() {
            let line = input.evidence.line(id);
            if !keep[line - first] {
                continue;
            }
            if line > last + 1 {
                self.source.push_str("...\n");
            }
            let _ = writeln!(self.source, "{id}| {}", input.evidence.text(id));
            self.remaining =
                self.remaining.checked_sub(self.source[offset..].chars().count()).ok_or("context exceeds one chunk")?;
            offset = self.source.len();
            self.allowed.insert(id);
            last = line;
        }
        self.files.push(range);
        Ok(())
    }

    pub fn select(
        self,
        capacity: usize,
        ask: impl FnOnce(String) -> Result<(String, bool), Error>,
    ) -> Result<(Option<Selection>, String), Error> {
        let expand =
            |reason: &str| Ok((None, format!("Prefilter skipped or expanded ({reason}). Used standard digest.")));
        if let Some(reason) = self.bypass {
            return expand(reason);
        }
        if self.allowed.len() == self.total {
            return expand("all rows in scope");
        }
        let (answer, truncated) = ask(self.source)?;
        let rows = Selection::parse(&answer, |id| self.allowed.contains(&id), capacity);
        if truncated
            || rows.invalid > 0
            || rows.omitted > 0
            || rows.items.len() >= capacity
            || self.files.iter().any(|file| !rows.items.iter().any(|(id, _)| file.contains(id)))
        {
            return expand("insufficient or invalid evidence");
        }
        Ok((
            Some(rows),
            format!(
                "Prefilter: the model saw {}/{} source rows (matches and context). Not exhaustive. Omit prefilter to widen the search.",
                self.allowed.len(),
                self.total
            ),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_heading_whole_table_and_surrounding_exceptions() {
        let text =
            "# Заголовок\n\nnoise\n\nbefore\n\nintro\n\n| data |\n| Правило |\n| more |\n\nnext\n\nunless\n\nnoise\n";
        let keep = context(text, &compile("правил").unwrap());
        let picked: Vec<_> = text.lines().zip(keep).filter(|(_, ok)| *ok).map(|(s, _)| s).collect();
        assert_eq!(picked, ["# Заголовок", "before", "intro", "| data |", "| Правило |", "| more |", "next", "unless"]);
        assert!(compile(&"я".repeat(513)).is_err());
    }

    #[test]
    fn matches_across_excerpt_boundaries_and_keeps_late_evidence_once() {
        let text = format!("unrelated\n\none\n\ntwo\n\n{}{}\n", "я".repeat(285), "б".repeat(120));
        let re = compile("я{10}б{100}").unwrap();
        let mut input = Input::default();
        input.add_file("a b.md", &text, 31, 5000, 400);
        let mut f = Focus::new(&re, 5000, "which rule?");
        f.add(&input, 0, &text, 31);
        assert!(input.chunks.len() > 1);
        assert_eq!(f.allowed.len(), 4);
        let (rows, scope) = f
            .select(5, |s| {
                assert!(s.contains("\n4| я") && s.contains("\n5| "), "{s}");
                assert!(!s.contains("unrelated"));
                Ok((r#"[{"id":5,"role":"end"}]"#.into(), false))
            })
            .unwrap();
        assert!(scope.contains("4/5"));
        assert!(input.evidence.render_selection(rows.unwrap()).0.starts_with("a b.md:37"));
    }

    const DOC: &str = "hidden\n\none\n\ntwo\n\nrule\n\nunless\n";

    #[test]
    fn expands_without_a_model_call_on_gaps_no_matches_or_broad_queries() {
        for (pat, budget, chunk) in [("absent", 500, 500), (".*", 500, 500), ("rule", 12, 500), ("rule", 500, 12)] {
            let mut input = Input::default();
            input.add_file("f", DOC, 1, budget, chunk);
            let re = compile(pat).unwrap();
            let mut f = Focus::new(&re, chunk, "which rule?");
            f.add(&input, 0, DOC, 1);
            assert!(f.select(5, |_| panic!("must use standard digest immediately")).unwrap().0.is_none());
        }
    }

    #[test]
    fn exhaustive_questions_do_not_take_the_shortcut() {
        let re = compile("rule").unwrap();
        for q in ["Перечисли все исключения", "How many changes?", "list all matches", "Сколько всего?"]
        {
            let focus = Focus::new(&re, 500, q);
            assert_eq!(focus.bypass, Some("exhaustive question"));
        }
    }

    #[test]
    fn expands_when_any_file_lacks_evidence_or_ids_are_out_of_scope() {
        let re = compile("rule").unwrap();
        for (answer, truncated, ok) in [
            ("[]", false, false),
            ("invalid", false, false),
            (r#"[{"id":4,"role":"only first file"}]"#, false, false),
            (r#"[{"id":1,"role":"not shown"},{"id":9,"role":"shown"}]"#, false, false),
            (r#"[{"id":4,"role":"one"},{"id":9,"role":"two"}]"#, true, false),
            (r#"[{"id":4,"role":"one"},{"id":9,"role":"two"}]"#, false, true),
        ] {
            let mut input = Input::default();
            let mut f = Focus::new(&re, 500, "which rule?");
            input.add_file("one.md", DOC, 1, 500, 500);
            f.add(&input, 0, DOC, 1);
            input.add_file("two.md", DOC, 51, 500, 500);
            f.add(&input, 1, DOC, 51);
            let (rows, _) = f
                .select(10, |s| {
                    assert!(s.contains("4| rule") && s.contains("9| rule"));
                    Ok((answer.into(), truncated))
                })
                .unwrap();
            assert_eq!(rows.is_some(), ok, "{answer}");
        }
    }
}
