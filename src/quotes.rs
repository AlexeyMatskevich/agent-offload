//! Сверка цитат: каждый «путь:строка — "дословный фрагмент"» из ответа Qwen
//! проверяется по файлу и помечается [✓] / [≈ line N] / [✗ …]. Так ошибка
//! маленькой модели видна сразу, а не после того, как умная модель на неё опёрлась.

use regex::Regex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;

/// Начало цитаты: путь:строка[-строка] — "   (или «, или `)
static HEAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"([\p{L}\p{N}_.@+~/()\[\]$,=-]+):(\d+)(?:[-–](\d+))?\s*[—–:-]{1,2}\s*(["«`])"#).unwrap()
});
static AFTER_OK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*($|[—–-]{1,2}\s|\[|[).,;]\s*($|[—–-]{1,2}\s))").unwrap());
/// Пометки, которые модель написала сама (или которые ей подсказал текст файла):
/// убираем до сверки, иначе «[✓]» от модели выглядел бы как проверенный.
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
    end: usize, // байтовая позиция сразу после закрывающей кавычки
    file: String,
    from: Option<usize>,
    to: Option<usize>,
    quote: String,
    escaped: bool,
}

/// Цитаты в одной строке ответа. Конец цитаты — последняя закрывающая кавычка,
/// за которой идёт конец строки, « — пояснение», пометка или следующая цитата:
/// так переживают цитаты с кавычками внутри ("name" = "…";) без экранирования.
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
        // Следующая цитата в той же строке ограничивает эту: конец ищем до неё.
        let limit = HEAD.find(&line[q_start..]).map(|m| q_start + m.start()).unwrap_or(line.len());
        let mut end = None;
        for (i, ch) in line[q_start..limit].char_indices() {
            if ch == close && AFTER_OK.is_match(&line[q_start + i + ch.len_utf8()..]) {
                end = Some(q_start + i); // берём последнюю подходящую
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

/// Модель иногда цитирует с префиксом нумерации «123| » или обрезает многоточием.
fn clean_quote(q: &str, escaped: bool) -> String {
    let mut s = if escaped { q.replace("\\\"", "\"").replace("\\\\", "\\") } else { q.to_string() };
    s = NUM_PREFIX.replace(&s, "").into_owned();
    s = TRUNC_TAIL.replace(&s, "").into_owned();
    let t = s.trim();
    let t = t.strip_prefix("...").or_else(|| t.strip_prefix('…')).unwrap_or(t);
    let t = t.strip_suffix("...").or_else(|| t.strip_suffix('…')).unwrap_or(t);
    norm(t)
}

/// Текст файла для сверки: прочитанный хвост (без цветов, с замаскированными
/// секретами), номер его первой строки и число строк всего. Строки не
/// раскладываются в вектор: в файле из одних переводов строк их десятки миллионов.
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

    /// Нормализованные строки a..=b (номера с 1), только из прочитанной части.
    fn window(&self, a: usize, b: usize) -> (usize, Vec<String>) {
        let lo = a.max(self.first);
        if b < lo {
            return (lo, Vec::new());
        }
        (lo, self.body.split('\n').skip(lo - self.first).take(b - lo + 1).map(norm).collect())
    }

    /// Номер первой строки, где цитата есть целиком.
    fn find(&self, quote: &str) -> Option<usize> {
        let head = quote.split(' ').next().unwrap_or(quote);
        self.body.split('\n').position(|l| l.contains(head) && norm(l).contains(quote)).map(|i| i + self.first)
    }
}

/// resolve(путь из ответа) -> реальный путь. Возвращает текст с пометками и счётчики.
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
        // Номер, который не разобрался (переполнение) или равен 0, ни на что не указывает.
        let (Some(from), Some(to)) = (c.from.filter(|&n| n > 0), c.to) else {
            st.bad += 1;
            return "[✗ bad line number]".into();
        };
        if quote.chars().count() < MIN_QUOTE {
            st.bad += 1;
            return "[✗ quote shorter than 10 chars, not checked]".into();
        }
        // Читаем так же, как файл видела модель: без цветов и с замаскированными секретами.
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
        // Огромный диапазон «подтвердил» бы что угодно: сверяем тогда только первую строку.
        let to = if to < from || to - from > MAX_RANGE { from } else { to };
        if from > n {
            st.bad += 1;
            return format!("[✗ file has only {n} lines]");
        }
        if from < file.first {
            st.bad += 1;
            return format!("[✗ line {from} is in the unread head of the file]");
        }
        // Нужны только строки рядом с цитатой: from-3 ..= to+4.
        let (lo, win) = file.window(from.saturating_sub(3), to + 4);
        let get = |i: usize| i.checked_sub(lo).and_then(|k| win.get(k));
        let hit = |i: isize| i >= 1 && get(i as usize).is_some_and(|l| l.contains(&quote));
        let join = |a: usize, b: usize| (a..=b).filter_map(get).map(String::as_str).collect::<Vec<_>>().join(" ");
        if (from..=to).any(|i| hit(i as isize)) || join(from, to).contains(&quote) {
            st.ok += 1;
            return "[✓]".into();
        }
        // Сначала целиком на соседней строке (сдвиг номера), потом перенос на несколько строк.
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

    /// Пометки, написанные моделью, снимаются в старом (русском) и новом виде;
    /// хвост обрезанной длинной строки снимается в обоих видах.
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

    /// Файл больше предела чтения: номера строк в хвосте настоящие, цитата
    /// из непрочитанного начала помечается отдельно, а не «нет в файле».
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
        // ~1000 байт с конца: примерно последние 40 строк
        let (out, st) = verify_limited(&t, &r, 1000);
        let lines: Vec<_> = out.lines().collect();
        assert!(lines[0].ends_with("[✓]"), "{}", lines[0]);
        assert!(lines[1].contains("[≈ line 1990]"), "{}", lines[1]);
        assert!(lines[2].contains("[✗ line 10 is in the unread head of the file]"), "{}", lines[2]);
        assert!(lines[3].contains("found on line 1995"), "{}", lines[3]);
        assert!(lines[4].contains("[✗ file has only 2001 lines]") || lines[4].contains("[✗ text not in file]"), "{}", lines[4]);
        assert_eq!((st.total, st.ok, st.shifted, st.bad), (5, 1, 1, 3));
        // тот же ответ при чтении целиком
        let (_, st) = verify(&t, &r);
        assert_eq!((st.ok, st.shifted, st.bad), (2, 1, 2));
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Номер строки, который не помещается в usize, или 0 — не строка 1.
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
