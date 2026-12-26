{
  description = "Offload log digests and code search from coding agents (Claude Code, Codex) to a fast local model, plus small non-LLM helpers that keep tool output short";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" "aarch64-darwin" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;

      # The overlay builds with the consumer's nixpkgs, so no second nixpkgs
      # ends up in the closure.
      overlay = final: prev: {
        agent-offload = final.callPackage ./nix/package.nix { };
        agent-offload-scripts = final.callPackage ./nix/scripts.nix { };
      };
    in
    {
      overlays.default = overlay;

      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          agent-offload = pkgs.callPackage ./nix/package.nix { };
          agent-offload-scripts = pkgs.callPackage ./nix/scripts.nix { };
          default = self.packages.${system}.agent-offload;
        }
      );

      checks = forAllSystems (system: {
        inherit (self.packages.${system}) agent-offload agent-offload-scripts;
      });
    };
}
