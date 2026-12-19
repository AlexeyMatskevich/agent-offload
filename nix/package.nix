{ lib, rustPlatform, ripgrep }:

# One binary, the command is picked by the symlink name:
#   qrun      - run a command, keep its log, digest a failure with the local model
#   qdigest   - short answer about large files/logs, quotes checked against the file
#   qlocate   - read-only multi-step code search, places with quotes
#   qwen-mcp  - qdigest/qlocate as an MCP server (stdio) for Claude Code and Codex
rustPlatform.buildRustPackage {
  pname = "agent-offload";
  version = "0.2.0";

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [ ../Cargo.toml ../Cargo.lock ../src ../tests ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  # The rg path is baked in; QWEN_RG still overrides it.
  env.QWEN_RG_DEFAULT = "${ripgrep}/bin/rg";
  # The secret-leak test runs the real rg.
  nativeCheckInputs = [ ripgrep ];
  preCheck = ''
    export QWEN_RG=${ripgrep}/bin/rg
    export QWEN_TOOLS_ROOTS=$TMPDIR
  '';

  postInstall = ''
    for n in qrun qdigest qlocate qwen-mcp; do
      ln -s agent-offload $out/bin/$n
    done
  '';

  meta = {
    description = "Offload log digests and code search from coding agents to a local model (MCP server + CLI)";
    license = lib.licenses.mit;
    mainProgram = "agent-offload";
    platforms = lib.platforms.linux;
  };
}
