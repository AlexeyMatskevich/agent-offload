//! Only successful command durations, oldest first. The tag directory is
//! already private. Atomically replacing the file lets readers skip locking.
use crate::privdir::Private;
use rustix::fs::{FlockOperation, flock};
use std::io::{self, Read, Write};

const NAME: &str = ".qrun-durations.json";
const KEEP: usize = 5;
const MAX_BYTES: usize = 1 + KEEP * 21; // JSON array of up to five u64s

fn load(dir: &Private) -> Option<Vec<u64>> {
    let mut buf = Vec::with_capacity(MAX_BYTES + 1);
    dir.open_read(NAME).ok()?.take(MAX_BYTES as u64 + 1).read_to_end(&mut buf).ok()?;
    if buf.len() > MAX_BYTES {
        return None;
    }
    let samples: Vec<u64> = serde_json::from_slice(&buf).ok()?;
    (samples.len() <= KEEP && !samples.contains(&0)).then_some(samples)
}

pub(super) fn expected(dir: &Private) -> Option<u64> {
    let mut samples = load(dir)?;
    let n = samples.len();
    if n < 2 {
        return None;
    }
    samples.sort_unstable();
    Some(samples[(n - 1) / 2].midpoint(samples[n / 2]))
}

pub(super) fn record(dir: &Private, seconds: u64) {
    // Never let a missing or unwritable history change the command's outcome.
    let _ = append(dir, seconds.max(1));
}

fn append(dir: &Private, seconds: u64) -> io::Result<()> {
    // The directory is stable across renames. Serialize only writers for
    // this tag, and only for the read/modify/replace operation.
    let guard = dir.dir.open(".")?;
    flock(&guard, FlockOperation::LockExclusive)?;
    let mut samples = load(dir).unwrap_or_default();
    if samples.len() == KEEP {
        samples.remove(0);
    }
    samples.push(seconds);
    let data = serde_json::to_vec(&samples)?;
    let tmp = format!(".qrun-durations-{}", crate::util::run_id());
    let mut file = dir.create_new(&tmp)?;
    if let Err(e) = file.write_all(&data).and_then(|_| dir.rename(&tmp, NAME)) {
        let _ = dir.remove(&tmp);
        return Err(e);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::qrun::directories_at;

    fn fixture() -> (Private, Private) {
        let root = std::env::temp_dir().join(format!("qt-history-{}", crate::util::run_id()));
        directories_at(&root, "tests").unwrap()
    }

    #[test]
    fn median_needs_two_successes_and_uses_only_the_latest_five_per_tag() {
        let (root, dir) = fixture();
        assert_eq!(expected(&dir), None);
        record(&dir, 0);
        assert_eq!(expected(&dir), None);
        record(&dir, 9);
        assert_eq!(expected(&dir), Some(5));
        for seconds in [100_000, 10, 8, 40] {
            record(&dir, seconds);
        }
        assert_eq!(load(&dir).unwrap(), [9, 100_000, 10, 8, 40]);
        assert_eq!(expected(&dir), Some(10));
        let (_, other) = directories_at(&root.path, "build").unwrap();
        assert_eq!(expected(&other), None);
        std::fs::remove_dir_all(root.path).unwrap();
    }

    #[test]
    fn concurrent_writers_keep_each_sample() {
        let (root, dir) = fixture();
        std::thread::scope(|scope| {
            let dir = &dir;
            for n in 1..=5 {
                scope.spawn(move || record(dir, n));
            }
        });
        let mut samples = load(&dir).unwrap();
        samples.sort_unstable();
        assert_eq!(samples, [1, 2, 3, 4, 5]);
        std::fs::remove_dir_all(root.path).unwrap();
    }

    #[test]
    fn oversized_and_symlinked_histories_are_ignored_and_replaced_safely() {
        let (root, dir) = fixture();
        dir.create_new(NAME).unwrap().write_all(&[b' '; MAX_BYTES + 1]).unwrap();
        assert_eq!(expected(&dir), None);
        dir.remove(NAME).unwrap();
        dir.create_new("other").unwrap().write_all(b"[90,80]").unwrap();
        dir.symlink("other", NAME).unwrap();
        assert_eq!(expected(&dir), None);
        record(&dir, 3);
        assert_eq!(load(&dir).unwrap(), [3]);
        assert_eq!(dir.read("other").unwrap(), b"[90,80]");
        std::fs::remove_dir_all(root.path).unwrap();
    }
}
