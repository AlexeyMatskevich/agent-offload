//! Which files may be read at all. The MCP server runs outside the agent's sandbox,
//! with the user's permissions, so it restricts reads itself:
//! - only allowed roots. Each root is opened once as a
//!   cap_std::fs::Dir (the only place with "ambient" authority), and a file
//!   is opened relative to its root: the kernel (openat2 RESOLVE_BENEATH on Linux)
//!   or cap_std, component by component (macOS), does not allow escaping the root
//!   via .. or via symlinks. A symlink into another
//!   allowed root (result -> /nix/store/...) works: the path is resolved first
//!   and then opened inside the root where it actually lives;
//! - the type is checked before opening and without following symlinks: FIFOs and devices
//!   are never opened;
//! - after opening, the descriptor's path (/proc/self/fd, F_GETPATH on macOS) is checked again:
//!   the open guarantees "inside the root" but not "the same file" - a symlink inside
//!   the root could be swapped for .git/config between the check and the open;
//! - no keys, secrets, agent configs or .git;
//! - token-like values are masked before the model sees the text.

use crate::names::{LOG_DIRS, STDIN_DIRS, setting_from};
use cap_fs_ext::{DirExt, FollowSymlinks, OpenOptionsFollowExt};
use cap_std::fs::{Dir, MetadataExt as CapMetadataExt, OpenOptions, OpenOptionsExt as CapOpenOptionsExt};
use regex::Regex;
use rustix::fs::OFlags;
use std::fs::File;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

/// NONBLOCK in case of a race: a FIFO will not hang the server.
const OPEN_FLAGS: i32 = OFlags::NONBLOCK.union(OFlags::NOCTTY).bits() as i32;

/// /tmp without symlinks: /private/tmp on macOS.
static TMP: LazyLock<PathBuf> = LazyLock::new(|| canon(Path::new("/tmp")));

pub fn uid() -> u32 {
    rustix::process::geteuid().as_raw()
}

/// Allowed roots and a note about them (why the launch directory was not used).
struct RootsConfig {
    paths: Vec<PathBuf>,
    note: Option<String>,
}

/// Canonical path; for a directory that does not exist yet (run-summary creates it later),
/// the canonical parent plus the name.
fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| match (p.parent(), p.file_name()) {
        (Some(d), Some(n)) => std::fs::canonicalize(d).map(|d| d.join(n)).unwrap_or_else(|_| p.to_path_buf()),
        _ => p.to_path_buf(),
    })
}

/// Why the launch directory is not suitable as a root (None means it is): /, $HOME and
/// directories above it (keys and settings live there), shared directories like /tmp (with the
/// sticky bit or writable by everyone) and directories above the temporary ones (`tmps`):
/// they hold other users' and service directories that the sandbox hides.
fn cwd_refusal(cwd: &Path, home: &Path, tmps: &[&Path]) -> Option<&'static str> {
    if cwd == Path::new("/") {
        return Some("it is /");
    }
    if home.starts_with(cwd) {
        return Some("it is $HOME or contains it");
    }
    if std::fs::metadata(cwd).is_ok_and(|m| m.mode() & 0o1002 != 0) {
        return Some("it is a shared directory such as /tmp (sticky or writable by everyone)");
    }
    if tmps.iter().any(|t| t.starts_with(cwd) && *t != cwd) {
        return Some("it contains the temporary directory");
    }
    None
}

/// Roots:
/// - OFFLOAD_ROOTS (separated by ":") replaces the default roots entirely;
/// - by default, the directory the process was started in (Claude Code and Codex
///   start the MCP server in the project directory), unless cwd_refusal rejects it
///   (and never without HOME: there is no telling whether it is the home directory); plus
///   /tmp/claude-<uid> if it exists and is ours (run-summary writes there in the Claude
///   Code sandbox: it is the sandbox's TMPDIR), and /tmp/run-summary (run-summary without TMPDIR).
///   /tmp as a whole is not opened: it holds other users' and service directories that the sandbox hides;
/// - always, the private directories of run-summary and ask-files ($RUN_SUMMARY_DIR or
///   $TMPDIR/run-summary, $TMPDIR/ask-files), otherwise run-summary could not read its own log.
///   Default directories are also allowed under their old names;
/// - OFFLOAD_ROOTS_EXTRA (separated by ":") is added to either variant.
///
/// `env` reads environment variables (replaced in tests).
fn roots_from(env: &dyn Fn(&str) -> Option<String>, cwd: std::io::Result<PathBuf>, tmp: &Path) -> RootsConfig {
    let var = |k: &str| setting_from(k, env).filter(|v| !v.trim().is_empty());
    let list = |raw: String| raw.split(':').filter(|s| !s.is_empty()).map(|p| canon(Path::new(p))).collect::<Vec<_>>();
    let mut paths: Vec<PathBuf> = Vec::new();
    let mut note = None;
    match var("OFFLOAD_ROOTS") {
        Some(raw) => paths.extend(list(raw)),
        None => {
            let home = var("HOME").map(|h| canon(Path::new(&h)));
            let claude_tmp = TMP.join(format!("claude-{}", uid()));
            let how = "set OFFLOAD_ROOTS to your project directories";
            match (cwd.map(|d| canon(&d)), home) {
                (Err(e), _) => note = Some(format!("no working directory ({e}); {how}")),
                // Without HOME there is no telling whether this is the home directory: do not open it.
                (Ok(cwd), None) => {
                    note = Some(format!("the working directory {} is not used as a root because HOME is not set; {how}", cwd.display()))
                }
                (Ok(cwd), Some(home)) => match cwd_refusal(&cwd, &home, &[&claude_tmp, &canon(tmp)]) {
                    None => paths.push(cwd),
                    Some(why) => note = Some(format!("the working directory {} is not used as a root ({why}); {how}", cwd.display())),
                },
            }
            if std::fs::symlink_metadata(&claude_tmp).is_ok_and(|m| m.is_dir() && m.uid() == uid()) {
                paths.push(claude_tmp);
            }
            paths.extend(LOG_DIRS.map(|d| canon(&TMP.join(d))));
        }
    }
    match var("RUN_SUMMARY_DIR") {
        Some(dir) => paths.push(canon(Path::new(&dir))),
        None => paths.extend(LOG_DIRS.map(|d| canon(&tmp.join(d)))),
    }
    paths.extend(STDIN_DIRS.map(|d| canon(&tmp.join(d))));
    if let Some(extra) = var("OFFLOAD_ROOTS_EXTRA") {
        paths.extend(list(extra));
    }
    let mut seen = std::collections::HashSet::new();
    paths.retain(|p| seen.insert(p.clone()));
    // A directory inside another root is already allowed: it is redundant in the list.
    let all = paths.clone();
    paths.retain(|p| !all.iter().any(|q| q != p && p.starts_with(q)));
    RootsConfig { paths, note }
}

