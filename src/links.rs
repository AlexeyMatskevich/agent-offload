//! Ties between the steps of a path. The model names the step each step
//! follows from. Rust looks for a name in the source that connects the two
//! lines. A tie is a hint: it shows where a name is shared, not that a call runs.

use regex::Regex;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

/// Adjacent lines of masked source: a whole file or one line.
#[derive(Clone, Copy)]
pub struct Block<'a> {
    pub path: &'a str,
    pub first: usize,
    pub text: &'a str,
}

/// A path and a line number.
pub type At<'p> = (&'p str, usize);

/// Longer lines are minified or generated and connect everything with everything.
const MAX_LINE: usize = 8 << 10;
/// Names on more lines than this do not single out a connection.
const RARE: usize = 12;
/// A parameter list or a registration call may spread over this many lines.
const SPREAD: usize = 12;

const MODIFIERS: &str = r"(?:(?:pub(?:\([^)]*\))?|export|default|declare|async|static|const|unsafe|public|private|protected|override|inline|constexpr|virtual|extern|abstract|final)\s+)*";

/// Definitions introduced by a keyword, by an arrow function, and by a
/// parameter list followed by a body or a return type.
static DEFINITIONS: LazyLock<[Regex; 4]> = LazyLock::new(|| {
    [
        format!(r"^\s*{MODIFIERS}(?:fn|function\*?|def|class|struct|impl|interface|trait|func)\s+([A-Za-z_$][\w$]*)"),
        format!(r"^\s*{MODIFIERS}(?:(?:let|var)\s+)?(?:[\w$]+\.)*([A-Za-z_$][\w$]*)\s*(?::[^=]+)?=\s*(?:async\s*)?(?:\([^;]*?\)|[\w$]+)\s*(?::[^=;]+)?=>"),
        format!(r"^\s*{MODIFIERS}([A-Za-z_$][\w$]*)\s*\(.*\)\s*(?::\s*[^=;]+)?\{{\s*$"),
        r"^(?:[\w:<>,*&]+[\s*&]+)+(?:\w+::)*([A-Za-z_]\w*)\s*\([^;]*$".to_string(),
    ]
    .map(|p| Regex::new(&p).unwrap())
});
/// A method whose parameters start on the next line. The closing line decides.
static OPEN_METHOD: LazyLock<Regex> = LazyLock::new(|| Regex::new(&format!(r"^\s*{MODIFIERS}([A-Za-z_$][\w$]*)\s*\(\s*$")).unwrap());
static NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[\p{Alphabetic}_$][\w$]*").unwrap());
/// `turn.error` says more than `turn` or `error` alone.
static MEMBER: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*)+").unwrap());
static LITERAL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#""([^"\s]{3,80})"|'([^'\s]{3,80})'|`([^`\s]{3,80})`"#).unwrap());

/// Words that carry control flow or appear on unrelated lines everywhere.
const COMMON: &[&str] = &[
    "addEventListener", "altKey", "and", "any", "args", "arguments", "Array", "as_ref", "as_str", "async", "await", "bool", "boolean", "break",
    "case", "catch", "class", "clearTimeout", "clone", "collect", "console", "const", "continue", "ctrlKey", "current", "data", "debug", "default",
    "detail", "dispatchEvent", "document", "elif", "else", "eprintln", "Error", "error", "Event", "event", "except", "Exception", "export",
    "extends", "False", "false", "filter", "final", "finally", "find", "for", "format", "from", "function", "get", "id", "if", "impl", "import",
    "in", "info", "int", "into", "is", "item", "items", "iter", "JSON", "key", "kwargs", "len", "length", "let", "line", "log", "logger", "logging",
    "map", "match", "Math", "message", "metaKey", "mut", "name", "new", "None", "not", "null", "number", "Object", "object", "Ok", "Option", "or",
    "path", "preventDefault", "print", "println", "private", "process", "Promise", "pub", "public", "push", "raise", "redacted",
    "removeEventListener", "request", "requestAnimationFrame", "Result", "result", "return", "self", "set", "setTimeout", "shiftKey", "Some",
    "static", "std", "str", "String", "string", "struct", "super", "switch", "target", "text", "then", "this", "throw", "to_string", "True", "true",
    "try", "type", "typeof", "undefined", "unwrap", "usize", "value", "var", "Vec", "void", "warn", "warning", "while", "window", "with", "yield",
];
/// Members of these say which platform the code runs on, not what it shares.
const PLATFORM: &[&str] = &["Array", "JSON", "Math", "Object", "Promise", "console", "document", "event", "logger", "logging", "process", "window"];

