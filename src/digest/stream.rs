//! Bounded input selection for a finished run-summary log. Keep a prefix, a rolling
//! suffix, and the physical diagnostic lines already located by run-summary. File
//! length determines the time spent counting lines, never the retained size.
use super::{Input, mask_secrets, strip_ansi};
use regex::Regex;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::sync::LazyLock;

const BLOCK: usize = 64 << 10;
const MAX_INPUT: u64 = (8 << 30) + (64 << 20); // same limit as read_text_with_coverage

pub(super) fn add_log(
    input: &mut Input,
    name: &str,
    file: File,
    limit: usize,
    chunk: usize,
    diagnostics: &[usize],
) -> io::Result<()> {
    let len = file.metadata()?.len();
    if len > MAX_INPUT {
        return Err(io::Error::other("log too large to count its lines"));
    }
    // Small, ordinary logs retain exactly the same ANSI and masking behavior.
    // Ten units per byte covers even the worst case of one newline per byte.
    if len <= BLOCK as u64 && len as usize <= limit / 10 {
        let (raw, first, _) = super::read_text_with_coverage(file, BLOCK as u64).map_err(io::Error::other)?;
        input.add_file(name, &mask_secrets(&strip_ansi(&raw)), first, limit, chunk);
        return Ok(());
    }
    // Fix the extent before scanning. A stray writer cannot keep us reading.
    let mut reader = BufReader::with_capacity(BLOCK, file.take(len));
    let mut log = collect(&mut reader, limit, diagnostics)?;
    if reader.get_ref().limit() != 0 {
        return Err(io::Error::other("log shortened during read"));
    }
    log.emit(input, name, limit, chunk);
    Ok(())
}

#[derive(Default)]
struct Block {
    text: String,
    first: usize,
    sensitive_start: bool,
    cost: usize,
}

#[derive(Default)]
struct Log {
    head: Block,
    tail: VecDeque<Block>,
    tail_cost: usize,
    diagnostics: Vec<(usize, String)>,
    omitted: bool,
}

// If a key starts in the discarded portion, the selected suffix or an isolated
// diagnostic may contain its body without the BEGIN marker. Track it while
// streaming and suppress key rows before copying anything into the windows.
#[derive(Default)]
struct Keys {
    inside: bool,
    carry: String,
    sensitive: bool,
}

impl Keys {
    fn check(&mut self, row: &str, continued: bool) -> (bool, bool) {
        static MARKER: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"-----(BEGIN|END) [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----").unwrap());
        let mut hide = self.inside;
        let mid_line = !self.carry.is_empty();
        if row.contains("-----") || mid_line || continued {
            self.carry.push_str(row);
            for m in MARKER.find_iter(&self.carry) {
                self.inside = m.as_str().starts_with("-----BEGIN");
                hide = true;
            }
            if (continued || mid_line) && !self.sensitive {
                // A token may be shorter than the minimum match at the
                // boundary. Probe with a dummy continuation, never retained.
                self.carry.push_str("0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZ");
                self.sensitive = self.carry.contains("://") || mask_secrets(&self.carry) != self.carry;
            }
            self.carry.clear();
        }
        let sensitive_start = mid_line && self.sensitive;
        // A marker can straddle two pieces of an exceptionally long line.
        if continued {
            let from = row.char_indices().rev().nth(128).map_or(0, |(i, _)| i);
            self.carry.push_str(&row[from..]);
        } else {
            self.sensitive = false;
        }
        (hide, sensitive_start)
    }
}

