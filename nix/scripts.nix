{ lib, stdenvNoCC, makeWrapper, bash, nodejs_24, gawk, ripgrep, git, procps, coreutils, gnugrep, gnused, findutils, util-linux, diffutils, iconv }:

# Small non-LLM helpers for coding agents (Claude Code, Codex) that keep tool output short.
#   bwait            - blocking wait for a run started elsewhere (.done file, log line, PID) with a summary
#   rgs              - markdown search with a +-80 character window and limits instead of whole paragraphs
#   gstat            - changed files, binaries (PNG) folded into a count
#   find-process     - process search without its own wrapper, lines cut
#   codex-final      - the final answer of `codex exec` from its log into a separate file
#   chromium-quiet   - filter for Electron/Chromium stderr noise
#   docsync          - offline helper for the md <-> Claude Docs loop (reads the transcript, never calls MCP)
#   refdigest-check  - freshness of a reference digest by sha256 of its sources
let
  runtimePath = lib.makeBinPath [ coreutils gnugrep gnused gawk findutils diffutils util-linux procps git ripgrep nodejs_24 ];
in
stdenvNoCC.mkDerivation {
  pname = "agent-offload-scripts";
  version = "0.3.0";

  src = lib.fileset.toSource {
    root = ../scripts;
    fileset = lib.fileset.unions [ ../scripts/bin ../scripts/tests ];
  };

  nativeBuildInputs = [ makeWrapper ];
  buildInputs = [ bash nodejs_24 gawk ];
  nativeInstallCheckInputs = [ bash nodejs_24 ripgrep coreutils procps util-linux iconv ];  # iconv: the rgs test

  dontConfigure = true;
  dontBuild = true;

  installPhase = ''
    runHook preInstall
    install -Dm755 -t $out/bin bin/*
    patchShebangs --host $out/bin
    for f in $out/bin/*; do
      wrapProgram "$f" --prefix PATH : ${runtimePath}
    done
    ln -s find-process $out/bin/qps  # the name used before 0.2
    runHook postInstall
  '';

  # Syntax of every script, then the bwait/rgs tests on the installed copies.
  doInstallCheck = true;
  installCheckPhase = ''
    runHook preInstallCheck
    for f in bin/*; do
      case "$(head -1 "$f")" in
        *node*) node --check "$f" ;;
        *bash*) bash -n "$f" ;;
      esac
    done
    export HOME=$TMPDIR
    BIN=$out/bin bash tests/test-bwait.sh
    BIN=$out/bin bash tests/test-rgs.sh
    runHook postInstallCheck
  '';

  meta = {
    description = "Small non-LLM helpers that keep agent tool output short";
    platforms = lib.platforms.linux ++ [ "aarch64-darwin" ];
  };
}