fn common(name: &str) -> bool {
    name.len() < 3 || COMMON.contains(&name)
}

/// The closing slash of a regular expression literal that starts at `start`.
/// After a value the slash divides.
fn regex_end(b: &[u8], start: usize) -> Option<usize> {
    let before = b[..start].trim_ascii_end();
    let word = before.iter().rev().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'$')).count();
    let value = match &before[before.len() - word..] {
        [] => before.last().is_some_and(|c| matches!(c, b')' | b']' | b'}' | b'"' | b'\'' | b'`' | b'<')),
        word => !matches!(word, b"return" | b"typeof" | b"case" | b"in" | b"of"),
    };
    let (mut i, mut class) = (start + 1, false);
    while !value && i < b.len() && b[i] != b'\n' {
        match b[i] {
            b'\\' => i += 1,
            b'[' => class = true,
            b']' => class = false,
            b'/' if !class => return Some(i),
            _ => {}
        }
        i += 1;
    }
    None
}

/// Blank out comments and the contents of strings byte for byte: offsets stay
/// valid, and a name mentioned in a log message is no longer code.
fn code_only(path: &str, text: &str) -> String {
    let ext = path.rsplit('.').next().unwrap_or("");
    let python = matches!(ext, "py" | "pyi");
    let hash = python || matches!(ext, "bash" | "nix" | "nu" | "pl" | "rb" | "sh" | "toml" | "yaml" | "yml");
    let slashes = !hash || ext == "nix";
    let script = matches!(ext, "cjs" | "cts" | "js" | "jsx" | "mjs" | "mts" | "svelte" | "ts" | "tsx" | "vue");
    let rust = ext == "rs";
    let b = text.as_bytes();
    let mut out = b.to_vec();
    let mut blank = |r: Range<usize>| out[r].iter_mut().filter(|c| **c != b'\n').for_each(|c| *c = b' ');
    let until = |from: usize, end: &str| text.get(from..).and_then(|t| t.find(end)).map_or(b.len(), |n| from + n);
    // The end of a quoted string; without one it stops at the line end.
    let quoted = |from: usize, quote: u8, lines: bool| {
        let mut i = from;
        while i < b.len() && b[i] != quote && (lines || b[i] != b'\n') {
            i += if b[i] == b'\\' { 2 } else { 1 };
        }
        i.min(b.len())
    };
    // Open braces inside each `${…}` of a template literal.
    let mut templates: Vec<usize> = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let rest = &b[i..];
        let resume = b[i] == b'}' && templates.last() == Some(&0);
        if hash && b[i] == b'#' && (i == 0 || b[i - 1].is_ascii_whitespace()) || !hash && rest.starts_with(b"//") {
            let end = until(i, "\n");
            blank(i..end);
            i = end;
        } else if slashes && rest.starts_with(b"/*") {
            let end = (until(i + 2, "*/") + 2).min(b.len());
            blank(i..end);
            i = end;
        } else if python && (rest.starts_with(b"\"\"\"") || rest.starts_with(b"'''")) {
            let end = (until(i + 3, &text[i..i + 3]) + 3).min(b.len());
            blank(i..end);
            i = end;
        } else if rust && b[i] == b'r' && (i == 0 || !b[i - 1].is_ascii_alphanumeric() && b[i - 1] != b'_')
            && rest[1..].iter().find(|c| **c != b'#') == Some(&b'"')
        {
            let hashes = rest[1..].iter().take_while(|c| **c == b'#').count();
            let start = i + 2 + hashes;
            let end = until(start, &format!("\"{}", "#".repeat(hashes)));
            blank(start..end);
            i = (end + 1 + hashes).min(b.len());
        } else if rust && b[i] == b'\'' {
            // A character, or else a lifetime.
            let end = if rest.get(1) == Some(&b'\\') { quoted(i + 1, b'\'', false) } else { i + 1 + text[i + 1..].chars().next().map_or(0, char::len_utf8) };
            if b.get(end) == Some(&b'\'') {
                blank(i + 1..end);
                i = end;
            }
            i += 1;
        } else if script && b[i] == b'/' && let Some(end) = regex_end(b, i) {
            blank(i + 1..end);
            i = end + 1;
        } else if script && (b[i] == b'`' || resume) {
            if resume {
                templates.pop();
            }
            let mut end = i + 1;
            while end < b.len() && b[end] != b'`' && !b[end..].starts_with(b"${") {
                end += if b[end] == b'\\' { 2 } else { 1 };
            }
            let end = end.min(b.len());
            blank(i + 1..end);
            i = end + 1;
            if b.get(end) == Some(&b'$') {
                templates.push(0);
                i += 1;
            }
        } else if matches!(b[i], b'"' | b'\'') {
            let end = quoted(i + 1, b[i], rust);
            blank(i + 1..end);
            i = end + 1;
        } else {
            if let Some(depth) = templates.last_mut() {
                match b[i] {
                    b'{' => *depth += 1,
                    b'}' => *depth -= 1,
                    _ => {}
                }
            }
            i += 1;
        }
    }
    String::from_utf8(out).unwrap_or_else(|_| text.to_owned())
}