fn collect(reader: &mut impl BufRead, limit: usize, diagnostics: &[usize]) -> io::Result<Log> {
    let mut log = Log::default();
    let mut wanted = diagnostics.to_vec();
    wanted.sort_unstable();
    wanted.dedup();
    let mut wanted = wanted.into_iter().peekable();
    let mut keys = Keys::default();
    let mut line = 1usize;
    let mut bytes = Vec::with_capacity(BLOCK);
    let mut block = Block::default();
    let head_budget = limit / 5;
    loop {
        bytes.clear();
        // read_until alone can allocate the entire log on a single JSON line.
        let n = reader.by_ref().take(BLOCK as u64).read_until(b'\n', &mut bytes)?;
        if n == 0 {
            break;
        }
        if bytes.contains(&0) {
            return Err(io::Error::other("binary file, not read"));
        }
        let newline = bytes.last() == Some(&b'\n');
        if !newline && n == BLOCK {
            // Finish a split UTF-8 scalar before lossy decoding.
            for _ in 0..3 {
                let Some(&next) = reader.fill_buf()?.first() else { break };
                if next & 0xc0 != 0x80 {
                    break;
                }
                bytes.push(next);
                reader.consume(1);
            }
        }
        let raw = String::from_utf8_lossy(&bytes);
        let clean;
        let row = if raw.contains(['\x1b', '\r']) {
            clean = strip_ansi(&raw);
            &*clean
        } else {
            &*raw
        };
        let (hide, sensitive_start) = keys.check(row, !newline && n == BLOCK);
        let row = if hide { if newline { "<redacted:private-key>\n" } else { "<redacted:private-key>" } } else { row };
        if wanted.peek() == Some(&line) {
            wanted.next();
            if log.diagnostics.len() < 64 {
                let text = mask_secrets(row).chars().take_while(|&c| c != '\n').take(360).collect();
                log.diagnostics.push((line, text));
            }
        }
        let dest = if log.head.cost < head_budget { &mut log.head } else { &mut block };
        if dest.text.is_empty() {
            dest.first = line;
            dest.sensitive_start = sensitive_start;
        }
        dest.text.push_str(row);
        dest.cost += row.chars().count() + 9 * usize::from(newline);
        if block.text.len() >= BLOCK {
            log.push(std::mem::take(&mut block), limit - head_budget);
        }
        line += usize::from(newline);
    }
    if !block.text.is_empty() {
        log.push(block, limit - head_budget);
    }
    Ok(log)
}

impl Log {
    fn push(&mut self, block: Block, budget: usize) {
        self.tail_cost += block.cost;
        self.tail.push_back(block);
        while let Some(first) = self.tail.front() {
            if self.tail_cost - first.cost < budget {
                break;
            }
            self.tail_cost -= first.cost;
            self.tail.pop_front();
            self.omitted = true;
        }
    }

    fn emit(&mut self, input: &mut Input, name: &str, limit: usize, chunk: usize) {
        let mut text = std::mem::take(&mut self.head.text);
        let left = self.omitted.then(|| mask_secrets(&std::mem::take(&mut text)));
        let first = if self.omitted { self.tail.front().unwrap().first } else { 1 };
        let sensitive_start = self.omitted && self.tail.front().unwrap().sensitive_start;
        text.reserve(self.tail.iter().map(|b| b.text.len()).sum());
        for block in self.tail.drain(..) {
            text.push_str(&block.text);
        }
        // Drop a continuation only for a potentially sensitive oversized
        // token. A long unbroken ordinary string still retains its suffix.
        let suffix = if sensitive_start {
            text.trim_start_matches(|c: char| !c.is_whitespace() && !matches!(c, '"' | '\'' | ',' | ';'))
        } else {
            &text
        };
        let suffix = mask_secrets(suffix);
        drop(text);
        if !self.omitted && super::cuts(&suffix, limit).is_none() {
            input.add_span(name, &suffix, 1, chunk);
            return;
        }
        let prefix = left.as_deref().unwrap_or(&suffix);
        let head_budget = limit / 5;
        let end = boundary(prefix.char_indices(), head_budget).unwrap_or(prefix.len());
        let head = &prefix[..end];
        let last_head = head.matches('\n').count() + usize::from(!head.is_empty() && !head.ends_with('\n'));
        let mut remaining = limit - head_budget;
        input.add_span(name, head, 1, chunk);
        // Only add rows strictly inside the gap. Cap their share to preserve
        // the end of the log even for a very small user-provided budget.
        let mut skip =
            boundary(suffix.char_indices().rev().map(|(i, c)| (i + c.len_utf8(), c)), remaining).unwrap_or(0);
        let mut first_tail = first + suffix[..skip].matches('\n').count();
        let mut extra = Vec::new();
        // Diagnostics arrive in physical order. Shrink the tail incrementally
        // so a later diagnostic displaced by an earlier one stays eligible.
        let mut spare = remaining - (suffix[skip..].chars().count() + 9 * suffix[skip..].matches('\n').count());
        for (line, row) in &self.diagnostics {
            let cost = row.chars().count() + 24;
            let partial = *line == first_tail && skip > 0 && !suffix[..skip].ends_with('\n');
            if *line > last_head && (*line < first_tail || partial) && remaining >= limit / 2 + cost {
                extra.push((*line, row.as_str()));
                remaining -= cost;
                for c in suffix[skip..].chars() {
                    if spare >= cost {
                        break;
                    }
                    skip += c.len_utf8();
                    spare += if c == '\n' {
                        first_tail += 1;
                        10
                    } else {
                        1
                    };
                }
                spare -= cost;
            }
        }
        let count = extra.len();
        input.add_rows(name, extra.into_iter(), chunk, true);
        input.add_span(name, &suffix[skip..], first_tail, chunk);
        input.gaps.push(format!("{name}: sampled log, omitted text between lines {} and {first_tail} ({count} extra diagnostic excerpts retained, boundary rows may be partial)", last_head.max(1)));
    }
}

