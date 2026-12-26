//! agent-offload: a single binary; the command is chosen by the symlink name (qrun, qdigest,
//! qlocate, qwen-mcp) or by the first argument (agent-offload run|digest|locate|mcp).

mod client;
mod digest;
mod locate;
mod mcp;
mod paths;
mod privdir;
mod qrun;
mod quotes;
mod util;

use std::path::Path;

const QDIGEST_USAGE: &str = "qdigest [--root DIR] [--glob GLOB] [--lines N] [--prefilter REGEX] \"question\"
  qdigest [--lines N] [--prefilter REGEX] \"question\" file... | -
  command | qdigest \"question\" -

With no files, search documents and logs under DIR (default current directory).
--glob selects visible files by pattern instead of default document extensions.
Ranked answers are not exhaustive. --prefilter boosts matches in this mode.
Select up to N source excerpts (default 20, range 1-60). Input from stdin
is saved to a private file. [✓] marks an excerpt from the masked source.
The role after [✓] is a model interpretation.
--prefilter first tries matching paragraphs, headings and nearby context
(case-insensitive Rust regex). Omit for counts and exhaustive searches.
Exit code: 3 - partial result or invalid selections, 69 - model server unavailable.";

const QLOCATE_USAGE: &str = "qlocate [--root DIR] [--steps N] \"what to find\" [subdirs...]

Search read-only inside the root (default current directory). Return up to
15 source excerpts with model interpretations. --steps sets the turn ceiling
(2-200, default 200, including the final answer). Duplicate calls are skipped.
Tool results share a working context of up to 110000 tokens.
Exit code: 3 - partial result or invalid selections, 69 - model server unavailable.";

fn exit_for(e: &client::Error) -> i32 {
    match e {
        client::Error::Down(_) | client::Error::NotReady(_) | client::Error::Blocked(_) => 69,
        client::Error::Other(_) => 1,
    }
}

/// Numeric flag value; missing or non-numeric value gives None (the caller
/// prints usage and exits with code 2 rather than silently using the default).
pub fn num_arg<T: std::str::FromStr>(v: Option<&String>) -> Option<T> {
    v.and_then(|v| v.parse().ok())
}

fn qdigest(argv: Vec<String>) -> i32 {
    let mut max_lines: usize = 20;
    let mut pattern = None;
    let (mut root, mut glob) = (None, None);
    let mut rest = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            flag @ ("--root" | "--glob") => {
                i += 1;
                let Some(value) = argv.get(i).filter(|s| !s.trim().is_empty()) else {
                    eprintln!("qdigest: {flag} needs a value\n{QDIGEST_USAGE}");
                    return 2;
                };
                if flag == "--root" {
                    root = Some(value.as_str());
                } else {
                    if let Err(e) = digest::validate_glob(value) {
                        eprintln!("qdigest: {e}");
                        return 2;
                    }
                    glob = Some(value.as_str());
                }
            }
            "--prefilter" => {
                i += 1;
                let Some(raw) = argv.get(i) else {
                    eprintln!("qdigest: --prefilter needs a regex\n{QDIGEST_USAGE}");
                    return 2;
                };
                match digest::compile_prefilter(raw) {
                    Ok(re) => pattern = Some(re),
                    Err(e) => {
                        eprintln!("qdigest: {e}");
                        return 2;
                    }
                }
            }
            "--lines" | "-n" => {
                i += 1;
                let Some(n) = num_arg(argv.get(i)) else {
                    eprintln!("qdigest: --lines needs a number\n{QDIGEST_USAGE}");
                    return 2;
                };
                max_lines = n;
            }
            "-h" | "--help" => {
                util::say(QDIGEST_USAGE);
                return 0;
            }
            _ => rest.push(argv[i].clone()),
        }
        i += 1;
    }
    if rest.first().is_none_or(|q| q.trim().is_empty()) || (rest.len() > 1 && (root.is_some() || glob.is_some())) {
        eprintln!("{QDIGEST_USAGE}");
        return 2;
    }
    let question = rest.remove(0);
    let cwd = std::env::current_dir().unwrap_or_else(|_| "/".into());
    if rest.is_empty() {
        let root = match paths::check_path(root.unwrap_or("."), &cwd, paths::Kind::Dir) {
            Ok(real) => real,
            Err(e) => { eprintln!("qdigest: {e}"); return 2; }
        };
        return show_digest(digest::discover(&question, &root, glob, pattern.as_ref(), max_lines.clamp(1, 60)));
    }
    let mut files = Vec::new();
    for p in rest {
        if p == "-" {
            // Private directory $TMPDIR/qdigest (0700, not a symlink), file 0600 via create_new.
            let dir = match privdir::open_in(&privdir::tmp_root(), "qdigest", "set TMPDIR to a directory that only you can write, e.g. TMPDIR=$XDG_RUNTIME_DIR") {
                Ok(d) => d,
                Err(e) => {
                    eprintln!("qdigest: {e}");
                    return 2;
                }
            };
            let name = format!("stdin-{}-{}.txt", util::stamp(), std::process::id());
            let mut buf = Vec::new();
            let _ = std::io::Read::read_to_end(&mut std::io::stdin(), &mut buf);
            if let Err(e) = dir.create_new(&name).and_then(|mut f| std::io::Write::write_all(&mut f, &buf)) {
                eprintln!("qdigest: {}: {e}", dir.path.join(&name).display());
                return 2;
            }
            files.push(digest::FileRef { display: name.clone(), real: dir.path.join(&name) });
        } else {
            match paths::check_path(&p, &cwd, paths::Kind::File) {
                Ok(real) => files.push(digest::FileRef { display: p, real }),
                Err(e) => {
                    eprintln!("qdigest: {e}");
                    return 2;
                }
            }
        }
    }
    show_digest(digest::digest(&question, &files, max_lines.clamp(1, 60), pattern.as_ref()))
}

