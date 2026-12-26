//! Activity in the command's process group, as visible from this process's PID namespace.
//! Read from /proc, so only Linux has it. Elsewhere every value is unknown.
//! Never collect arguments, environment variables or process names.
use std::collections::HashMap;
use std::fs;
use std::time::Instant;

#[derive(Debug, Default)]
pub(super) struct Activity {
    /// One fully occupied core is 100%. Several workers can exceed that.
    pub(super) cpu_pct: Option<f64>,
    /// Storage read_bytes + write_bytes, excluding terminal and pipe traffic.
    pub(super) io_bytes: Option<u64>,
    pub(super) members: Option<usize>,
}

pub(super) struct Group {
    pgid: u32,
    previous: Snapshot,
    at: Instant,
}

struct Counters {
    ticks: u64,
    io: Option<u64>,
}

// Pair a PID with the process start tick. A replacement worker may reuse a PID.
type Snapshot = HashMap<(u32, u64), Counters>;

impl Group {
    pub(super) fn new(pgid: u32) -> Self {
        // The first sample establishes a baseline and reports unknown rates.
        // Never take two back-to-back snapshots to fabricate an interval.
        Self { pgid, previous: Snapshot::new(), at: Instant::now() }
    }

    pub(super) fn sample(&mut self) -> Activity {
        let current = snapshot(self.pgid);
        let now = Instant::now();
        let elapsed = now.duration_since(self.at).as_secs_f64();
        let mut activity = changes(&self.previous, &current, elapsed * rustix::param::clock_ticks_per_second() as f64);
        if !cfg!(target_os = "linux") {
            activity.members = None;
        }
        self.at = now;
        self.previous = current;
        activity
    }
}

fn changes(previous: &Snapshot, current: &Snapshot, elapsed_ticks: f64) -> Activity {
    let mut activity = Activity { cpu_pct: None, io_bytes: None, members: Some(current.len()) };
    if previous.is_empty() || current.is_empty() || elapsed_ticks <= 0.0 {
        return activity;
    }
    let mut ticks = 0u64;
    let mut bytes = Some(0u64);
    for (id, counters) in current {
        // New workers have run since our last sample. Ignore departed workers
        // rather than subtracting their counters from the surviving members.
        let old = previous.get(id);
        ticks = ticks.saturating_add(counters.ticks.saturating_sub(old.map_or(0, |c| c.ticks)));
        bytes = bytes.and_then(|sum| {
            let before = old.map_or(Some(0), |c| c.io)?;
            sum.checked_add(counters.io?.checked_sub(before)?)
        });
    }
    activity.cpu_pct = Some(100.0 * ticks as f64 / elapsed_ticks);
    activity.io_bytes = bytes;
    activity
}

fn snapshot(pgid: u32) -> Snapshot {
    let mut members = Snapshot::new();
    let Ok(entries) = fs::read_dir("/proc") else { return members };
    for entry in entries.flatten() {
        let Some(pid) = entry.file_name().to_str().and_then(|s| s.parse::<u32>().ok()) else { continue };
        let path = entry.path();
        let Ok(stat) = fs::read(path.join("stat")) else { continue };
        let Some((start, ticks)) = member(&stat, pgid) else { continue };
        let io = fs::read_to_string(path.join("io")).ok().and_then(|s| storage(&s));
        members.insert((pid, start), Counters { ticks, io });
    }
    members
}

fn member(stat: &[u8], pgid: u32) -> Option<(u64, u64)> {
    // Field 2 (comm) may include spaces, non-UTF-8 bytes and ')' characters.
    let end = stat.iter().rposition(|&b| b == b')')?;
    let mut fields = std::str::from_utf8(&stat[end + 1..]).ok()?.split_ascii_whitespace();
    if matches!(fields.next()?, "Z" | "X" | "x") || fields.nth(1)?.parse::<u32>().ok()? != pgid {
        return None;
    }
    // Fields 14, 15 and 22. Count each live process's user and system time
    // once. Very short-lived workers can finish between observations.
    let user = fields.nth(8)?.parse::<u64>().ok()?;
    let system = fields.next()?.parse().ok()?;
    let start = fields.nth(6)?.parse().ok()?;
    Some((start, user.checked_add(system)?))
}

fn storage(io: &str) -> Option<u64> {
    let value = |key| io.lines().find_map(|s| s.strip_prefix(key))?.trim().parse::<u64>().ok();
    value("read_bytes:")?.checked_add(value("write_bytes:")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_and_start_tick_ignore_unusual_names_and_zombies() {
        let stat = b"12 (name ) \xff\n) S 2 123 4 5 6 7 8 9 10 11 9 7 0 0 0 0 1 0 918 0";
        assert_eq!(member(stat, 123), Some((918, 16)));
        assert_eq!(member(stat, 2), None);
        assert_eq!(member(b"1 (worker) Z 2 123 4 5 6 7 8 9 10 11 9 7 0 0 0 0 1 0 918 0", 123), None);
        assert_eq!(member(b"1 (x) R 2 123", 123), None);
        assert_eq!(storage("rchar: 8000\nread_bytes: 40\nwrite_bytes: 2\ncancelled_write_bytes: 1"), Some(42));
        assert_eq!(storage("read_bytes: 0\n"), None);
    }

    #[test]
    fn count_active_workers_under_idle_parent_and_distinguish_reused_pids() {
        let prev = Snapshot::from([
            ((5, 7), Counters { ticks: 1, io: Some(10) }),
            ((6, 8), Counters { ticks: 42, io: Some(20) }),
            ((7, 9), Counters { ticks: 950, io: Some(900) }),
        ]);
        let now = Snapshot::from([
            ((5, 7), Counters { ticks: 1, io: Some(10) }),
            ((6, 8), Counters { ticks: 142, io: Some(35) }),
            ((7, 11), Counters { ticks: 50, io: Some(1) }),
        ]);
        let a = changes(&prev, &now, 100.0);
        assert_eq!(a.members, Some(3));
        assert_eq!(a.cpu_pct, Some(150.0));
        assert_eq!(a.io_bytes, Some(16));
    }

    #[test]
    fn unreadable_counters_are_not_evidence_of_inactivity() {
        let prev = Snapshot::from([((1, 1), Counters { ticks: 50, io: None })]);
        let now = Snapshot::from([((1, 1), Counters { ticks: 50, io: Some(0) })]);
        let a = changes(&prev, &now, 50.0);
        assert_eq!(a.cpu_pct, Some(0.0));
        assert_eq!(a.io_bytes, None);
        assert_eq!(changes(&now, &now, 50.0).io_bytes, Some(0));
        assert_eq!(changes(&now, &Snapshot::new(), 50.0).cpu_pct, None);
        assert_eq!(changes(&Snapshot::new(), &now, 50.0).io_bytes, None);
    }
}
