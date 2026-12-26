# agent-offload

Keep noisy command output on disk and get a short diagnostic report with
`qrun`. Failed commands automatically get a Qwen digest. From the project
directory, ask `qdigest` about the documentation or `qlocate` about the code.
Both can start from the question alone.

These tools use a local OpenAI-compatible model server such as
[llama-server](#backend). The model selects evidence by ID. Rust supplies the
source path, line number and excerpt. Claude Code and Codex can use these
tools through the included MCP server.

## Contents

- [Commands](#commands)
- [Install](#install)
- [Setup for Claude Code](#setup-for-claude-code)
- [Setup for Codex](#setup-for-codex)
- [Environment variables](#environment-variables)
- [Security model](#security-model)
- [Helper scripts](#helper-scripts)
- [Agent rules](#agent-rules)
- [Limitations](#limitations)
- [Development](#development)

## Commands

Start with what you already know. You can skip looking up files, measuring
logs and guessing search terms.

```sh
qrun -- cargo test
qdigest "What should F7 and Shift+F7 do when spell checking is off?"
qlocate "Where does the editor handle spell checking shortcuts?"
```

The symlink name or the first argument to `agent-offload` selects the
command (`run`, `digest`, `locate` or `mcp`).

```
qrun [--tag NAME] [--watch ID|--no-watch] [--progress-file FILE] [--question "question"] [--digest|--no-digest] [--timeout SEC] [--tail N] -- command [args]
qdigest [--root DIR] [--glob GLOB] [--lines N] [--prefilter REGEX] "question"
qdigest [--lines N] [--prefilter REGEX] "question" file... | -
qlocate [--root DIR] [--steps N] "what to find" [subdirs...]
qwen-mcp            # MCP server (stdio): qwen_digest, qwen_locate, qwen_status
```

### qrun

Runs a command, saves its full output and prints the exit status, elapsed
time, line count and size in KiB. The report includes recognized test summaries
and new error signatures compared with the previous run under the same tag.
On failure it also looks for the first failed test, error, assertion values,
source location and stack frame. These are pattern matches and may be incomplete.

For comparison, `qrun` scans the last 16 MiB of the previous log. It keeps
up to 4,096 distinct normalized error signatures and 512 KiB of signature
text per log, allowing extra space for the first eight examples from the
current run. If the current log exceeds the budget, the count is a lower
bound. If the previous log exceeds it, the report flags the skipped
comparison and lists errors from the current run.

Run tests, builds and browser checks with `qrun -- <command>`. By default,
successful runs end with the local report. On a nonzero exit, Qwen also
analyzes the saved log and returns cited excerpts. If analysis fails, the
diagnostics, log and original exit status remain available. If the sandbox
blocks the model server, as Codex's does, `qrun` prints the `qwen_digest`
call that reads the same log from outside the sandbox. Only open the log or
ask `qwen_digest` if the summary leaves a specific question open.
The model sees a stable per-tag log label so identical input can reuse the
server's prompt cache. Citations still identify the actual timestamped log.
When the backend reports cache usage for each request, the digest shows
the number of cached input tokens over the total for that run.

To prepare a digest, `qrun` streams the finished log. When the input exceeds
the budget, it keeps the beginning, a rolling window at the end and selected
diagnostic lines from the middle. The digest flags gaps. Verified excerpts
keep their original line numbers.

- A single string after `--` is run with `bash -o pipefail -c`.
- `--digest` or `--question` (`-q`) requests analysis even on success. A
  question replaces the default prompt. `--no-digest` disables analysis
  even on failure. The last explicit switch wins even with a question.
- The command's stdin is `/dev/null`: interactive prompts get end of input.
- `--timeout SEC` (whole seconds, at most 604800) sends TERM to the whole
  process group, then KILL to the group if anything in it is still running
  after 5 s, and exits with 124. `--tail N` also prints the last N lines.
- Exit code: the command's own; 128+N if it was killed by signal N, 124 on
  timeout, 127 if it could not start, 2 on bad arguments (including a
  non-numeric `--timeout` or `--tail`) or an unusable log directory.
- Logs live in `$QRUN_DIR/<tag>/` (default `$TMPDIR/qrun/<tag>/`, or
  `/tmp/qrun/<tag>/` without `TMPDIR`). The links `last.log` and `prev.log`
  point to the latest and previous logs when available. Without `--tag`,
  the tag combines the first words of the command with a short hash of
  the working directory and the full command.
- At command completion, `qrun` removes the oldest eligible logs first to
  keep up to 10 per tag and 1 GiB across all tags in `QRUN_DIR`. The current
  log and any logs still in use by other `qrun` processes stay intact, so
  usage can exceed these limits until a later run.

#### Waiting for long runs

`qrun -- command` monitors progress automatically and prints a generated ID
if the command is still running after about a second. To start waiting
immediately, choose a fresh ID for each run (1–64 ASCII letters, digits,
`-` or `_`). For best compatibility, start with a letter or digit. You can
reuse the same `--tag` for comparisons.

```sh
qrun --watch editor-83b762 --tag editor -- cargo test
```

Keep that call alive. In a separate call with the same `PATH` and `QRUN_DIR`, run

```sh
bwait --qrun editor-83b762
```

For a 36-hour background wait, use `bwait --qrun ID --max 129600` if the
runner allows it. `--max` accepts up to 604800 s. Alerts and completion end
the wait early. For remote jobs, run both commands on the worker as the same user.
Set the same persistent `QRUN_DIR` outside the synchronized tree in both
calls, since `nix develop` can change `TMPDIR`.

| `bwait --qrun ID [--after N] [--max SEC]` exit | What to do |
|---|---|
| 76 (`ATTENTION`) | Inspect the report. The command keeps running. To wait for the next event or completion, use `bwait --qrun ID --after N` with the printed event number. |
| 75 | The wait expired (default 280 s). Repeat the same wait, including any `--after N`. |
| 4 | Watch state is missing or stale. Check the original call, ID and `QRUN_DIR`. |
| 0 / 1 | The command succeeded / failed. Collect the original `qrun` result for the exact exit code, summary and any digest. |

The first background check runs after 60 seconds. Short commands normally
finish before that. The interval between later checks depends on the median
of the last five successful monitored runs under the same tag in `QRUN_DIR`
(at least two samples) and how long the current command has been running.
No duration hint or log format is required.

| Expected duration | Interval after the first check |
|---|---|
| Usually finishes within a minute | 30 seconds until five minutes of runtime, then two minutes |
| Between a minute and an hour, or no history yet | Two minutes |
| Usually takes an hour or more, or already running for an hour | Five minutes |

Set `QRUN_WATCH_INTERVAL` to override the adaptive interval. History stores
only whole seconds in the tag directory. Failed or timed-out commands and
the time spent processing their logs do not affect the estimate.

If the job writes results as it advances, add `--progress-file FILE` before
`--`. The file can appear after launch. `qrun` checks only the metadata of
a nonempty regular file. File changes and log activity are independent hints.

`qrun --watch ID -- cargo mutants ...` tracks `mutants.out/outcomes.json`
automatically, respecting `-o`, `--output` and `CARGO_MUTANTS_OUTPUT`. For
a shell wrapper or an output directory set in a config file, specify
`--progress-file` explicitly.

The watcher asks Qwen on schedule even when a counter advances, the log
keeps growing or the results file changes. It samples `/proc` for a
baseline, an assessment or an alert, tracking CPU and I/O across visible
members of the command's Linux process group. Qwen gets the program's
basename, historical duration, group and progress statistics and up to 12
clipped, sanitized log lines. It can compare these with two previous
observations, each retaining statistics and at most two log lines. The first
request uses samples from startup and midway through the initial interval
when available. Each background
`WAKE` or `WAIT` decision has a 20 s timeout. New output cannot cancel a
`WAKE`. Repeated `WAKE` decisions are coalesced until a `WAIT`.

If Qwen is unavailable, disabled or times out, local checks alert after
120 s of silence and inactivity, 90 s without progress with at least 12
repeated lines, or 300 s without progress. The watcher warns once per
stall. At the limit (default 600 s without progress) it always alerts,
even if the CPU is busy or Qwen says `WAIT`. This serves as a reminder
if an earlier warning already fired.

An alert never stops the command. Use `--timeout` for an explicit deadline.
`--no-watch` disables monitoring and preserves the automatic failure digest.
`--no-digest` skips Qwen checks and the digest but keeps local monitoring.

### qdigest

`--lines` or `-n` limits the number of excerpts in either mode (1–60,
default 20). The raw files stay on disk.

#### Discover documents under a project root

With just a question, `qdigest` searches the current directory. Use
`--root DIR` to choose a different project. Qwen suggests search terms and a
likely folder from the question, folder counts and an available README
excerpt. Rust ranks passages across the project, including nearby text
and headings. Qwen selects supporting excerpts, and Rust supplies paths
relative to the root and original line numbers.

By default, discovery looks for a top-level `README` and files ending in
`.md`, `.mdx`, `.markdown`, `.rst`, `.adoc`, `.asciidoc`, `.org`, `.txt`, `.log`,
`.jsonl`, `.csv` or `.tsv`. A positive relative glob such as `--glob '*.json'`
replaces that file type selection. It still respects ripgrep's ignore rules
and the server's path restrictions. An optional `--prefilter` regex boosts
matching lines in the ranking.

Discovery scans up to 8,192 files, with limits of 4 MiB per file and
128 MiB for the scan. The report gives the file counts and flags limits.
Only selected passages reach the model for the answer. Even when all
listed files were scanned, the results cannot establish absence or give
an exhaustive count.

#### Ask about known files or stdin

Pass the file paths directly when you already have them, for example
`qdigest "Which assertion failed first?" /path/to/run.log`. Use `-` to save
stdin in a private file. Omit `--root` and `--glob` in this mode.

Long lines are split into overlapping excerpts of up to 360 Unicode characters.
Each excerpt keeps the original physical line number. Large inputs are read
in chunks. A final pass selects from the original excerpts, including local
matches for identifiers and common test diagnostics. If the model selects
nothing useful, any local matches are shown separately as unranked candidates.
For enumeration, the model selects matching records before extra details.
Rust caps the number of distinct excerpts after validating IDs. When space
is limited, the first excerpt for each selected line takes priority over
additional fragments of a long line. The omitted count covers validated
selections beyond the cap. Unseen matches cannot be counted this way.
The report identifies skipped input and incomplete passes.

For a specific rule in known documents, you can supply one case-insensitive
Rust regex (up to 1024 UTF-8 bytes).

```sh
qdigest --prefilter 'undo|rollback' "What survives an undo after a copy?" editing.md history.md
```

The first pass searches masked physical lines in memory and sends Qwen
matching paragraphs, their nearest preceding Markdown headings and up to
two adjacent paragraphs on each side. Overlapping passages share IDs.
The report shows the fraction of source excerpts sent. Citations still
refer to the original files. A successful filtered answer can miss rules
elsewhere. Omit the filter for counts, exhaustive lists and absence checks.

The standard digest runs instead if any file has no match, the input has
gaps, the selection covers everything or it exceeds one chunk. Common
English and Russian requests for exhaustive results also skip filtering.
If the first answer is empty, incomplete, invalid or lacks evidence from a
file, the tool retries on the standard input. Both passes count toward usage.
The usual file budgets still apply. Automatic `qrun` analysis uses no filter.

In both modes exit codes are 0 for success, 3 for partial coverage or invalid
selections, 69 for an unreachable model server, 2 for bad arguments or a
denied path, and 1 for other errors.

### qlocate

Ask about a behavior, handler or caller in the current project. The model
chooses files and symbols to investigate. You can set `--root DIR` to start
elsewhere or suggest subdirectories to try first. The read-only tools are
`search` (ripgrep), `read` (numbered line ranges) and `list` (file names).
The model can select up to 15 excerpts from `read` results. It can finish
as soon as it finds sufficient evidence. `--steps` sets a safety ceiling
of 2–200 model turns (default 200), including the final answer. A turn
can contain several tool calls. New queries may continue after empty
results. Duplicate calls are skipped. Two consecutive batches consisting
entirely of duplicates trigger a final answer. A tool call printed as
text gets one correction attempt when budget permits.

The working prompt budget is 110,000 tokens. For smaller models reporting
`max_context` through `/health`, the budget shrinks to leave 2,048 tokens
for generation. Each turn uses the server's latest prompt count, including
cached tokens. All tool results in a batch share the remaining space.
Large results use `/tokenize` when available, with a conservative UTF-8
byte estimate as fallback. The report separates peak prompt size from
cumulative input across requests.

Search returns full matching lines when they fit. On overflow it gives
the model an index of file names and matching line numbers to narrow the
search. The index can itself be partial. Reads default to 120 lines and
accept larger explicit ranges. Only visible text receives evidence IDs.
Local safety limits still apply (4 MiB of raw ripgrep output, 30 seconds
per ripgrep invocation, 16 MiB per file read). The report flags limits
and incomplete searches. Exit codes follow `qdigest`.

### Quote checks

The model returns IDs and short roles. Rust validates the IDs against the
rows supplied to that request and renders each selection as
`file:line — "excerpt" [✓] — role`. Duplicate IDs are ignored. Unknown IDs
and malformed selections are reported and receive no mark.

`[✓]` covers only the excerpt in the input snapshot, after terminal colour
removal and secret masking. The model's role is an interpretation. Check the
source before editing, especially if the file may have changed. An empty
selection does not establish that a fact is absent.

### MCP server (`qwen-mcp`)

JSON-RPC 2.0 over stdio, one message per line (protocol versions 2025-11-25,
2025-06-18 and 2024-11-05), without batches.

| Tool | Minimum arguments | What it does |
|---|---|---|
| `qwen_digest` | `question`, `root` | Find relevant documents and logs in the project |
| `qwen_digest` | `question`, `paths` | Answer from specific files, such as a saved log |
| `qwen_locate` | `question`, `root` | Trace behavior through the code |
| `qwen_status` | none | model server health and the allowed roots |

Use absolute paths for the project root and for known files. For instance,
an agent can ask `qwen_digest` with just these arguments.

```json
{
  "root": "/home/you/src/editor",
  "question": "What should F7 and Shift+F7 do when spell checking is off?"
}
```

- `qwen_digest` takes exactly one of `root` or a nonempty `paths` array.
  Optional arguments are `glob` (discovery only), `prefilter` (regex) and
  `max_lines` (3–60 excerpts, default 20).
- With `paths`, files that cannot be read are skipped. The answer covers the
  rest and starts with the list of skipped files and the reasons.
- `qwen_locate` accepts optional `paths` (subdirectories to try first).

The tools are annotated `readOnlyHint: true` and carry
`_meta["anthropic/alwaysLoad"]`; the server's `instructions` tell the agent
when to use them and how to interpret the excerpts.

- Each MCP process admits up to `QWEN_MCP_CONCURRENCY` calls (default 2).
  Other calls wait up to 90 s before a "busy" error. A digest may send two
  chunk requests concurrently. The backend manages its own queue.
- Code search has a 10-minute budget by default. The search checks the
  deadline between operations and then asks for a final answer using the
  evidence gathered so far. The current operation and final answer can
  extend past the deadline. MCP clients may impose their own timeouts.
- `notifications/cancelled` stops a running call: a model request in flight
  is dropped within about a quarter of a second and its slot is freed. When
  stdin closes, running calls are cancelled the same way and the server exits
  within about 5 s.
- The server never runs builds or tests. The agent runs them with
  `qrun -- <command>` in its sandbox and can pass the log path to
  `qwen_digest` for follow-up questions.

## Install

You need a local OpenAI-compatible chat-completions server with tool calling
(for `qlocate`/`qwen_locate`), reachable over plain `http://`. The default
address is `http://127.0.0.1:8090`; set `QWEN_URL` for another one (for
example `http://127.0.0.1:8080` for llama.cpp's `llama-server`). `ripgrep`
must be installed for `qlocate` and project discovery with `qdigest`.

### Nix flake

The flake exports `packages.<system>.agent-offload` (the binary plus the
`qrun`, `qdigest`, `qlocate`, `qwen-mcp` symlinks; ripgrep's path is baked in),
`packages.<system>.agent-offload-scripts` (the [helper scripts](#helper-scripts),
wrapped with their runtime dependencies) and `overlays.default` (both packages,
built with your own nixpkgs). Systems: `x86_64-linux`, `aarch64-linux`.

```sh
# try it
nix build github:AlexeyMatskevich/agent-offload#agent-offload
# install into your profile
nix profile install github:AlexeyMatskevich/agent-offload#agent-offload github:AlexeyMatskevich/agent-offload#agent-offload-scripts
```

NixOS / home-manager via the overlay:

```nix
{
  inputs.agent-offload.url = "github:AlexeyMatskevich/agent-offload";
  # inputs.agent-offload.inputs.nixpkgs.follows = "nixpkgs";

  outputs = { nixpkgs, agent-offload, ... }: {
    nixosConfigurations.host = nixpkgs.lib.nixosSystem {
      modules = [
        { nixpkgs.overlays = [ agent-offload.overlays.default ]; }
        ({ pkgs, ... }: {
          environment.systemPackages = [ pkgs.agent-offload pkgs.agent-offload-scripts ];
        })
      ];
    };
  };
}
```

### Cargo

Needs Rust 1.88 or later (edition 2024).

```sh
cargo install --path .        # or: cargo install --git https://github.com/AlexeyMatskevich/agent-offload
cd ~/.cargo/bin
for n in qrun qdigest qlocate qwen-mcp; do ln -sf agent-offload "$n"; done
```

The helper scripts are plain files: copy `scripts/bin/*` to a directory on your
`PATH`. They need bash, coreutils (8.30 or later, for `env -S`), awk (gawk),
grep, sed, diffutils (`refdigest-check --diff`), procps-ng 4 or later
(`pgrep -A`), util-linux (`setsid`), git, ripgrep and Node.js (the Nix package
uses Node.js 24).

## Setup for Claude Code

Register the server once (user scope, so every project sees it):

```sh
claude mcp add --scope user qwen -- "$(command -v qwen-mcp)"
```

The absolute path helps when the desktop app has a different `PATH`. To give
the server settings, add `-e KEY=value` options, for example:

```sh
claude mcp add --scope user qwen -e QWEN_TOOLS_ROOTS_EXTRA="$HOME/src" -- "$(command -v qwen-mcp)"
```

Prefer `QWEN_TOOLS_ROOTS_EXTRA` here: it keeps the default roots, including
`/tmp/claude-<uid>`, where sandboxed `qrun` writes its logs. If you set
`QWEN_TOOLS_ROOTS` instead, include `/tmp/claude-$(id -u)` in it, or the
server cannot read those logs (see [Allowed roots](#allowed-roots)).

Without an allow rule every call asks for permission, and in `claude -p` it is
refused. In `~/.claude/settings.json`:

```json
{
  "permissions": { "allow": ["mcp__qwen__*"] }
}
```

For `claude -p`: `--allowedTools "mcp__qwen__*"`. Check with `claude mcp list`
and `/mcp`, then call `qwen_status` to see the allowed roots.

Inside Claude Code's Bash sandbox, the CLI commands (`qrun`, `qdigest`,
`qlocate`) reach the model server only through Claude Code's sandbox proxy,
and only if its host is allowed: approve the network prompt, add the host to
the sandbox's allowed domains in settings, or (in auto mode) name it in the
command's `allowed_domains`. The client retries through `HTTP_PROXY` when the
direct connection is refused or unreachable, and only if that proxy is on
this machine (`localhost`, `127.0.0.0/8`, `::1`). If the sandbox blocks
automatic analysis, use the printed log path with `qwen_digest` to answer
any remaining question. There is no need to rerun the command.

## Setup for Codex

The quickest way is `codex mcp add`:

```sh
codex mcp add qwen --env QWEN_TOOLS_ROOTS_EXTRA="$HOME/src" -- "$(command -v qwen-mcp)"
```

It writes the `[mcp_servers.qwen]` table and its `env` to
`~/.codex/config.toml`. It has no flag for the timeout, so add
`tool_timeout_sec = 300` to that table by hand (see below). The resulting
table, if you prefer to write it yourself:

```toml
[mcp_servers.qwen]
command = "/path/to/qwen-mcp"   # the output of: command -v qwen-mcp
tool_timeout_sec = 300

[mcp_servers.qwen.env]
# Codex does not pass QWEN_* from your shell environment to the server:
# set everything the server needs here (or list names in env_vars).
# _EXTRA keeps the default roots, including /tmp/qrun for qrun's logs.
QWEN_TOOLS_ROOTS_EXTRA = "/home/you/src"
# QWEN_URL = "http://127.0.0.1:8080"
```

Codex's default `tool_timeout_sec` is 60 s. 300 s covers typical calls, but
one `qwen_digest` call can make several model requests (one per chunk of a
large input, then a final selection if needed), each allowed up to
`QWEN_TIMEOUT_MS`, and it may first wait up to 90 s for a free slot. For very
large inputs or a busy server, raise it (for example to 600) or lower
`QWEN_MAX_CHARS`. Check with `codex mcp list` and `/mcp`. Codex also
benefits from a short rules section in `~/.codex/AGENTS.md`; see
[docs/agent-rules.md](docs/agent-rules.md).

## Environment variables

All are optional.

| Variable | Default | Meaning |
|---|---|---|
| `QWEN_URL` | `http://127.0.0.1:8090` | HTTP base URL for `/v1/chat/completions`, `/health` and optional `/tokenize`. |
| `QWEN_MODEL` | unset | Sent as `model`. Unset: no `model` field, the server uses its loaded model (the stats line shows the name the server returns). |
| `QWEN_EFFORT` | `low` | Shared `reasoning_effort` for both tasks. Basalt 0.3.14 with Qwen4 accepts `none` or `off` to disable thinking. |
| `QWEN_DIGEST_EFFORT` | inherits `QWEN_EFFORT` | Overrides the shared level for `qrun`, `qdigest` and `qwen_digest`, including all chunks and final selection. |
| `QWEN_LOCATE_EFFORT` | inherits `QWEN_EFFORT` | Overrides the shared level for every `qlocate` and `qwen_locate` turn. |
| `QWEN_TIMEOUT_MS` | `300000` | Read timeout of one model request; `0` or a non-number means the default. |
| `QWEN_CHUNK_CHARS` | `60000` | `qdigest`: chunk size for map-reduce over large inputs. |
| `QWEN_MAX_CHARS` | `1500000` | For known files, `qdigest` divides this source budget equally, including space for IDs. Over budget, it keeps the start and end and reports gaps. Discovery uses this and `QWEN_CHUNK_CHARS` to bound the selected passages. |
| `QWEN_CALL_BUDGET_MS` | `600000` | Search budget in milliseconds for `qlocate` and `qwen_locate`. |
| `QWEN_MCP_CONCURRENCY` | `2` | MCP server: calls that may talk to the model at once. |
| `QWEN_TOOLS_ROOTS` | see below | Colon-separated directories that may be read; replaces the default roots. |
| `QWEN_TOOLS_ROOTS_EXTRA` | unset | Colon-separated directories added to the roots (default or `QWEN_TOOLS_ROOTS`). |
| `QWEN_START_HINT` | unset | Text added to "model server is not reachable" errors, telling the user how to start it (e.g. `systemctl --user start llama-server`). Agents are told not to start it themselves. |
| `QWEN_RG` | `rg` on `PATH` (the Nix build bakes in ripgrep's store path) | ripgrep binary for `qlocate` and `qdigest` discovery. |
| `QRUN_DIR` | `$TMPDIR/qrun` or `/tmp/qrun` | Shared directory for `qrun` logs and watch state. |
| `QRUN_MAX_LOG_BYTES` | `1073741824` | Total log budget in bytes across tags. Set to `0` to disable the byte limit and keep the 10-log limit per tag. |
| `QRUN_WATCH_AFTER` | `60` | Seconds from launch to the first scheduled assessment. All three watch settings take positive whole seconds. |
| `QRUN_WATCH_INTERVAL` | adaptive | Set a fixed number of seconds between assessments to override the 30, 120 or 300 second interval. |
| `QRUN_WATCH_LIMIT` | `600` | Seconds without observed progress before a mandatory alert. |
| `TMPDIR` | `/tmp` | Parent of the private `qrun` and `qdigest` directories. |
| `HTTP_PROXY` / `http_proxy` | unset | Used only when the direct connection to the model server is refused or unreachable, and only if the proxy is on this machine (sandbox proxies). A remote proxy is never used. |

### Allowed roots

Files are read only inside the allowed roots. When `QWEN_TOOLS_ROOTS` is unset,
the roots are:

- the working directory of the process at startup, unless it is `/`, `$HOME`,
  a directory above `$HOME`, a shared directory such as `/tmp` (sticky or
  writable by everyone), or a directory above the temporary directories
  (`/tmp/claude-<uid>`, `$TMPDIR`); it is also skipped when `HOME` is unset or
  empty. A skipped directory is named in `qwen_status` and the server's startup
  line. For `qdigest`/`qlocate` this is the directory you run them in; for
  `qwen-mcp` it is whatever directory the client starts the server in, so
  check `qwen_status` and set `QWEN_TOOLS_ROOTS_EXTRA` (or `QWEN_TOOLS_ROOTS`)
  if it is not your project;
- `/tmp/claude-<uid>`, if it exists and belongs to you (Claude Code's sandbox
  uses it as `TMPDIR`, so sandboxed `qrun` writes its logs there);
- `/tmp/qrun`.

Always added, whatever `QWEN_TOOLS_ROOTS` says: the private `qrun` log
directory (`$QRUN_DIR` or `$TMPDIR/qrun`) and `$TMPDIR/qdigest`, so the tools
can read their own output. These come from the environment of the process
itself: for `qwen-mcp` that is the MCP server's environment, which usually
differs from the agent's sandbox (an MCP server runs outside it). So when you
set `QWEN_TOOLS_ROOTS`, include the directory your agent's `qrun` writes to
(`/tmp/claude-$(id -u)` for Claude Code), or set the same `QRUN_DIR` for both.
`QWEN_TOOLS_ROOTS_EXTRA` is appended last. Nix users
who want `result -> /nix/store/...` links to work can add `/nix/store`:
a symlink from one allowed root into another is followed.

## Security model

The MCP server runs outside the agent's sandbox with your user's rights, so it
restricts itself:

- **Read-only.** It never writes files and runs no commands except `rg` with a
  fixed set of flags and `--no-config` for code search and document discovery.
  Builds and tests stay in the agent's own sandbox.
- **Beneath-root resolution.** Each root is opened once as a directory
  (`cap-std`); every file is opened relative to its root, and the kernel
  (`openat2` with `RESOLVE_BENEATH`) refuses to leave the root through `..` or
  symlinks. A symlink into another allowed root works: the path is resolved
  first and opened inside the root it lands in. A root itself must not be a
  symlink.
- **Check what was opened.** The file type is checked before opening, without
  following links, so FIFOs, sockets and devices are never opened. After
  opening, the descriptor's real path (`/proc/self/fd`) is checked again, so a
  link swapped in after the check (for example, to `.git/config`) is refused.
- **Deny lists** (case-insensitive): `.git/`, `.ssh/`, `.gnupg/`, `.aws/`,
  `.kube/`, `.docker/`, `secrets/`, `.env`/`*.env`/`.envrc` (but not
  `.env.example`), private keys (`id_rsa`, `id_ed25519`, ...), `*.pem`, `*.key`,
  `*.p12`, `*.tfstate`, `*.tfvars`, `wg*.conf`, `.netrc`, `.npmrc`, `.pypirc`,
  `.git-credentials`, `.mcp.json`, agent settings (`.claude/settings*`,
  `.codex/config*`), Claude Code and Codex credential files, and names like
  `*_token`, `secrets.yaml`, `api-key.txt`. Search results are re-checked path
  by path; the model's own glob cannot override the excludes.
- **`/tmp` rules.** In `/tmp`, files owned by another user and regular files
  with more than one hard link are refused, and so is anything under a
  `cc-daemon-*` directory (Claude Code internals).
- **Secret masking.** Before text reaches the model (and in search output),
  values that look like tokens are replaced: GitHub, OpenAI/Anthropic-style
  `sk-...`, AWS and Slack keys, private-key blocks (PEM, OpenSSH, PGP),
  `user:pass@` in URLs and assignments such as `token = ...`,
  `GITHUB_TOKEN=...` or `DB_PASSWORD: ...`
  (values of 8 characters or more). Masking is pattern-based and best-effort:
  keep real secrets outside the allowed roots.
- **Size limits.** For known files, `qdigest` reads at most the last 64 MiB,
  with line numbers still counted from the start. Discovery skips files
  larger than 4 MiB. In `qlocate`, `read` sees the last 16 MiB and keeps
  original line numbers. Earlier lines return an error. The `search` tool
  shows text only from the first 16 MiB of each file. Binary files (NUL
  bytes) and files whose skipped part is over 8 GiB are refused.
- **Private write directories.** `qrun` and `qdigest -` write only into a
  private directory (`0700`, owned by you, opened without following links);
  files are created exclusively with mode `0600`, and log rotation is a rename
  and a relative symlink (`last.log`) inside that directory. If the directory
  is a symlink, belongs to someone else or is writable by others, the command
  refuses and suggests setting `TMPDIR`.
- **Model output is data.** The prompts tell the model that file text is data,
  and the server's instructions tell the agent the same about the answers.

## Helper scripts

Package `agent-offload-scripts` (or `scripts/bin/`). None of them calls an LLM.
Run any of them with `--help` for details, except `chromium-quiet`, whose usage
is in its header comment.

| Command | What it does |
|---|---|
| `bwait` | Use [`--qrun ID`](#waiting-for-long-runs) for a progress alert (76) or completion. Other modes wait for a `.done` file (`--file`, `--code-file`), a log line (`--log L --until RE`, `--fail RE`), a PID (`--pid`), or a job started with `bwait start NAME -- cmd`. They return 0 on completion, 1 on job failure, 3 for a `--fail` match, 4 if the process vanished without a code, 75 on reaching `--max` (repeat the wait), 2 for bad arguments. |
| `rgs` | Windows of ±80 characters around each match, up to 10 matches per file and 40 in total, with a summary of omitted matches. Use `--per-file N --max N` for N occurrences in one file. |
| `gstat` | Like `git diff --stat`, but binary files (PNG snapshots and the like) are folded into one counter line. `gstat --show REV` for one commit. |
| `qps` | Process search (`qps PATTERN`, `qps -x NAME`) that leaves out your own wrapper, cuts lines to 160 characters and folds child processes into a counter. |
| `codex-final` | Extracts the final answer of `codex exec` from its log into `<log name without extension>.final.md` next to the log and prints its outline (`-q`: without the outline). Exit 1: no answer; 2: the run did not finish, the answer may be intermediate. |
| `chromium-quiet` | Filter for Chromium/Electron stderr noise; `CQ_UNIQUE=1` prints each distinct message once. |
| `docsync` | Offline helper for a Claude Docs ↔ local markdown loop: `scan`, `decode`, `ids`, `check`. Reads only local Claude Code session transcripts; never calls MCP. |
| `refdigest-check` | Checks whether a digest of reference files is fresh by the sha256 of its sources; `--stamp` writes the hashes. |

## Agent rules

[docs/agent-rules.md](docs/agent-rules.md) has paste-in sections for
`~/.claude/CLAUDE.md` and `~/.codex/AGENTS.md` that tell agents when to use
`qwen_digest`/`qwen_locate` and the helper scripts.

## Limitations

- Linux only (`/proc/self/fd`, `openat2`); the Nix packages are built for
  `x86_64-linux` and `aarch64-linux`.
- The client speaks plain HTTP/1.1 to `http://` URLs only: no TLS and no API
  key. It is meant for a server on localhost.
- Requests carry `reasoning_effort` and an `x-session-id` header (used by
  servers that keep a conversation in a slot); a server that rejects unknown
  fields will not work. `qlocate` needs tool calling (`tools`,
  `tool_choice: "auto"`).
- `qwen_status` calls `GET /health` and shows the fields `status`, `model`,
  `loaded` and `max_context` when the server returns them; a server without
  `/health` reports an error there even if chat works.
- The model can miss relevant text or misinterpret a genuine excerpt.
  Read the source yourself for reviews, decisions or security questions, or for
  text you are about to edit.
- Tested with one local OpenAI-compatible server serving a Qwen model; other
  OpenAI-compatible servers should work but have not been tested.

### Backend

Any local OpenAI-compatible chat-completions server should do. agent-offload
defaults to `http://127.0.0.1:8090`; set `QWEN_URL` to wherever your server
listens. With llama.cpp, start `llama-server` with a model that supports tool
calling and set `QWEN_URL=http://127.0.0.1:8080` (its default port).

## Development

```sh
cargo build --release
QWEN_RG="$(command -v rg)" cargo test --release   # unit tests, including secret-leak tests through the real rg
cargo clippy --release
BIN="$PWD/scripts/bin" bash scripts/tests/test-bwait.sh
BIN="$PWD/scripts/bin" bash scripts/tests/test-rgs.sh
nix build .#agent-offload .#agent-offload-scripts  # also runs the tests above
```

## License

MIT, see [LICENSE](LICENSE).
