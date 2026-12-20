//! A model selects IDs. Paths, line numbers and excerpts always come from
//! the masked input snapshot, including for files that change during inference.

use crate::paths::mask_secrets;
use crate::util::{clip, strip_ansi};
use regex::Regex;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Arc, LazyLock};

#[derive(Default, Clone, Copy, Debug)]
pub struct Stats {
    pub ok: usize,
    pub bad: usize,
    pub omitted: usize,
    pub partial: bool,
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

#[derive(Default)]
pub struct Evidence {
    rows: Vec<Source>,
}

#[derive(Default, Debug)]
pub struct Selection {
    pub items: Vec<(usize, String)>,
    pub invalid: usize,
    pub omitted: usize,
}

// Keep a model-supplied role on one line and prevent it from minting marks.
static MARK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[\s*[✓≈✗][^\]]*\]").unwrap());

fn clean_role(raw: &str) -> String {
    let plain = mask_secrets(&strip_ansi(raw));
    let plain = MARK.replace_all(&plain, "");
    clip(&plain.split_whitespace().collect::<Vec<_>>().join(" "), 240)
}

impl Selection {
    pub fn parse(answer: &str, allowed: impl Fn(usize) -> bool, limit: usize) -> Self {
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
            let id = v["id"].as_u64().and_then(|i| usize::try_from(i).ok());
            let role = v["role"].as_str().map(clean_role);
            let (Some(id), Some(role)) = (id.filter(|&n| n != 0 && allowed(n)), role.filter(|s| !s.is_empty())) else {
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

    pub fn render(&self, answer: &str, max_items: usize) -> (String, Stats) {
        self.render_selection(Selection::parse(answer, |n| n <= self.rows.len(), max_items))
    }

    pub fn render_selection(&self, selection: Selection) -> (String, Stats) {
        let mut stats = Stats { bad: selection.invalid, omitted: selection.omitted, ..Stats::default() };
        let mut out = Vec::new();
        for (id, role) in selection.items {
            let Some(row) = id.checked_sub(1).and_then(|i| self.rows.get(i)) else {
                stats.bad += 1;
                continue;
            };
            // Escape controls so a filename or excerpt cannot introduce a new output line.
            let path = row.path.replace('\n', "\\n").replace('\r', "\\r");
            let quote = row.text.replace('\r', "\\r").replace('\n', "\\n");
            out.push(format!("{path}:{} — \"{quote}\" [✓] — {role}", row.line));
            stats.ok += 1;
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
