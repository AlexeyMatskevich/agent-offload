{ lib, rustPlatform, ripgrep }:

# One binary, the command is picked by the symlink name:
#   run-summary - run a command, keep its log, print diagnostics and digest failures
#   ask-files   - short answer about large files/logs, excerpts selected by ID
#   trace-code  - read-only multi-step code search, places with quotes
#   offload-mcp - ask-files and trace-code as an MCP server (stdio) for Claude Code and Codex
rustPlatform.buildRustPackage {
  pname = "agent-offload";
  version = "0.5.0";

  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [ ../Cargo.toml ../Cargo.lock ../src ../tests ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  # The rg path is baked in; OFFLOAD_RG still overrides it.
  env.OFFLOAD_RG_DEFAULT = "${ripgrep}/bin/rg";
  # The secret-leak test runs the real rg.
  nativeCheckInputs = [ ripgrep ];
  preCheck = ''
    export OFFLOAD_RG=${ripgrep}/bin/rg
    export OFFLOAD_ROOTS=$TMPDIR
  '';

  postInstall = ''
    # The second line holds the names used before 0.3.
    for n in run-summary ask-files trace-code offload-mcp \
             qrun qdigest qlocate qwen-mcp; do
      ln -s agent-offload $out/bin/$n
    done
  '';

  meta = {
    description = "Offload log digests and code search from coding agents to a local model (MCP server + CLI)";
    license = lib.licenses.mit;
    mainProgram = "agent-offload";
    platforms = lib.platforms.linux ++ [ "aarch64-darwin" ];
  };
}
