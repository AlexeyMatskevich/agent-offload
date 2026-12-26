//! Command, tool and setting names. Before 0.3 they were built on "qwen". A program
//! started by an old name keeps the old names in its output, log directory and MCP
//! tools, so existing rules, configs and open agent sessions stay consistent.
use std::ffi::OsString;
use std::sync::OnceLock;

pub struct Names {
    pub run: &'static str,
    pub ask: &'static str,
    pub trace: &'static str,
    /// bwait flag that waits for a watched run.
    pub wait: &'static str,
    pub mcp: &'static str,
    pub server: &'static str,
    pub ask_tool: &'static str,
    pub trace_tool: &'static str,
    pub status_tool: &'static str,
}

const CURRENT: Names = Names {
    run: "run-summary",
    ask: "ask-files",
    trace: "trace-code",
    wait: "--run",
    mcp: "offload-mcp",
    server: "offload",
    ask_tool: "ask_files",
    trace_tool: "trace_code",
    status_tool: "model_status",
};

const OLD: Names = Names {
    run: "qrun",
    ask: "qdigest",
    trace: "qlocate",
    wait: "--qrun",
    mcp: "qwen-mcp",
    server: "qwen",
    ask_tool: "qwen_digest",
    trace_tool: "qwen_locate",
    status_tool: "qwen_status",
};

/// Private directories for logs, under both sets of names.
pub const LOG_DIRS: [&str; 2] = [CURRENT.run, OLD.run];
/// Private directories for saved stdin, under both sets of names.
pub const STDIN_DIRS: [&str; 2] = [CURRENT.ask, OLD.ask];

static ACTIVE: OnceLock<&Names> = OnceLock::new();

pub fn names() -> &'static Names {
    ACTIVE.get().copied().unwrap_or(&CURRENT)
}

/// Picks the set of names and the subcommand from the name the program was started by.
pub fn started_as(program: &str) -> Option<&'static str> {
    for set in [&CURRENT, &OLD] {
        let commands = [(set.run, "run"), (set.ask, "ask-files"), (set.trace, "trace-code"), (set.mcp, "mcp")];
        if let Some((_, command)) = commands.iter().find(|(name, _)| *name == program) {
            let _ = ACTIVE.set(set);
            return Some(command);
        }
    }
    None
}

impl Names {
    /// Fills {run}, {ask} and the other fields into a help or description text.
    pub fn fill(&self, text: &str) -> String {
        [
            ("{run}", self.run),
            ("{ask}", self.ask),
            ("{trace}", self.trace),
            ("{wait}", self.wait),
            ("{ask_tool}", self.ask_tool),
            ("{trace_tool}", self.trace_tool),
            ("{status_tool}", self.status_tool),
        ]
        .iter()
        .fold(text.to_owned(), |s, (key, name)| s.replace(key, name))
    }
}

/// Old spellings of settings whose name changed in more than the prefix.
const OLD_SETTINGS: [(&str, &str); 5] = [
    ("OFFLOAD_ASK_EFFORT", "QWEN_DIGEST_EFFORT"),
    ("OFFLOAD_TRACE_EFFORT", "QWEN_LOCATE_EFFORT"),
    ("OFFLOAD_ROOTS", "QWEN_TOOLS_ROOTS"),
    ("OFFLOAD_ROOTS_EXTRA", "QWEN_TOOLS_ROOTS_EXTRA"),
    ("OFFLOAD_CONCURRENCY", "QWEN_MCP_CONCURRENCY"),
];

fn old_setting(name: &str) -> Option<String> {
    if let Some((_, old)) = OLD_SETTINGS.iter().find(|(new, _)| *new == name) {
        return Some((*old).into());
    }
    name.strip_prefix("RUN_SUMMARY_")
        .map(|s| format!("QRUN_{s}"))
        .or_else(|| name.strip_prefix("OFFLOAD_").map(|s| format!("QWEN_{s}")))
}

/// A setting by its current name, or by its old one if the current one is not set.
pub fn setting_from<T>(name: &str, get: impl Fn(&str) -> Option<T>) -> Option<T> {
    get(name).or_else(|| old_setting(name).and_then(|old| get(&old)))
}

pub fn setting_os(name: &str) -> Option<OsString> {
    setting_from(name, |k| std::env::var_os(k))
}

pub fn setting(name: &str) -> Option<String> {
    setting_from(name, |k| std::env::var(k).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_setting_wins_over_the_old_name() {
        let env = |pairs: &'static [(&str, &str)]| move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| *v);
        assert_eq!(setting_from("OFFLOAD_URL", env(&[("QWEN_URL", "old")])), Some("old"));
        assert_eq!(setting_from("OFFLOAD_URL", env(&[("QWEN_URL", "old"), ("OFFLOAD_URL", "new")])), Some("new"));
        assert_eq!(setting_from("OFFLOAD_ROOTS_EXTRA", env(&[("QWEN_TOOLS_ROOTS_EXTRA", "old")])), Some("old"));
        assert_eq!(setting_from("RUN_SUMMARY_DIR", env(&[("QRUN_DIR", "old")])), Some("old"));
        assert_eq!(setting_from("OFFLOAD_URL", env(&[])), None);
    }

    #[test]
    fn every_name_can_be_filled_in() {
        let text = "{run} {ask} {trace} {wait} {ask_tool} {trace_tool} {status_tool}";
        assert_eq!(CURRENT.fill(text), "run-summary ask-files trace-code --run ask_files trace_code model_status");
        assert_eq!(OLD.fill(text), "qrun qdigest qlocate --qrun qwen_digest qwen_locate qwen_status");
    }
}