/// What follows a name after `::<T>` or `<T>`.
fn after_generics(rest: &str) -> &str {
    let open = rest.strip_prefix("::").unwrap_or(rest);
    if !open.starts_with('<') {
        return rest;
    }
    let (mut depth, mut last) = (0, ' ');
    for (i, c) in open.char_indices().take(300) {
        match c {
            '<' => depth += 1,
            '>' if !matches!(last, '=' | '-') => depth -= 1,
            _ => {}
        }
        if depth == 0 {
            return &open[i + 1..];
        }
        last = c;
    }
    rest
}

fn indent(text: &str) -> usize {
    text.len() - text.trim_start().len()
}

/// A line of source and the same line without comments and string contents.
struct Row<'a> {
    text: &'a str,
    code: String,
}

impl<'a> Row<'a> {
    fn names(&self) -> impl Iterator<Item = &'a str> {
        NAME.find_iter(&self.code).map(|m| &self.text[m.range()])
    }

    fn members(&self) -> impl Iterator<Item = &'a str> {
        MEMBER.find_iter(&self.code).map(|m| &self.text[m.range()])
            .filter(|m| !PLATFORM.contains(&m.split('.').next().unwrap_or("")))
    }

    fn literals(&self) -> impl Iterator<Item = &'a str> {
        LITERAL.captures_iter(self.text)
            // A quote inside a comment or another string is blank in the code.
            .filter(|c| self.code.as_bytes()[c.get(0).unwrap().start()] != b' ')
            .filter_map(|c| c.iter().skip(1).flatten().next().map(|m| m.as_str()))
            .filter(|l| !common(l) && !l.contains("<redacted"))
    }

    fn mentions(&self, name: &str) -> bool {
        self.names().any(|n| n == name)
    }

    fn called(&self, name: &str) -> bool {
        self.code.match_indices(name).any(|(at, _)| {
            after_generics(&self.code[at + name.len()..]).starts_with('(')
                && !self.code[..at].ends_with(|c: char| c.is_alphanumeric() || c == '_' || c == '$')
        })
    }

    /// A name that is also an everyday word counts only when it is called.
    fn uses(&self, name: &str) -> bool {
        if common(name) { self.called(name) } else { self.mentions(name) }
    }

    fn defines(&self, by: &Regex) -> Option<&'a str> {
        let name = &self.text[by.captures(&self.code)?.get(1)?.range()];
        (!matches!(name, "if" | "for" | "while" | "switch" | "catch" | "match" | "return" | "with" | "function")).then_some(name)
    }

    fn blank(&self) -> bool {
        self.code.trim().is_empty()
    }

    /// The end of a parameter list over several lines belongs to its definition.
    fn closes(&self) -> bool {
        self.code.trim_start().starts_with(')')
    }
}