fn show_digest(outcome: Result<digest::Outcome, client::Error>) -> i32 {
    match outcome {
        Ok(o) => {
            util::say(&o.text);
            if o.stats.incomplete() { 3 } else { 0 }
        }
        Err(e) => {
            eprintln!("qdigest: {e}");
            exit_for(&e)
        }
    }
}

fn qlocate(argv: Vec<String>) -> i32 {
    let mut root = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_else(|_| ".".into());
    let mut steps = locate::MAX_STEPS;
    let mut rest = Vec::new();
    let mut i = 0;
    while i < argv.len() {
        match argv[i].as_str() {
            "--root" => {
                i += 1;
                let Some(r) = argv.get(i) else {
                    eprintln!("qlocate: --root needs a directory\n{QLOCATE_USAGE}");
                    return 2;
                };
                root = std::fs::canonicalize(r).map(|p| p.display().to_string()).unwrap_or_else(|_| r.clone());
            }
            "--steps" => {
                i += 1;
                let Some(n) = num_arg(argv.get(i)) else {
                    eprintln!("qlocate: --steps needs a number\n{QLOCATE_USAGE}");
                    return 2;
                };
                if !(2..=locate::MAX_STEPS).contains(&n) {
                    eprintln!("{QLOCATE_USAGE}");
                    return 2;
                }
                steps = n;
            }
            "-h" | "--help" => {
                util::say(QLOCATE_USAGE);
                return 0;
            }
            _ => rest.push(argv[i].clone()),
        }
        i += 1;
    }
    if rest.is_empty() {
        eprintln!("{QLOCATE_USAGE}");
        return 2;
    }
    // A root that cannot be read is treated like a qdigest path: exit code 2.
    if let Err(e) = paths::check_path(&root, Path::new("/"), paths::Kind::Dir) {
        eprintln!("qlocate: {e}");
        return 2;
    }
    let question = rest.remove(0);
    match locate::locate(&question, &root, &rest, steps) {
        Ok(o) => {
            util::say(&o.text);
            if o.stats.incomplete() { 3 } else { 0 }
        }
        Err(e) => {
            eprintln!("qlocate: {e}");
            exit_for(&e)
        }
    }
}

/// Arguments as strings; a non-UTF-8 argument gives Err with it (exit code 2) rather than
/// a std::env::args() panic.
fn utf8_args(args: impl Iterator<Item = std::ffi::OsString>) -> Result<Vec<String>, std::ffi::OsString> {
    args.map(|a| a.into_string()).collect()
}

fn main() {
    let mut raw = std::env::args_os();
    let prog = raw.next().map(std::path::PathBuf::from);
    let prog = prog.as_deref().and_then(Path::file_name).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    let mut args = match utf8_args(raw) {
        Ok(a) => a,
        Err(bad) => {
            eprintln!("{prog}: argument is not valid UTF-8: {}", bad.to_string_lossy());
            std::process::exit(2);
        }
    };
    let cmd = match prog.as_str() {
        "qrun" => "run".to_string(),
        "qdigest" => "digest".to_string(),
        "qlocate" => "locate".to_string(),
        "qwen-mcp" => "mcp".to_string(),
        _ if !args.is_empty() => args.remove(0),
        _ => String::new(),
    };
    let code = match cmd.as_str() {
        "run" => qrun::main(args),
        "digest" => qdigest(args),
        "locate" => qlocate(args),
        "mcp" => mcp::main(),
        _ => {
            eprintln!("agent-offload run|digest|locate|mcp ... (or symlinks qrun, qdigest, qlocate, qwen-mcp)");
            2
        }
    };
    std::process::exit(code);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn v(a: &[&str]) -> Vec<String> {
        a.iter().map(|s| s.to_string()).collect()
    }

    /// Non-numeric flag values give exit code 2, not a silent default;
    /// the check happens before touching files or the model server.
    #[test]
    fn bad_numbers_exit_2() {
        assert_eq!(qdigest(v(&["--lines", "1.5", "q", "/nonexistent-qt/f"])), 2);
        assert_eq!(qdigest(v(&["q", "/nonexistent-qt/f", "-n"])), 2);
        for n in ["ten", "1", "201"] {
            assert_eq!(qlocate(v(&["--steps", n, "q"])), 2);
        }
        assert_eq!(qlocate(v(&["q", "--steps"])), 2);
        assert_eq!(qlocate(v(&["q", "--root"])), 2);
    }

    #[test]
    fn invalid_prefilter_is_a_usage_error() {
        assert_eq!(qdigest(v(&["q", "-", "--prefilter"])), 2);
        assert_eq!(qdigest(v(&["--prefilter", "(", "q", "-"])), 2);
        assert_eq!(qdigest(v(&["--prefilter", "  ", "q", "-"])), 2);
    }

    /// A qlocate root that cannot be read gives exit code 2, like a qdigest path.
    #[test]
    fn qlocate_bad_root_exits_2() {
        assert_eq!(qlocate(v(&["--root", "/nonexistent-qt-root", "where is x"])), 2);
    }

    /// A non-UTF-8 argument does not crash the program.
    #[test]
    fn non_utf8_argument_is_an_error() {
        let ok = utf8_args(["a", "b"].into_iter().map(std::ffi::OsString::from));
        assert_eq!(ok, Ok(v(&["a", "b"])));
        let bad = std::ffi::OsString::from_vec(vec![b'x', 0xff]);
        assert_eq!(utf8_args([std::ffi::OsString::from("ls"), bad.clone()].into_iter()), Err(bad));
    }
}