static ROOTS_CONFIG: LazyLock<RootsConfig> =
    LazyLock::new(|| roots_from(&|k| std::env::var(k).ok(), std::env::current_dir(), &crate::privdir::tmp_root()));

/// Allowed roots (see roots_config).
pub static ROOTS: LazyLock<Vec<PathBuf>> = LazyLock::new(|| ROOTS_CONFIG.paths.clone());

/// Note for the agent and the user if the launch directory did not become a root.
pub fn roots_note() -> Option<&'static str> {
    ROOTS_CONFIG.note.as_deref()
}

/// A match on any path segment (directory or file name) denies reading.
/// .credentials.json and .device-keys.json are the Claude Code login, auth.json is Codex's,
/// bash-edit-diff is the Claude Code sandbox service directory in /tmp/claude-<uid>.
const DENY_SEGMENTS: &[&str] = &[
    ".ssh", ".gnupg", ".aws", ".azure", ".okta", ".password-store", ".vault-token", ".docker", ".kube",
    "secrets", ".secrets", "keyrings", ".git-credentials", ".netrc", ".pgpass", ".npmrc", ".pypirc",
    ".credentials.json", ".device-keys.json", "auth.json", "credentials.json", "credentials", "kubeconfig",
    ".git", ".envrc", ".dev.vars", ".htpasswd", ".mcp.json", "bash-edit-diff",
];

static DENY_NAME: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    [
        r"(?i)^\.env($|\.)|\.env$",                                   // .env, .env.local, prod.env
        r"(?i)^id_(rsa|dsa|ecdsa|ed25519)(_[\w-]+)?$",                // ssh private keys
        r"(?i)\.(pem|key|p12|pfx|jks|keystore|kdbx|age|gpg|asc|sec|tfvars)$",
        r"(?i)\.tfstate(\.backup)?$|^wg[\w-]*\.conf$|^secret-key",
        // github_token, secrets.yaml, api-key.txt; but not tokens.ts or tokenizer.py
        r"(?i)^(.*[._-])?(secrets?|tokens?|passwords?|passwd|credentials?|api[-_]?keys?)(\.(txt|json|ya?ml|toml|env|conf|cfg|ini))?$",
    ]
    .iter()
    .map(|r| Regex::new(r).unwrap())
    .collect()
});
static ALLOW_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^\.env\.(example|sample|template)$|\.pub$").unwrap());

/// Allowed roots with lazily opened directory descriptors.
pub struct Roots {
    paths: Vec<PathBuf>,
    dirs: Vec<Mutex<Option<RootDir>>>,
}

struct RootDir {
    dir: Arc<Dir>,
    dev: u64,
    ino: u64,
}

static ALLOWED: LazyLock<Roots> = LazyLock::new(|| Roots::new(ROOTS.clone()));

/// An empty relative path is the root itself.
fn dot(rel: &Path) -> &Path {
    if rel.as_os_str().is_empty() { Path::new(".") } else { rel }
}

/// Denials based on the path itself, without touching the filesystem.
fn deny_name(real: &Path) -> Option<String> {
    let segs: Vec<String> = real
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    // Case-insensitive: on a case-insensitive FS (exfat, vfat, ZFS
    // casesensitivity=insensitive) ".GIT/config" is .git/config, and canonicalize
    // does not fix the case.
    for (i, s) in segs.iter().enumerate() {
        let s = s.to_ascii_lowercase();
        if DENY_SEGMENTS.contains(&s.as_str()) {
            return Some(format!("path contains \"{s}\""));
        }
        // /tmp/cc-daemon-<uid>: Claude Code service directory, hidden by the sandbox.
        if s.starts_with("cc-daemon-") {
            return Some("path contains a Claude Code daemon directory".into());
        }
        // agent settings inside projects: .claude/settings*.json, .codex/config.toml
        if (s == ".claude" || s == ".codex")
            && segs.get(i + 1).map(|n| n.to_ascii_lowercase()).is_some_and(|n| n.starts_with("settings") || n.starts_with("config"))
        {
            return Some(format!("agent settings ({s})"));
        }
    }
    let name = segs.last().map(String::as_str).unwrap_or("");
    if ALLOW_NAME.is_match(name) {
        return None;
    }
    if DENY_NAME.iter().any(|re| re.is_match(name)) {
        return Some("file name looks like a secret".into());
    }
    None
}