#[derive(Default)]
struct File<'a> {
    rows: BTreeMap<usize, Row<'a>>,
    definitions: BTreeMap<usize, &'a str>,
}

impl<'a> File<'a> {
    fn definition(&self, line: usize) -> Option<&'a str> {
        let row = &self.rows[&line];
        if row.blank() {
            return None;
        }
        DEFINITIONS.iter().find_map(|r| row.defines(r)).or_else(|| {
            let name = row.defines(&OPEN_METHOD)?;
            let end = (line + 1..=line + SPREAD).map_while(|n| self.rows.get(&n)).find(|r| !r.blank() && indent(&r.code) <= indent(&row.code))?;
            (end.closes() && end.code.trim_end().ends_with('{')).then_some(name)
        })
    }

    /// The definition on the line itself, then those around it, innermost first.
    fn scopes(&self, line: usize) -> Vec<(usize, &'a str)> {
        let Some(row) = self.rows.get(&line) else { return Vec::new() };
        let mut found: Vec<_> = self.definitions.get(&line).map(|n| (line, *n)).into_iter().collect();
        let (mut last, mut level) = (line, indent(row.text));
        for (&line, row) in self.rows.range(..line).rev() {
            // Text between distant rows was never read.
            if last - line > 1 || level == 0 {
                break;
            }
            last = line;
            if !row.blank() && !row.closes() && indent(&row.code) < level {
                level = indent(&row.code);
                found.extend(self.definitions.get(&line).map(|n| (line, *n)));
            }
        }
        found
    }

    /// Whether the body of the definition calls `name`. A function defined
    /// inside it may never run, so its body does not count.
    fn body_calls(&self, definition: usize, name: &str) -> bool {
        let level = indent(&self.rows[&definition].code);
        let (mut last, mut inner) = (definition, None);
        for (&line, row) in self.rows.range(definition + 1..) {
            if line - last > 1 {
                break;
            }
            last = line;
            if row.blank() || row.closes() {
                continue;
            }
            let at = indent(&row.code);
            if at <= level {
                break;
            }
            if inner.is_some_and(|i| at > i) {
                continue;
            }
            inner = self.definitions.contains_key(&line).then_some(at);
            if inner.is_none() && row.called(name) {
                return true;
            }
        }
        false
    }

    /// Whether the handler is registered for this exact event or route: named
    /// beside it, as the next argument, or defined under a decorator with it.
    fn registers(&self, literal: &str, (definition, handler): (usize, &str)) -> bool {
        let has = |r: &Row| r.text.contains(literal) && r.literals().any(|l| l == literal);
        let decorated = (1..=SPREAD).map_while(|n| self.rows.get(&definition.checked_sub(n)?))
            .take_while(|r| r.code.trim_start().starts_with(['@', '#']))
            .any(has);
        decorated || self.rows.iter().filter(|(line, r)| **line != definition && has(r)).any(|(line, r)| {
            let alone = r.code.trim().trim_matches(['"', '\'', '`', ',', ' ']).is_empty();
            r.mentions(handler) || alone && self.rows.get(&(line + 1)).is_some_and(|r| r.mentions(handler))
        })
    }
}

pub struct Source<'a> {
    files: HashMap<&'a str, File<'a>>,
    /// How many lines contain each name.
    spread: HashMap<&'a str, usize>,
}

