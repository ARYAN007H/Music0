{
  description = "Music0 — Material 3 music player for a local library and online streaming";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forAllSystems (system: {
        music0 = nixpkgs.legacyPackages.${system}.callPackage ./packaging/nix/music0.nix { };
        default = self.packages.${system}.music0;
      });

      overlays.default = final: _prev: {
        music0 = final.callPackage ./packaging/nix/music0.nix { };
      };
    };
}
