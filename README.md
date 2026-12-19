# agent-offload

Offload the bulk reading of coding agents (Claude Code, Codex) to a fast local
model, plus a few small non-LLM helpers that keep tool output short.

Large logs and multi-step code searches eat the context of an expensive agent.
`agent-offload` lets a small local model do that reading and return a short
answer. The model is served by a local OpenAI-compatible server (for example
llama.cpp's `llama-server` with a Qwen model, see [Backend](#backend)). Every answer
item carries a quote `file:line — "fragment"`, and each quote is checked
against the file before the agent sees it, so the agent can rely on verified pointers instead of trusting the small
model's summary.

Only two jobs are delegated, because reviewing real agent sessions showed that
they are worth it: running checks while keeping their logs, and multi-step
code search. Summaries of reviews, diffs or specifications are not offered: a
small model retells them with losses, and the agent needs the verbatim text
there anyway.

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

One Rust binary, `agent-offload`; the command is picked by the name of the
symlink it is started through (or by the first argument:
`agent-offload run|digest|locate|mcp`).

```
qrun [--tag NAME] [--question "question"] [--digest|--no-digest] [--timeout SEC] [--tail N] -- command [args]
qdigest [--lines N] "question" file... | -
qlocate [--root DIR] [--steps N] "what to find" [subdirs...]
qwen-mcp            # MCP server (stdio): qwen_digest, qwen_locate, qwen_status
```

### qrun

Runs a command, waits for it, writes all output to a log and prints a short
summary: exit code, time, test-runner summary lines (node:test, vitest, jest,
playwright, mocha, pytest, cargo, tsc) and error lines that were not in the
previous run with the same tag. If the command failed (or `--digest` is given),
the local model reads the log and answers with `log:line` quotes checked
against the file; `--no-digest` skips that.

- A single string after `--` is run with `bash -o pipefail -c`.
- `--question` (`-q`) replaces the default question ("why did the command fail?").
- The command's stdin is `/dev/null`: interactive prompts get end of input.
- `--timeout SEC` (whole seconds, at most 604800) sends TERM to the whole
  process group, then KILL to the group if anything in it is still running
  after 5 s, and exits with 124. `--tail N` also prints the last N lines.
- Exit code: the command's own; 128+N if it was killed by signal N, 124 on
  timeout, 127 if it could not start, 2 on bad arguments (including a
  non-numeric `--timeout` or `--tail`) or an unusable log directory.
- Logs: `$QRUN_DIR/<tag>/` (default `$TMPDIR/qrun/<tag>/`, or `/tmp/qrun/<tag>/`
  without `TMPDIR`), at most 10 timestamped logs per tag; `last.log` and
  `prev.log` are symlinks to the latest two. Without `--tag`, the tag is the
  first words of the command plus a short hash of the working directory and
  the full command.

### qdigest

Answers a question about one or more large files (or stdin, saved to a private
temp file with `-`) in at most N lines (`--lines`/`-n`, default 20). Raw files
stay on disk. Exit code: 0 ok, 3 some quotes were not verified, 69 the model
server is not reachable, 2 bad arguments (including a non-numeric `--lines`)
or a path that may not be read, 1 other errors.

### qlocate

Read-only multi-step code search. The model calls three tools inside the root
(default: the current directory): `search` (ripgrep), `read` (numbered line
ranges) and `list` (files, respecting `.gitignore`), for at most `--steps`
turns (default 8). It returns a list of places `path:line — "fragment" — role`
(the model is asked for at most 15), each quote checked against the file.
Exit codes as for `qdigest` (a non-numeric `--steps` or a root that may not
be read gives 2).

### Quote checks

Each quote in an answer is marked:

- `[✓]` the fragment is on the cited line (or within the cited range)
  verbatim; `[✓ across line break]` it is verbatim but wraps over adjacent
  lines;
- `[≈ line N]` the fragment is verbatim, but on another line nearby (up to
  3 lines away);
- `[✗ ...]` not verified: file not found or not readable, quote shorter than
  10 characters, a bad line number or one past the end of the file, a line in
  the unread start of a very large file, or text not in the file (or found
  only on a distant line, which the mark names).

Text is compared after collapsing whitespace, removing terminal colours and
masking secrets, the same way the model saw it. A range wider than 20 lines
is checked against its first line only. Marks the model wrote itself are
removed before checking. Agents should rely on `[✓]` items and check the
others themselves.

`qdigest` answers end with the quote statistics, the line ranges that were not
read (if a file was too large) and the paths of the raw files. `qlocate`
answers end with the quote statistics; their header line says when the search
was cut short by `QWEN_CALL_BUDGET_MS`.

### MCP server (`qwen-mcp`)

JSON-RPC 2.0 over stdio, one message per line (protocol versions 2025-11-25,
2025-06-18 and 2024-11-05; batches are not supported). Tools:

| Tool | Arguments | What it does |
|---|---|---|
| `qwen_digest` | `question`, `paths` (absolute), `max_lines` (3-60, default 20) | `qdigest` on files inside the allowed roots |
| `qwen_locate` | `question`, `root` (absolute), `paths` (subdirectories to try first), `max_steps` (2-15, default 8) | `qlocate` in `root` |
| `qwen_status` | none | model server health and the allowed roots |

The tools are annotated `readOnlyHint: true` and carry
`_meta["anthropic/alwaysLoad"]`; the server's `instructions` tell the agent
when to use them and how to read the quote marks.

- At most `QWEN_MCP_CONCURRENCY` (default 2) calls talk to the model at once;
  the others wait up to 90 s, then return a "busy" error.
- `qwen_locate` stops at `QWEN_CALL_BUDGET_MS` (default 100 s) and returns what
  it has found, marked as possibly incomplete.
- `notifications/cancelled` stops a running call: a model request in flight
  is dropped within about a quarter of a second and its slot is freed. When
  stdin closes, running calls are cancelled the same way and the server exits
  within about 5 s.
- The server never runs builds or tests. The agent runs them itself (for
  example with `qrun --no-digest` inside its sandbox) and passes the log path
  to `qwen_digest`.

## Install

You need a local OpenAI-compatible chat-completions server with tool calling
(for `qlocate`/`qwen_locate`), reachable over plain `http://`. The default
address is `http://127.0.0.1:8090`; set `QWEN_URL` for another one (for
example `http://127.0.0.1:8080` for llama.cpp's `llama-server`). `ripgrep`
must be installed for `qlocate`.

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
this machine (`localhost`, `127.0.0.0/8`, `::1`). Otherwise run
`qrun --no-digest -- <command>` and pass the printed log path to the
`qwen_digest` tool; the error messages say this too.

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
large input, then a final one and maybe a repair request), each allowed up to
`QWEN_TIMEOUT_MS`, and it may first wait up to 90 s for a free slot. For very
large inputs or a busy server, raise it (for example to 600) or lower
`QWEN_MAX_CHARS`. Check with `codex mcp list` and `/mcp`. Codex also
benefits from a short rules section in `~/.codex/AGENTS.md`; see
[docs/agent-rules.md](docs/agent-rules.md).

## Environment variables

All are optional.

| Variable | Default | Meaning |
|---|---|---|
| `QWEN_URL` | `http://127.0.0.1:8090` | Model server base URL; only `http://`. `/v1/chat/completions` and `/health` are appended. |
| `QWEN_MODEL` | unset | Sent as `model`. Unset: no `model` field, the server uses its loaded model (the stats line shows the name the server returns). |
| `QWEN_EFFORT` | `none` | Sent verbatim as `reasoning_effort`; which values are accepted depends on your server. |
| `QWEN_TIMEOUT_MS` | `300000` | Read timeout of one model request; `0` or a non-number means the default. |
| `QWEN_CHUNK_CHARS` | `60000` | `qdigest`: chunk size for map-reduce over large inputs. |
| `QWEN_MAX_CHARS` | `1500000` | `qdigest`: total characters read; beyond that the start and end are kept and the skipped line ranges are named in the answer. |
| `QWEN_CALL_BUDGET_MS` | `100000` | `qlocate`: time budget, after which it answers with what it has. |
| `QWEN_MCP_CONCURRENCY` | `2` | MCP server: calls that may talk to the model at once. |
| `QWEN_TOOLS_ROOTS` | see below | Colon-separated directories that may be read; replaces the default roots. |
| `QWEN_TOOLS_ROOTS_EXTRA` | unset | Colon-separated directories added to the roots (default or `QWEN_TOOLS_ROOTS`). |
| `QWEN_START_HINT` | unset | Text added to "model server is not reachable" errors, telling the user how to start it (e.g. `systemctl --user start llama-server`). Agents are told not to start it themselves. |
| `QWEN_RG` | `rg` on `PATH` (the Nix build bakes in ripgrep's store path) | ripgrep binary for `qlocate`. |
| `QRUN_DIR` | `$TMPDIR/qrun` or `/tmp/qrun` | `qrun` log directory. |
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
  fixed set of flags and `--no-config` (inside `qwen_locate`). Builds and tests
  stay in the agent's own sandbox.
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
- **Size limits.** At most the last 64 MiB of a file are read, with line
  numbers still counted from the start. `qlocate` reads less: its `read` tool
  sees the last 16 MiB (numbered from the start of the file; earlier lines are
  refused with an error), and its `search` results show text only from the
  first 16 MiB of each file. Binary files (NUL bytes) and files whose
  skipped part is over 8 GiB are refused.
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
| `bwait` | Blocking wait for a run started elsewhere: a `.done` file (`--file`, `--code-file`), a log line (`--log L --until RE`, `--fail RE`), a PID (`--pid`), or a job started with `bwait start NAME -- cmd`. Prints a short summary. Exit codes: 0 done, 1 job failed, 3 `--fail` matched, 4 process vanished without a code, 75 `--max` reached (run the same command again), 2 bad arguments. |
| `rgs` | `rg` for markdown and other long-line text: ±80 characters around each match, up to 10 matches per file and 40 in total, and a summary line saying how many were not shown. `--per-file N` for every occurrence in one file. |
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
- The local model is weaker than the agent. Quotes are verified; conclusions
  are not. Do not use it for reviews, decisions or security questions, or for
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

Agent-facing strings are English; code comments are in Russian.

## License

MIT, see [LICENSE](LICENSE).