fn boundary(chars: impl Iterator<Item = (usize, char)>, mut budget: usize) -> Option<usize> {
    for (at, c) in chars {
        let cost = if c == '\n' { 10 } else { 1 };
        if cost > budget {
            return Some(at);
        }
        budget -= cost;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(raw: &str, limit: usize, diagnostics: &[usize]) -> Vec<(usize, String)> {
        let mut source = collect(&mut raw.as_bytes(), limit, diagnostics).unwrap();
        assert!(source.head.cost <= limit / 5 + BLOCK + 10);
        assert!(source.tail_cost <= limit + BLOCK * 11);
        let mut input = Input::default();
        source.emit(&mut input, "test.log", limit, 60_000);
        assert_eq!(input.gaps.len(), 1);
        input
            .chunks
            .iter()
            .flat_map(|c| c.ids.clone())
            .map(|id| (input.evidence.line(id), input.evidence.text(id).to_string()))
            .collect()
    }

    #[test]
    fn original_numbers_for_prefix_tail_and_omitted_diagnostics() {
        // First case fits in one raw block but exceeds the weighted budget.
        // Second discards whole blocks and trims the final retained block.
        for n in [100, 30_000] {
            let text = format!(
                "start\n{}FAIL parser\n{}Expected: exact\n{}last",
                "running\n".repeat(n),
                "running\n".repeat(n),
                "running\n".repeat(80)
            );
            let rows = sample(&text, 500, &[n * 2 + 3, n + 2, n + 2]);
            assert_eq!(rows.first().unwrap(), &(1, "start".into()));
            for item in [(n + 2, "FAIL parser".into()), (2 * n + 3, "Expected: exact".into())] {
                assert_eq!(rows.iter().filter(|&row| row == &item).count(), 1, "{rows:?}");
            }
            assert_eq!(rows.last().unwrap(), &(2 * n + 84, "last".into()));
        }
    }

    #[test]
    fn sparse_rows_keep_their_lines_when_one_displaces_another_from_the_tail() {
        let text =
            format!("begin\n{}FAIL one\n{}Expected: exact\n{}", "x\n".repeat(12), "f\n".repeat(10), "z".repeat(375));
        let mut source = collect(&mut text.as_bytes(), 500, &[14, 25]).unwrap();
        let mut input = Input::default();
        source.emit(&mut input, "test.log", 500, 60_000);
        let sparse: Vec<_> = input.chunks.iter().filter(|c| c.sparse).collect();
        assert_eq!(sparse.len(), 1);
        let prompt = input.prompt(sparse[0]);
        for (line, row) in [(14, "FAIL one"), (25, "Expected: exact")] {
            let id = sparse[0].ids.clone().find(|&id| input.evidence.line(id) == line).unwrap();
            assert!(prompt.contains(&format!("\n{id}| {row}\n")), "{prompt}");
        }
    }

    #[test]
    fn single_giant_unicode_line_keeps_both_ends() {
        let rows = sample(&format!("start{}итог", "я".repeat(4 * BLOCK)), 180, &[]);
        assert!(rows[0].1.starts_with("start") && rows.last().unwrap().1.ends_with("итог"));
        assert!(rows.iter().all(|(line, row)| *line == 1 && !row.contains('\u{fffd}')));
    }

    #[test]
    fn split_secrets_are_absent_from_tail_and_diagnostics() {
        let text = format!(
            "{}-----BEGIN RSA PRIVATE KEY-----\n{}-----END RSA PRIVATE KEY-----\nfinished",
            "x".repeat(BLOCK - 10),
            "secret-material\n".repeat(20_000)
        );
        let rows = sample(&text, 300, &[10_000]);
        assert!(!format!("{rows:?}").contains("secret-material"));
        assert_eq!(rows.last().unwrap(), &(20_003, "finished".into()));
        let text = format!("{} password={}HIDDEN\nfinished", "x".repeat(BLOCK - 4), "x".repeat(BLOCK * 6));
        let rows = sample(&text, 300, &[]);
        assert!(!format!("{rows:?}").contains("HIDDEN"));
        assert_eq!(rows.last().unwrap(), &(2, "finished".into()));
    }

    #[test]
    fn binary_bytes_in_omitted_data_still_abort() {
        let raw = format!("{}\0{}", "x".repeat(BLOCK * 3), "x".repeat(BLOCK * 3));
        assert!(collect(&mut raw.as_bytes(), 200, &[]).is_err());
    }
}