const TMP_FOREIGN: &str = "file in /tmp is owned by another user";
const TMP_HARDLINK: &str = "file in /tmp has other hard links";

/// Restrictions for files in /tmp. /tmp is on the same FS as what the sandbox
/// hides (/tmp/claude-<uid>/bash-edit-diff, /tmp/cc-daemon-<uid>), and a hard
/// link cannot be told apart from the original file by path: a regular file with nlink > 1 in /tmp
/// is not read. Outside /tmp hard links are common (pnpm, /nix/store optimisation).
fn tmp_reject(real: &Path, uid_of: u32, is_file: bool, nlink: u64) -> Option<&'static str> {
    if !real.starts_with(&*TMP) {
        None
    } else if uid_of != uid() {
        Some(TMP_FOREIGN)
    } else if is_file && nlink > 1 {
        Some(TMP_HARDLINK)
    } else {
        None
    }
}

impl Roots {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        let dirs = paths.iter().map(|_| Mutex::new(None)).collect();
        Roots { paths, dirs }
    }

    fn outside(&self) -> String {
        let roots: Vec<_> = self.paths.iter().map(|r| r.display().to_string()).collect();
        format!("outside the allowed roots ({}); the user can add directories with OFFLOAD_ROOTS or OFFLOAD_ROOTS_EXTRA", roots.join(", "))
    }

    /// The root containing the resolved path (the deepest matching one),
    /// and the path relative to it.
    fn root_of<'a>(&self, real: &'a Path) -> Option<(usize, &'a Path)> {
        self.paths
            .iter()
            .enumerate()
            .filter_map(|(i, r)| real.strip_prefix(r).ok().map(|rel| (i, rel)))
            .min_by_key(|(_, rel)| rel.components().count())
    }

    /// Root descriptor. Opened once; if the directory at this path was
    /// recreated (/tmp gets cleaned), it is opened again. The root itself must not
    /// be a symlink: in /tmp another user could plant one.
    fn dir(&self, i: usize) -> Result<Arc<Dir>, String> {
        let path = &self.paths[i];
        let err = |why: String| format!("allowed root {} is not usable: {why}", path.display());
        let now = std::fs::symlink_metadata(path).map(|m| (m.dev(), m.ino())).map_err(|e| err(e.to_string()))?;
        let mut slot = self.dirs[i].lock().unwrap();
        if let Some(r) = slot.as_ref().filter(|r| (r.dev, r.ino) == now) {
            return Ok(r.dir.clone());
        }
        if std::fs::canonicalize(path).map_err(|e| err(e.to_string()))? != *path {
            return Err(err("it is a symlink or not a canonical path".into()));
        }
        // The only place where reading uses the process's full ambient authority.
        let dir = Dir::open_ambient_dir(path, cap_std::ambient_authority()).map_err(|e| err(e.to_string()))?;
        let md = dir.dir_metadata().map_err(|e| err(e.to_string()))?;
        if (md.dev(), md.ino()) != now {
            return Err(err("it changed while being opened".into()));
        }
        let dir = Arc::new(dir);
        *slot = Some(RootDir { dir: dir.clone(), dev: now.0, ino: now.1 });
        Ok(dir)
    }

    /// Open, then check what was actually opened.
    pub fn open_checked(&self, p: &str, base: &Path, kind: Kind) -> Result<(File, PathBuf), String> {
        let abs = base.join(p);
        let nope = || format!("no such path or no access: {}", abs.display());
        let denied = |why: String| format!("read denied: {} - {why}", abs.display());
        // Symlinks are resolved only to pick the root and check the names;
        // the kernel does the opening, inside that root, via a symlink-free path.
        let real = std::fs::canonicalize(&abs).map_err(|_| nope())?;
        let Some((i, rel)) = self.root_of(&real) else {
            return Err(denied(self.outside()));
        };
        if let Some(why) = deny_name(&real) {
            return Err(denied(why));
        }
        let root = self.dir(i)?;
        let rel = dot(rel);
        // Type is checked before opening and without following symlinks: FIFOs, sockets and devices
        // are never opened. A symlink here means it was swapped after canonicalize.
        let md = root.symlink_metadata(rel).map_err(|_| nope())?;
        let wrong_kind = |is_file: bool, is_dir: bool| match kind {
            Kind::File if !is_file => Some(format!("not a regular file: {}", abs.display())),
            Kind::Dir if !is_dir => Some(format!("not a directory: {}", abs.display())),
            Kind::Any if !is_file && !is_dir => Some(format!("neither a file nor a directory: {}", abs.display())),
            _ => None,
        };
        if md.file_type().is_symlink() {
            return Err(nope());
        }
        if let Some(e) = wrong_kind(md.is_file(), md.is_dir()) {
            return Err(e);
        }
        let opened = if md.is_dir() {
            if rel == Path::new(".") { root.try_clone() } else { root.open_dir_nofollow(rel) }.map(Dir::into_std_file)
        } else {
            root.open_with(rel, OpenOptions::new().read(true).follow(FollowSymlinks::No).custom_flags(OPEN_FLAGS))
                .map(cap_std::fs::File::into_std)
        };
        let f = opened.map_err(|_| nope())?;
        // Defence in depth: check what was actually opened.
        let real = fd_path(&f)?;
        if let Some(why) = self.root_of(&real).map_or_else(|| Some(self.outside()), |_| deny_name(&real)) {
            return Err(denied(why));
        }
        let md = f.metadata().map_err(|e| e.to_string())?;
        if let Some(why) = tmp_reject(&real, md.uid(), md.is_file(), md.nlink()) {
            return Err(denied(why.into()));
        }
        match wrong_kind(md.is_file(), md.is_dir()) {
            Some(e) => Err(e),
            None => Ok((f, real)),
        }
    }

    /// Path from rg output (relative to base) -> real path, if it is a regular
    /// file inside the roots and not denied. Type and owner are taken via the root's Dir,
    /// without following symlinks; the file itself is not opened.
    pub fn found_file(&self, p: &str, base: &Path) -> Option<PathBuf> {
        let real = std::fs::canonicalize(base.join(p)).ok()?;
        let (i, rel) = self.root_of(&real)?;
        if deny_name(&real).is_some() {
            return None;
        }
        let md = self.dir(i).ok()?.symlink_metadata(dot(rel)).ok()?;
        if !md.is_file() || tmp_reject(&real, md.uid(), true, md.nlink()).is_some() {
            return None;
        }
        Some(real)
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum Kind {
    File,
    Dir,
    Any,
}

/// Real path of an open descriptor.
#[cfg(target_vendor = "apple")]
fn fd_path(f: &File) -> Result<PathBuf, String> {
    use std::os::unix::ffi::OsStringExt;
    let path = rustix::fs::getpath(f).map_err(|e| e.to_string())?;
    Ok(std::ffi::OsString::from_vec(path.into_bytes()).into())
}

/// Real path of an open descriptor.
#[cfg(not(target_vendor = "apple"))]
fn fd_path(f: &File) -> Result<PathBuf, String> {
    use std::os::unix::io::AsRawFd;
    std::fs::read_link(format!("/proc/self/fd/{}", f.as_raw_fd())).map_err(|e| e.to_string())
}

/// Open a file or directory inside the allowed roots and check what was actually opened.
pub fn open_checked(p: &str, base: &Path, kind: Kind) -> Result<(File, PathBuf), String> {
    ALLOWED.open_checked(p, base, kind)
}

/// A regular file from rg output inside the allowed roots (see Roots::found_file).
pub fn found_file(p: &str, base: &Path) -> Option<PathBuf> {
    ALLOWED.found_file(p, base)
}

/// Check without keeping the descriptor (for messages and resolving paths in replies).
pub fn check_path(p: &str, base: &Path, kind: Kind) -> Result<PathBuf, String> {
    open_checked(p, base, kind).map(|(_, real)| real)
}

const MAX_SKIP: u64 = 8 << 30;

/// File text: at most limit bytes from the end, and the first retained line number.
/// The third value counts raw bytes omitted from the start, including any
/// discarded partial line. A single very long line can start at line 1
/// even when several megabytes of its prefix are missing.
pub fn read_text_with_coverage(mut f: File, limit: u64) -> Result<(String, usize, u64), String> {
    let size = f.metadata().map(|m| m.len()).unwrap_or(0);
    let mut first_line = 1;
    let skip = size.saturating_sub(limit);
    let mut mid_line = false;
    if skip > 0 {
        // count newlines in the skipped part so that line numbers stay correct
        // The skipped part is read in full (to count lines), so its size
        // is limited, and a NUL in it signals a binary or sparse file
        // (truncate -s 1T): otherwise reading the "hole" would take minutes.
        if skip > MAX_SKIP {
            return Err(format!("file too large ({} GiB): its line numbers cannot be counted", size >> 30));
        }
        let mut buf = vec![0u8; 1 << 20];
        let mut left = skip;
        while left > 0 {
            let want = left.min(buf.len() as u64) as usize;
            let n = f.read(&mut buf[..want]).map_err(|e| e.to_string())?;
            if n == 0 {
                return Err("file shortened while counting skipped lines".into());
            }
            if buf[..n].contains(&0) {
                return Err("binary file, not read".into());
            }
            first_line += buf[..n].iter().filter(|&&b| b == b'\n').count();
            mid_line = buf[n - 1] != b'\n';
            left -= n as u64;
        }
    }
    let mut bytes = Vec::new();
    f.take(limit).read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes[..bytes.len().min(8192)].contains(&0) {
        return Err("binary file, not read".into());
    }
    // Prefer complete lines when possible. Keep the suffix if the entire
    // window belongs to one large line, with or without a trailing newline.
    let mut start = 0;
    if mid_line && let Some(i) = bytes.iter().position(|&b| b == b'\n') && i + 1 < bytes.len() {
        start = i + 1;
        first_line += 1;
    }
    let mut text = String::from_utf8_lossy(&bytes[start..]).into_owned();
    if skip > 0 {
        // The matching BEGIN may have fallen outside the retained tail.
        static BOUNDARY: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(r"-----(BEGIN|END) [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----").unwrap()
        });
        if let Some(m) = BOUNDARY.find(&text) && m.as_str().starts_with("-----END") {
            let lines = text[..m.end()].matches('\n').count();
            text.replace_range(..m.end(), &format!("<redacted:private-key>{}", "\n".repeat(lines)));
        }
    }
    Ok((text, first_line, skip + start as u64))
}

