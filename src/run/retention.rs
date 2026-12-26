//! Retention is shared by all tags below one private RUN_SUMMARY_DIR. Directory
//! locking serializes publication and pruning, never the child or inference.
//! The log's own lock stays held until the command has finished reading it.
use crate::names::{names, setting_os};
use crate::privdir::Private;
use cap_fs_ext::DirExt;
use cap_std::fs::MetadataExt;
use regex::Regex;
use rustix::fs::{FlockOperation, flock};
use std::fs::File;
use std::io::{self, Read, Write};
use std::sync::LazyLock;

const DEFAULT_BYTES: u64 = 1 << 30;
const USAGE: &str = ".log-bytes";
const PER_TAG: usize = 10;

pub(super) fn limit() -> Result<u64, String> {
    let Some(value) = setting_os("RUN_SUMMARY_MAX_LOG_BYTES") else { return Ok(DEFAULT_BYTES) };
    value.to_str().and_then(|v| v.parse().ok()).ok_or_else(|| "RUN_SUMMARY_MAX_LOG_BYTES needs a non-negative integer".into())
}

fn lock(root: &Private) -> io::Result<cap_std::fs::File> {
    let guard = root.dir.open(".")?;
    flock(&guard, FlockOperation::LockExclusive)?;
    Ok(guard)
}

pub(super) fn create(root: &Private, dir: &Private, name: &str) -> io::Result<File> {
    // Do not let a concurrent sweep observe a writer before it is pinned.
    let _guard = lock(root)?;
    let log = dir.create_new(name)?.into_std();
    flock(&log, FlockOperation::NonBlockingLockExclusive)?;
    Ok(log)
}

fn generated(name: &str) -> bool {
    static NAME: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[0-9]{8}-[0-9]{6}-[0-9]+(?:-[0-9a-f]{1,8})?\.log\z").unwrap());
    NAME.is_match(name)
}

struct Log {
    name: String,
    modified: (i64, i64),
    bytes: u64,
    ino: u64,
}

fn logs(dir: &Private, uid: u32) -> io::Result<Vec<Log>> {
    let mut result = Vec::new();
    for entry in dir.dir.entries()? {
        let name = entry?.file_name();
        let Some(name) = name.to_str().filter(|n| generated(n)) else { continue };
        let m = dir.dir.symlink_metadata(name)?;
        if m.is_file() && m.nlink() == 1 && m.uid() == uid {
            result.push(Log { name: name.into(), modified: (m.mtime(), m.mtime_nsec()), bytes: m.len(), ino: m.ino() });
        }
    }
    Ok(result)
}

fn remove(dir: &Private, entry: &Log) -> bool {
    use std::os::unix::fs::MetadataExt;
    let Ok(f) = dir.open_read(&entry.name) else { return false };
    if flock(&f, FlockOperation::NonBlockingLockExclusive).is_err()
        || !f.metadata().is_ok_and(|m| m.ino() == entry.ino && m.nlink() == 1 && m.len() == entry.bytes)
        || dir.remove(&entry.name).is_err()
    {
        return false;
    }
    for link in ["prev.log", "last.log"] {
        if dir.link_target(link).as_deref() == Some(entry.name.as_str()) {
            let _ = dir.remove(link);
        }
    }
    true
}

// No creating, following symlinks or chmod'ing unrelated directories.
fn tag_dir(root: &Private, tag: &str, uid: u32) -> Option<Private> {
    if tag.starts_with('.') || !tag.chars().all(|c| c.is_alphanumeric() || c == '-') {
        return None;
    }
    let dir = root.dir.open_dir_nofollow(tag).ok()?;
    let m = dir.dir_metadata().ok()?;
    if m.uid() != uid || m.mode() & 0o077 != 0 {
        return None;
    }
    Some(Private { dir, path: root.path.join(tag) })
}

fn sweep(root: &Private, uid: u32, limit: u64) -> io::Result<u64> {
    let mut entries = Vec::new();
    let mut total = 0u64;
    for tag in root.names()? {
        let Some(dir) = tag_dir(root, &tag, uid) else { continue };
        if !["last.log", "prev.log"].iter().any(|link| dir.link_target(link).is_some_and(|n| generated(&n))) {
            continue;
        }
        for entry in logs(&dir, uid)? {
            total = total.saturating_add(entry.bytes);
            entries.push((tag.clone(), entry));
        }
    }
    if total > limit {
        entries.sort_unstable_by_key(|(_, e)| e.modified);
        for (tag, entry) in entries {
            if total <= limit {
                break;
            }
            if entry.bytes != 0
                && let Some(d) = tag_dir(root, &tag, uid)
                && remove(&d, &entry)
            {
                total -= entry.bytes;
            }
        }
    }
    Ok(total)
}

// Conservative estimate. A per-tag eviction can only overcount, causing an
// earlier rescan. Recount on first use, once per day and before any byte-based
// eviction. Never decide which log to remove using the cached size.
fn cached(root: &Private, day: &str) -> Option<u64> {
    let f = root.open_read(USAGE).ok()?;
    let mut s = String::new();
    f.take(32).read_to_string(&mut s).ok()?;
    s.strip_prefix(day)?.strip_prefix(' ')?.parse().ok()
}