impl<'a> Source<'a> {
    /// Earlier blocks win where two contain the same line.
    pub fn new(blocks: impl Iterator<Item = Block<'a>>) -> Self {
        let mut files: HashMap<&str, File> = HashMap::new();
        for b in blocks {
            let code = code_only(b.path, b.text);
            let file = files.entry(b.path).or_default();
            for (i, (text, code)) in b.text.split('\n').zip(code.split('\n')).enumerate() {
                let (text, code) = if text.len() > MAX_LINE { ("", "") } else { (text, code) };
                file.rows.entry(b.first + i).or_insert_with(|| Row { text, code: code.to_owned() });
            }
        }
        let mut spread = HashMap::new();
        for file in files.values_mut() {
            file.definitions = file.rows.keys().filter_map(|&line| Some((line, file.definition(line)?))).collect();
            for row in file.rows.values() {
                for name in row.names().chain(row.members()).collect::<HashSet<_>>() {
                    *spread.entry(name).or_insert(0) += 1;
                }
            }
        }
        Self { files, spread }
    }

    /// The name that connects `from` to `to`, or None when the text shows none.
    pub fn tie(&self, from: At, to: At) -> Option<&'a str> {
        let (source, target) = (self.files.get(from.0)?, self.files.get(to.0)?);
        let (a, b) = (source.rows.get(&from.1)?, target.rows.get(&to.1)?);
        let (before, after) = (source.scopes(from.1), target.scopes(to.1));
        let (outer, inner) = (before.first().copied(), after.first().copied());
        // A call reaches the body, or both lines belong to one function.
        after.iter().map(|d| d.1).find(|n| a.uses(n))
            .or_else(|| inner.filter(|_| from.0 == to.0 && outer == inner).map(|d| d.1))
            // An event or route name appears on both sides.
            .or_else(|| b.literals().find(|l| a.literals().any(|x| x == *l)))
            .or_else(|| a.literals().find(|l| inner.is_some_and(|d| target.registers(l, d))))
            // A handler is registered or passed on by the next line.
            .or_else(|| outer.map(|d| d.1).filter(|n| b.uses(n)))
            // The call is on another line of the same function, in either direction.
            .or_else(|| inner.map(|d| d.1).filter(|n| outer.is_some_and(|d| source.body_calls(d.0, n))))
            .or_else(|| outer.map(|d| d.1).filter(|n| inner.is_some_and(|d| target.body_calls(d.0, n))))
            // Shared state: take the rarest name, and only a rare one.
            .or_else(|| {
                let seen: HashSet<_> = a.members().chain(a.names()).collect();
                b.members().chain(b.names().filter(|n| n.len() > 3 && !common(n)))
                    .filter(|n| seen.contains(n))
                    .map(|n| (self.spread.get(n).copied().unwrap_or(0), n))
                    .filter(|&(count, _)| count <= RARE)
                    .min_by_key(|&(count, n)| (count, std::cmp::Reverse(n.len())))
                    .map(|(_, n)| n)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const EDITOR: &str = "export async function goToFinding(direction:1|-1){\n await goTo(target);\n}\nasync function goTo(target:Finding){\n openWindow(latest(target)??target,'pinned');\n}\n  travel(redo=false,{keepFocus=false}={}){\n    window.dispatchEvent(new CustomEvent('document-history-travel',{detail:1}));\n  }\nconst keys=(event:KeyboardEvent)=>{\n void goToFinding(event.shiftKey?-1:1);\n};\n";
    const UPLOAD: &str = " job.cancel=()=>{job.finished=true;};\n const check=(state:EditorState)=>{if(!image)job.cancel();};\n const history=(event:Event)=>{check(destination);};\n window.addEventListener('document-history-travel',history);\n";

    fn source<'a>(files: &[(&'a str, &'a str)]) -> Source<'a> {
        Source::new(files.iter().map(|&(path, text)| Block { path, first: 1, text }))
    }

    #[test]
    fn a_tie_is_a_name_written_on_both_sides() {
        let s = source(&[("e.ts", EDITOR), ("u.ts", UPLOAD)]);
        let tie = |a, b| s.tie(a, b);
        assert_eq!(tie(("e.ts", 11), ("e.ts", 1)), Some("goToFinding"), "a call and its definition");
        assert_eq!(tie(("e.ts", 11), ("e.ts", 2)), Some("goToFinding"), "a call and a line of the body");
        assert_eq!(tie(("e.ts", 4), ("e.ts", 5)), Some("goTo"), "two lines of one function");
        assert_eq!(tie(("e.ts", 8), ("u.ts", 4)), Some("document-history-travel"), "an event name");
        assert_eq!(tie(("e.ts", 8), ("u.ts", 3)), Some("document-history-travel"), "a handler registered elsewhere");
        assert_eq!(tie(("u.ts", 3), ("u.ts", 4)), Some("history"), "a handler and its registration");
        assert_eq!(tie(("u.ts", 2), ("u.ts", 1)), Some("cancel"), "a member function");
        assert_eq!(tie(("e.ts", 1), ("e.ts", 4)), Some("goTo"), "a call on another line of the function");
        assert_eq!(tie(("e.ts", 2), ("u.ts", 1)), None);
        assert_eq!(tie(("e.ts", 5), ("u.ts", 3)), None);
    }

    #[test]
    fn definitions_are_recognised_across_languages() {
        let name = |text: &str| source(&[("a.ts", text)]).files["a.ts"].definitions.get(&1).map(|n| n.to_string());
        for (text, expected) in [
            ("pub(crate) async fn locate(question: &str) -> Result<Outcome, Error> {", "locate"),
            ("    def pause(self, unload: bool = False) -> str:", "pause"),
            ("  travel(redo=false,{keepFocus=false}={}){", "travel"),
            ("export const addWord=(finding:Finding)=>{", "addWord"),
            ("bool host_available_memory(HostMemory& m, const std::string& meminfo_arg,", "host_available_memory"),
            ("uint64_t Pool::ram_budget(bool* known, bool pinned) {", "ram_budget"),
            ("  async save(\n    order: Order,\n  ): Promise<void> {\n    write(order);\n  }", "save"),
        ] {
            assert_eq!(name(text).as_deref(), Some(expected), "{text}");
        }
        for text in ["  if (ready(state)) {", " for(const x of rows(state)){", "    result = router.pause(unload)", "  return call(a, b)", "} catch (error) {", "  save(\n    order,\n  );"] {
            assert_eq!(name(text), None, "{text}");
        }
    }

    #[test]
    fn scopes_reach_past_blank_lines_and_long_signatures() {
        let text = "fn locate_with(\n    question: &str,\n) -> Result<Outcome, Error> {\n    let a = 1;\n\n    let r = chat(a);\n}\nfn request(\n    path: &str,\n) {\n    let turn_error = 1;\n    turn.error = path;\n}\nraise turn.error\n";
        let s = source(&[("a.rs", text), ("b.rs", "let res = request(\ndrop(request);")]);
        assert_eq!(s.files["a.rs"].scopes(6), [(1, "locate_with")]);
        assert_eq!(s.tie(("b.rs", 1), ("a.rs", 11)), Some("request"), "an everyday word that is called");
        assert_eq!(s.tie(("b.rs", 2), ("a.rs", 11)), None);
        assert_eq!(s.tie(("a.rs", 12), ("a.rs", 14)), Some("turn.error"));
    }

    #[test]
    fn comments_strings_and_nested_functions_are_not_calls() {
        let target = "def persist():\n    write()\n";
        for body in [
            "def outer():\n    start()\n    # persist() was removed\n",
            "def outer():\n    start()\n    log.info(\"persist() disabled\")\n",
            "def outer():\n    start()\n    \"\"\"\n    persist() is gone\n    \"\"\"\n",
            "def outer():\n    start()\n    def audit():\n        persist()\n    finish()\n",
        ] {
            assert_eq!(source(&[("a.py", body), ("b.py", target)]).tie(("a.py", 2), ("b.py", 1)), None, "{body}");
        }
        let s = source(&[("a.rs", "fn outer() {\n    start();\n    persist::<Order>();\n}\n"), ("b.rs", "fn persist<T>() {}\n")]);
        assert_eq!(s.tie(("a.rs", 2), ("b.rs", 1)), Some("persist"), "a generic call");
    }

    #[test]
    fn equal_names_and_masks_are_not_one_scope() {
        let s = source(&[("a.py", "class Cart:\n    def save(self):\n        charge()\nclass Theme:\n    def save(self):\n        repaint()\n")]);
        assert_eq!(s.tie(("a.py", 3), ("a.py", 6)), None, "two methods with one name");
        let s = source(&[("a.ts", "console.log(one);\nconst key='<redacted:api-key>';"), ("b.ts", "console.log(two);\nconst other='<redacted:api-key>';")]);
        assert_eq!(s.tie(("a.ts", 1), ("b.ts", 1)), None);
        assert_eq!(s.tie(("a.ts", 2), ("b.ts", 2)), None);
    }

    #[test]
    fn a_registration_needs_the_exact_name_and_the_handler() {
        let tie = |from: &str, to: &str, line| source(&[("a.ts", from), ("b.ts", to)]).tie(("a.ts", 1), ("b.ts", line)).map(str::to_owned);
        assert_eq!(tie("bus.emit('save');", "function saveDraft() {}", 1), None);
        assert_eq!(tie("fetch('/api');", "function list() {}\napp.get('/api/v2', list);", 1), None);
        assert_eq!(tie("bus.emit('save');", "function saveDraft() {}\nbus.on(\n  'save',\n  saveDraft,\n);", 1).as_deref(), Some("save"));
        let s = source(&[("a.py", "client.get('/orders')"), ("b.py", "@app.get('/orders')\ndef orders():\n    return load()\n")]);
        assert_eq!(s.tie(("a.py", 1), ("b.py", 3)), Some("/orders"), "a decorated handler");
    }

    #[test]
    fn unread_text_and_common_words_do_not_tie() {
        let line = |path, first, text| Block { path, first, text };
        let s = Source::new([
            line("a.py", 1, "def outer():"), line("a.py", 90, "    event = request.data"), line("a.py", 91, "    persist()"),
            line("b.py", 5, "    data = event.value"), line("c.py", 1, "def persist():"),
        ].into_iter());
        assert!(s.files["a.py"].scopes(90).is_empty(), "the lines between were never read");
        assert_eq!(s.tie(("a.py", 90), ("b.py", 5)), None);
        assert_eq!(s.tie(("a.py", 1), ("c.py", 1)), None, "a call past a gap");
    }

    #[test]
    fn code_only_keeps_offsets_and_code_in_templates() {
        for (path, text, expected) in [
            ("a.ts", "f(`w ${size(`${a}`)} px`, 'не \\' x') // g()", "f(`  ${size(`${a}`)}   `, '         ')       "),
            ("a.ts", "a(/* b(\nc( */ d)", "a(     \n      d)"),
            ("a.ts", "x.split(/[`/]\\//g).map(f); a / b; return /'/.test(c)", "x.split(/      /g).map(f); a / b; return / /.test(c)"),
            ("a.tsx", "<b>{n}</b>;<i/>;g('x')", "<b>{n}</b>;<i/>;g(' ')"),
            ("a.rs", "fn f<'a>(c: char) { c == '\"' && r#\"x(\"#.is(c) }", "fn f<'a>(c: char) { c == ' ' && r#\"  \"#.is(c) }"),
            ("a.py", "x = 'a' # b()", "x = ' '      "),
        ] {
            assert_eq!(code_only(path, text), expected);
        }
    }

    #[test]
    fn a_large_minified_file_stays_cheap() {
        let row = "'item',name,".repeat(600);
        let text = format!("{row}\n").repeat(140) + &"'item',name,".repeat(20_000);
        let started = std::time::Instant::now();
        let s = source(&[("a.js", &text)]);
        assert_eq!(s.tie(("a.js", 1), ("a.js", 142)), None);
        s.tie(("a.js", 1), ("a.js", 2));
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
    }
}