/// Exclusion globs for rg go AFTER the model's glob (in rg the last one wins);
/// the final filter is found_file on every path found.
pub const RG_EXCLUDES: &[&str] = &[
    "!**/.git/**", "!**/node_modules/.cache/**", "!**/.ssh/**", "!**/.gnupg/**", "!**/secrets/**",
    "!**/.secrets/**", "!**/.env", "!**/.env.*", "!**/*.env", "!**/.envrc", "!**/*.pem", "!**/*.key",
    "!**/id_rsa*", "!**/id_ed25519*", "!**/id_ecdsa*", "!**/auth.json", "!**/.credentials.json",
    "!**/.mcp.json", "!**/.claude/settings*", "!**/*.tfstate*", "!**/*.tfvars",
];

/// Private key block up to END (or to the end of the text if END was cut off).
static PEM_KEY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----(?s:.*?)(-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----|\z)").unwrap());

static SECRETS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    [
        (r"\b(gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,})", "<redacted:github-token>"),
        (r"\bsk-(ant-)?[A-Za-z0-9_-]{20,}", "<redacted:api-key>"),
        (r"\bAKIA[0-9A-Z]{16}\b", "<redacted:aws-key>"),
        (r"\bxox[abprs]-[A-Za-z0-9-]{10,}", "<redacted:slack-token>"),
        (r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----", "<redacted:private-key>"),
        (r"(?i)(://[^/\s:@]+):[^@\s/]+@", "$1:<redacted>@"),
        (
            // The name may have a prefix joined by _ or -: GITHUB_TOKEN, DB_PASSWORD,
            // AWS_SECRET_ACCESS_KEY, client-secret (\b before TOKEN in API_TOKEN does not match).
            r#"(?i)\b((?:[a-z0-9]+[_-])*(?:api[_-]?key|access[_-]?key|secret[_-]?key|access[_-]?token|auth[_-]?token|token|secret|password|passwd|private[_-]?key)["']?\s*[:=]\s*["']?)[^\s"',;]{8,}"#,
            "$1<redacted>",
        ),
    ]
    .iter()
    .map(|(r, t)| (Regex::new(r).unwrap(), *t))
    .collect()
});