fn prune(root: &Private, dir: &Private, bytes: u64, limit: u64) -> io::Result<()> {
    let uid = crate::paths::uid();
    let mut local = logs(dir, uid)?;
    let mut excess = local.len().saturating_sub(PER_TAG);
    if excess > 0 {
        local.sort_unstable_by_key(|entry| entry.modified);
        for entry in &local {
            if excess == 0 {
                break;
            }
            if remove(dir, entry) {
                excess -= 1;
            }
        }
    }
    if limit == 0 {
        if root.exists(USAGE) {
            root.remove(USAGE)?;
        }
        return Ok(());
    }
    let day = &crate::util::stamp()[..8];
    let estimate = cached(root, day).and_then(|old| old.checked_add(bytes));
    let amount = match estimate {
        Some(n) if n <= limit => n,
        _ => sweep(root, uid, limit)?,
    };
    let tmp = format!(".log-bytes-{}", crate::util::run_id());
    let mut f = root.create_new(&tmp)?;
    if let Err(e) = write!(f, "{day} {amount}").and_then(|_| root.rename(&tmp, USAGE)) {
        let _ = root.remove(&tmp);
        return Err(e);
    }
    Ok(())
}

pub(super) fn publish(root: &Private, dir: &Private, name: &str, bytes: u64, limit: u64) -> Option<File> {
    let _guard = match lock(root) {
        Ok(g) => g,
        Err(e) => {
            eprintln!("{}: log rotation skipped: {e}", names().run);
            return None;
        }
    };
    super::rotate(dir, name);
    // Keep the comparison valid even when the budget evicts this baseline.
    let previous = super::open_prev(dir);
    if let Err(e) = prune(root, dir, bytes, limit) {
        eprintln!("{}: could not finish log retention: {e}", names().run);
    }
    if limit > 0 && bytes > limit {
        eprintln!("{}: current log exceeds RUN_SUMMARY_MAX_LOG_BYTES, kept intact", names().run);
    }
    previous
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::directories_at;

    fn fixture() -> (Private, Private) {
        let base = std::env::temp_dir().join(format!("qt-retention-{}", crate::util::run_id()));
        directories_at(&base, "a").unwrap()
    }

    fn write(root: &Private, dir: &Private, n: u32, size: usize, limit: u64) -> (String, File) {
        let name = format!("20260101-120000-{n}-abc.log");
        let mut file = create(root, dir, &name).unwrap();
        file.write_all(&vec![b'x'; size]).unwrap();
        file.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(n.into())).unwrap();
        publish(root, dir, &name, size as u64, limit);
        (name, file)
    }

    /// Unlock by hand: a child that a parallel test is starting may hold a copy
    /// of the file until its exec, and closing ours would leave the lock taken.
    fn closed((name, file): (String, File)) -> String {
        flock(&file, FlockOperation::Unlock).unwrap();
        name
    }

    #[test]
    fn cap_is_shared_and_never_truncates_the_newest_or_pinned_logs() {
        let (root, a) = fixture();
        let (_, b) = directories_at(&root.path, "b").unwrap();
        let (one, pin) = write(&root, &a, 1, 5, 10);
        let two = closed(write(&root, &b, 2, 5, 10));
        let three = closed(write(&root, &b, 3, 4, 10));
        assert!(a.exists(&one) && !b.exists(&two) && b.exists(&three));
        assert!(!b.exists("prev.log"));
        closed((one.clone(), pin));
        let four = closed(write(&root, &b, 4, 13, 10));
        assert!(!a.exists(&one) && !a.exists("last.log") && !b.exists(&three));
        assert_eq!(b.read(&four).unwrap().len(), 13);
        let five = closed(write(&root, &a, 5, 1, 10));
        assert!(!b.exists(&four) && a.exists(&five));
        std::fs::remove_dir_all(root.path).unwrap();
    }

    #[test]
    fn only_managed_regular_logs_are_pruned() {
        let (root, a) = fixture();
        let (_, other) = directories_at(&root.path, "notes").unwrap();
        let unrelated = "20260101-000000-44.log";
        other.create_new(unrelated).unwrap().write_all(b"outside").unwrap();
        std::os::unix::fs::symlink(other.path.join(unrelated), a.path.join(unrelated)).unwrap();
        std::os::unix::fs::symlink(&other.path, root.path.join("alias")).unwrap();
        a.create_new("20260101-custom.log").unwrap().write_all(b"safe").unwrap();
        let mut active = create(&root, &a, "20260101-000000-1.log").unwrap();
        active.write_all(b"live").unwrap();
        for i in 2..=13 {
            closed(write(&root, &a, i, 1, 0));
        }
        assert_eq!(logs(&a, crate::paths::uid()).unwrap().len(), 10);
        closed(write(&root, &a, 14, 1, 1));
        assert!(a.exists("20260101-000000-1.log") && a.exists(unrelated));
        assert_eq!(other.read(unrelated).unwrap(), b"outside");
        assert_eq!(a.read("20260101-custom.log").unwrap(), b"safe");
        std::fs::remove_dir_all(root.path).unwrap();
    }
}