/// Token- and password-like values are replaced with a label. Applied to everything
/// sent to the model and to the text that quotes are checked against.
pub fn mask_secrets(s: &str) -> String {
    // The whole private key, not just the BEGIN line: a file with a key may
    // have a harmless name (deploy_key, a hard link in the project). Newlines
    // are kept so that line numbers do not shift.
    let mut out = if PEM_KEY.is_match(s) {
        PEM_KEY
            .replace_all(s, |c: &regex::Captures| {
                let n = c[0].matches('\n').count();
                format!("<redacted:private-key>{}", "\n<redacted>".repeat(n))
            })
            .into_owned()
    } else {
        s.to_string()
    };
    for (re, to) in SECRETS.iter() {
        if re.is_match(&out) {
            out = re.replace_all(&out, *to).into_owned();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    fn denied_name(n: &str) -> bool {
        !ALLOW_NAME.is_match(n) && DENY_NAME.iter().any(|r| r.is_match(n))
    }
    #[test]
    fn names() {
        for n in [".env", ".env.local", "prod.env", "id_ed25519", "cert.pem", "api_token.txt", "github_token", "secrets.yaml", "password.yaml", "wg0.conf", "wg.conf", "wg-home.conf", "x.tfstate", "secret-key"] {
            assert!(denied_name(n), "{n} must be denied");
        }
        for n in [".env.example", "id_ed25519.pub", "tokens.ts", "tokenizer.py", "notes.md", "package.nix", "environment.ts"] {
            assert!(!denied_name(n), "{n} must be allowed");
        }
    }
    #[test]
    fn masking() {
        let m = mask_secrets(r#""api-key" = "Xx9!@fake*Q@Value26#zz00Abc"; url = https://user:ghp_abcdefghijklmnopqrstuvwx@github.com"#);
        assert!(!m.contains("Xx9!@fak"), "{m}");
        assert!(!m.contains("ghp_abc"), "{m}");
        assert_eq!(mask_secrets("let tokens = parse(input);"), "let tokens = parse(input);");
        for (line, secret) in [
            (r#"API_TOKEN = "Xx9fakevalue1234567890abcd""#, "Xx9fakeval"),
            ("export GITHUB_TOKEN=Yy8fakevalue0987654321", "Yy8fakeval"),
            ("POSTGRES_PASSWORD: Zz7fakevalue5555", "Zz7fakeval"),
            ("AWS_SECRET_ACCESS_KEY=Ww6fakevalue4444abcd", "Ww6fakeval"),
            ("client-secret: Vv5fakevalue3333", "Vv5fakeval"),
        ] {
            let m = mask_secrets(line);
            assert!(!m.contains(secret), "{line} -> {m}");
            assert!(m.contains("<redacted>"), "{line} -> {m}");
        }
    }

    /// Two roots in a temporary directory and a file outside both.
    struct Fixture {
        base: PathBuf,
        a: PathBuf,
        b: PathBuf,
        roots: Roots,
    }

    fn fixture(tag: &str) -> Fixture {
        let base = std::env::temp_dir().join(format!("qt-roots-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("a/.git")).unwrap();
        std::fs::create_dir_all(base.join("b/share/doc")).unwrap();
        let base = std::fs::canonicalize(&base).unwrap();
        std::fs::write(base.join("outside.txt"), "outside secret\n").unwrap();
        std::fs::write(base.join("a/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(base.join("a/.git/config"), "url = x\n").unwrap();
        std::fs::write(base.join("b/share/doc/README"), "docs in another root\n").unwrap();
        let (a, b) = (base.join("a"), base.join("b"));
        Fixture { roots: Roots::new(vec![a.clone(), b.clone()]), base, a, b }
    }

    #[test]
    fn escape_via_dotdot_is_refused() {
        let fx = fixture("dotdot");
        let e = fx.roots.open_checked("../outside.txt", &fx.a, Kind::File).err().unwrap();
        assert!(e.starts_with("read denied") && e.contains("outside the allowed roots"), "{e}");
        let e = fx.roots.open_checked("sub/../../outside.txt", &fx.a, Kind::Any).err().unwrap();
        assert!(e.contains("no such path") || e.contains("outside the allowed roots"), "{e}");
        // One level down: the root descriptor itself does not let anything escape it (RESOLVE_BENEATH).
        let root = fx.roots.dir(0).unwrap();
        assert!(root.open("../outside.txt").is_err());
        assert!(root.open(fx.base.join("outside.txt")).is_err(), "absolute paths must not resolve");
        assert!(root.open("main.rs").is_ok());
        std::fs::remove_dir_all(&fx.base).ok();
    }

    #[test]
    fn escape_via_symlink_is_refused() {
        let fx = fixture("symlink");
        std::os::unix::fs::symlink(fx.base.join("outside.txt"), fx.a.join("abs-link")).unwrap();
        std::os::unix::fs::symlink("../outside.txt", fx.a.join("rel-link")).unwrap();
        std::os::unix::fs::symlink("/etc", fx.a.join("etc-dir")).unwrap();
        for p in ["abs-link", "rel-link", "etc-dir/passwd"] {
            let e = fx.roots.open_checked(p, &fx.a, Kind::File).err().unwrap();
            assert!(e.contains("outside the allowed roots"), "{p}: {e}");
            assert!(fx.roots.found_file(p, &fx.a).is_none(), "{p}");
        }
        assert!(fx.roots.open_checked("etc-dir", &fx.a, Kind::Dir).is_err());
        // The kernel does not follow a symlink outward either, even if the path check let it through.
        let root = fx.roots.dir(0).unwrap();
        for p in ["abs-link", "rel-link", "etc-dir/passwd"] {
            assert!(root.open(p).is_err(), "{p}");
        }
        // A symlink inside the root to a denied name: the real path is checked.
        std::os::unix::fs::symlink(".git/config", fx.a.join("innocent.txt")).unwrap();
        let e = fx.roots.open_checked("innocent.txt", &fx.a, Kind::File).err().unwrap();
        assert!(e.contains("path contains \".git\""), "{e}");
        std::fs::remove_dir_all(&fx.base).ok();
    }

    #[test]
    fn symlink_into_another_root_is_allowed() {
        let fx = fixture("cross");
        std::os::unix::fs::symlink(fx.b.join("share"), fx.a.join("result")).unwrap();
        let (f, real) = fx.roots.open_checked("result/doc/README", &fx.a, Kind::File).unwrap();
        assert_eq!(real, fx.b.join("share/doc/README"));
        assert_eq!(read_text_with_coverage(f, 1 << 20).unwrap().0, "docs in another root\n");
        let (_, real) = fx.roots.open_checked("result", &fx.a, Kind::Dir).unwrap();
        assert_eq!(real, fx.b.join("share"));
        assert_eq!(fx.roots.found_file("result/doc/README", &fx.a), Some(fx.b.join("share/doc/README")));
        // the root itself
        let (_, real) = fx.roots.open_checked(".", &fx.a, Kind::Dir).unwrap();
        assert_eq!(real, fx.a);
        assert!(fx.roots.open_checked("main.rs", &fx.a, Kind::Dir).err().unwrap().starts_with("not a directory"));
        assert!(fx.roots.open_checked(".", &fx.a, Kind::File).err().unwrap().starts_with("not a regular file"));
        std::fs::remove_dir_all(&fx.base).ok();
    }

    #[test]
    fn fifo_does_not_block() {
        let fx = fixture("fifo");
        let fifo = fx.a.join("pipe");
        match std::process::Command::new("mkfifo").arg(&fifo).status() {
            Ok(s) if s.success() => {}
            _ => {
                eprintln!("mkfifo is not available, test skipped");
                return;
            }
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (roots, a) = (fx.roots, fx.a.clone());
        std::thread::spawn(move || {
            let r = (
                roots.open_checked("pipe", &a, Kind::File).err(),
                roots.open_checked("pipe", &a, Kind::Any).err(),
                roots.found_file("pipe", &a),
            );
            let _ = tx.send(r);
        });
        let (file, any, found) = rx.recv_timeout(std::time::Duration::from_secs(5)).expect("opening a FIFO blocked");
        assert!(file.unwrap().starts_with("not a regular file"));
        assert!(any.unwrap().starts_with("neither a file nor a directory"));
        assert!(found.is_none());
        std::fs::remove_dir_all(&fx.base).ok();
    }

    /// Case does not bypass denials (case-insensitive filesystems).
    #[test]
    fn deny_ignores_case() {
        for p in ["/r/.GIT/config", "/r/.Ssh/x", "/r/Secrets/a.txt", "/r/.ENVRC", "/r/.Claude/Settings.local.json", "/r/x/.ENV.Local"] {
            assert!(deny_name(Path::new(p)).is_some(), "{p} must be denied");
        }
        assert!(deny_name(Path::new("/r/.github/workflows/ci.yml")).is_none());
        assert!(deny_name(Path::new("/r/.claude/agents/a.md")).is_none());
        // Claude Code service directory in /tmp
        assert!(deny_name(Path::new("/tmp/cc-daemon-1000/state.json")).is_some());
        assert!(deny_name(Path::new("/tmp/CC-Daemon-1000/x")).is_some());
    }

    /// A hard link in /tmp to a file outside the root or to a denied name is not read.
    #[test]
    fn hardlink_in_tmp_is_refused() {
        let fx = fixture("hardlink");
        if !fx.a.starts_with(&*TMP) {
            eprintln!("temp dir is not under /tmp, test skipped");
            return;
        }
        std::fs::hard_link(fx.base.join("outside.txt"), fx.a.join("notes.txt")).unwrap();
        std::fs::hard_link(fx.a.join(".git/config"), fx.a.join("cfg.txt")).unwrap();
        for p in ["notes.txt", "cfg.txt"] {
            let e = fx.roots.open_checked(p, &fx.a, Kind::File).err().unwrap();
            assert!(e.contains("other hard links"), "{p}: {e}");
            assert!(fx.roots.found_file(p, &fx.a).is_none(), "{p}");
        }
        // a regular file with a single link is readable
        assert!(fx.roots.open_checked("main.rs", &fx.a, Kind::File).is_ok());
        std::fs::remove_dir_all(&fx.base).ok();
    }

    #[test]
    fn tail_coverage_preserves_line_boundaries_and_counts_skipped_bytes() {
        let fx = fixture("tail-coverage");
        let read = |body: &str, limit| {
            std::fs::write(fx.a.join("tail.log"), body).unwrap();
            let (f, _) = fx.roots.open_checked("tail.log", &fx.a, Kind::File).unwrap();
            read_text_with_coverage(f, limit).unwrap()
        };
        assert_eq!(read("one\ntwo\n", 8), ("one\ntwo\n".into(), 1, 0));
        assert_eq!(read("one\ntwo\n", 4), ("two\n".into(), 2, 4));
        assert_eq!(read("one\ntwo\n", 6), ("two\n".into(), 2, 4));
        assert_eq!(read("one\ntwo\nlast", 5), ("last".into(), 3, 8));
        // A split Cyrillic character in the discarded fragment must not change byte counts.
        assert_eq!(read("я\nend", 5), ("end".into(), 2, 3));
        assert_eq!(read("1234567890", 4), ("7890".into(), 1, 6));
        assert_eq!(read("1234567890\n", 5), ("7890\n".into(), 1, 6));
        assert_eq!(read("one\n1234567890", 4), ("7890".into(), 2, 10));
        let tail = "sensitive\n-----END PRIVATE KEY-----\nvisible\n";
        let (text, first, _) = read(&format!("-----BEGIN PRIVATE KEY-----\n{tail}"), tail.len() as u64);
        assert_eq!(first, 2);
        assert_eq!(text, "<redacted:private-key>\n\nvisible\n");
        std::fs::remove_dir_all(&fx.base).ok();
    }

    /// Sparse file: the "hole" is not read for minutes just to count lines.
    #[test]
    fn sparse_file_is_rejected_fast() {
        let fx = fixture("sparse");
        let p = fx.a.join("big.log");
        let f = std::fs::File::create(&p).unwrap();
        f.set_len(64 << 30).unwrap();
        drop(f);
        std::fs::OpenOptions::new().append(true).open(&p).and_then(|mut f| std::io::Write::write_all(&mut f, b"tail\n")).unwrap();
        let (f, _) = fx.roots.open_checked("big.log", &fx.a, Kind::File).unwrap();
        let started = std::time::Instant::now();
        let e = read_text_with_coverage(f, 1 << 20).err().unwrap();
        assert!(e.contains("binary") || e.contains("too large"), "{e}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
        std::fs::remove_dir_all(&fx.base).ok();
    }

    /// A private key block is hidden entirely, the line count stays the same.
    #[test]
    fn private_key_body_is_masked() {
        let t = "a\n-----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\nQ2VydGlmaWNhdGU=\n-----END RSA PRIVATE KEY-----\nb\n";
        let m = mask_secrets(t);
        assert!(!m.contains("MIIEow") && !m.contains("Q2Vyd"), "{m}");
        assert_eq!(m.lines().count(), t.lines().count());
        assert!(m.starts_with("a\n") && m.ends_with("\nb\n"), "{m}");
        // END cut off (log tail): hidden up to the end of the text
        assert!(!mask_secrets("-----BEGIN OPENSSH PRIVATE KEY-----\nb3BlbnNzaC1r\n").contains("b3Bl"));
        // PGP ASCII armor: "PRIVATE KEY BLOCK"
        let pgp = "x\n-----BEGIN PGP PRIVATE KEY BLOCK-----\n\nlQOYBGVfakeSECRETdata\n=AbCd\n-----END PGP PRIVATE KEY BLOCK-----\ny\n";
        let m = mask_secrets(pgp);
        assert!(!m.contains("fakeSECRET") && !m.contains("=AbCd"), "{m}");
        assert_eq!(m.lines().count(), pgp.lines().count());
        assert!(m.starts_with("x\n") && m.ends_with("\ny\n"), "{m}");
        assert!(!mask_secrets("-----BEGIN PGP PRIVATE KEY BLOCK-----\nlQOYBGVfakeSECRET\n").contains("fakeSECRET"));
    }

    /// Default roots: the launch directory (except /, $HOME and directories above it),
    /// the commands' own directories always, OFFLOAD_ROOTS replaces, _EXTRA adds.
    #[test]
    fn default_roots() {
        let base = std::env::temp_dir().join(format!("qt-defroots-{}", std::process::id()));
        let (home, proj, tmp, extra) = (base.join("home"), base.join("home/proj"), base.join("tmp"), base.join("extra"));
        for d in [&proj, &tmp, &extra] {
            std::fs::create_dir_all(d).unwrap();
        }
        let (home, proj, tmp, extra) = (canon(&home), canon(&proj), canon(&tmp), canon(&extra));
        let env_of = |pairs: Vec<(&'static str, String)>| move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
        let h = home.display().to_string();

        let c = roots_from(&env_of(vec![("HOME", h.clone())]), Ok(proj.clone()), &tmp);
        assert!(c.note.is_none());
        let covered = |p: PathBuf| c.paths.iter().any(|r| p.starts_with(r));
        // the launch directory is a root (or lies inside another root: the test TMPDIR may be inside /tmp/claude-<uid>)
        assert!(c.paths.contains(&proj) || covered(proj.clone()), "{:?}", c.paths);
        assert!(LOG_DIRS.iter().chain(&STDIN_DIRS).all(|d| covered(tmp.join(d))), "{:?}", c.paths);
        assert!(!c.paths.iter().any(|p| p == &home || p == Path::new("/")), "{:?}", c.paths);

        for cwd in [home.clone(), base.clone(), PathBuf::from("/")] {
            let c = roots_from(&env_of(vec![("HOME", h.clone())]), Ok(cwd.clone()), &tmp);
            assert!(!c.paths.contains(&cwd), "{cwd:?}: {:?}", c.paths);
            assert!(c.note.as_deref().is_some_and(|n| n.contains("OFFLOAD_ROOTS")), "{:?}", c.note);
        }

        let c = roots_from(
            &env_of(vec![
                ("HOME", h.clone()),
                ("OFFLOAD_ROOTS", extra.display().to_string()),
                ("OFFLOAD_ROOTS_EXTRA", format!("{}:", proj.display())),
                ("RUN_SUMMARY_DIR", base.join("logs").display().to_string()),
            ]),
            Ok(home.clone()),
            &tmp,
        );
        assert_eq!(c.paths, vec![extra.clone(), canon(&base.join("logs")), tmp.join("ask-files"), tmp.join("qdigest"), proj.clone()]);
        assert!(c.note.is_none());
        std::fs::remove_dir_all(&base).ok();
    }

    /// Without HOME (unset or empty) the launch directory does not become a root:
    /// otherwise it could turn out to be the entire home directory.
    #[test]
    fn no_home_means_no_cwd_root() {
        let base = std::env::temp_dir().join(format!("qt-nohome-{}", std::process::id()));
        let (home, tmp) = (base.join("home/u"), base.join("tmp"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&tmp).unwrap();
        let (home, tmp) = (canon(&home), canon(&tmp));
        for env in [vec![], vec![("HOME", String::new())], vec![("HOME", "  ".to_string())]] {
            let get = |k: &str| env.iter().find(|(n, _)| *n == k).map(|(_, v)| v.clone());
            let c = roots_from(&get, Ok(home.clone()), &tmp);
            assert!(!c.paths.contains(&home), "{env:?}: {:?}", c.paths);
            assert!(c.note.as_deref().is_some_and(|n| n.contains("HOME is not set") && n.contains("OFFLOAD_ROOTS")), "{:?}", c.note);
        }
        std::fs::remove_dir_all(&base).ok();
    }

    /// A shared directory (like /tmp: sticky, writable by everyone) and a directory above
    /// the temporary directory do not become roots.
    #[test]
    fn shared_tmp_is_not_a_root() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("qt-sharedtmp-{}", std::process::id()));
        let (home, shared, tmp) = (base.join("home"), base.join("shared"), base.join("outer/tmp"));
        for d in [&home, &shared, &tmp] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o1777)).unwrap();
        let (home, shared, tmp, outer) = (canon(&home), canon(&shared), canon(&tmp), canon(&base.join("outer")));
        let h = home.display().to_string();
        let get = move |k: &str| (k == "HOME").then(|| h.clone());
        for cwd in [shared.clone(), outer.clone()] {
            let c = roots_from(&get, Ok(cwd.clone()), &tmp);
            assert!(!c.paths.contains(&cwd), "{cwd:?}: {:?}", c.paths);
            assert!(c.note.as_deref().is_some_and(|n| n.contains("not used as a root")), "{:?}", c.note);
        }
        // the real /tmp
        if std::fs::metadata("/tmp").is_ok_and(|m| m.mode() & 0o1000 != 0) {
            let c = roots_from(&get, Ok(PathBuf::from("/tmp")), &tmp);
            assert!(!c.paths.contains(&TMP), "{:?}", c.paths);
        }
        std::fs::set_permissions(&shared, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::remove_dir_all(&base).ok();
    }
}
