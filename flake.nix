{
  description = "evp — record terminal sessions from VHS-style .tape scripts into GIFs or SVGs";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };

    # Keep Ghostty's own nixpkgs/Zig 0.17 toolchain so libghostty-vt builds
    # reproducibly and can hit ghostty.cachix.org when enabled.
    ghostty.url = "github:ghostty-org/ghostty/58deb5fb92503433c9da25047f9e7932b0ef1a2c";
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      ghostty,
    }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
      ];

      forAllSystems =
        f:
        nixpkgs.lib.genAttrs supportedSystems (
          system:
          let
            pkgs = import nixpkgs {
              inherit system;
              overlays = [ (import rust-overlay) ];
            };
            rustToolchain = pkgs.rust-bin.stable."1.100.1".default.override {
              extensions = [
                "clippy"
                "rustfmt"
                "rust-src"
              ];
            };
            rustPlatform = pkgs.makeRustPlatform {
              cargo = rustToolchain;
              rustc = rustToolchain;
            };
            libghostty-vt = ghostty.packages.${system}.libghostty-vt;
          in
          f {
            inherit
              system
              pkgs
              rustToolchain
              rustPlatform
              libghostty-vt
              ;
          }
        );
    in
    {
      packages = forAllSystems (
        {
          pkgs,
          rustPlatform,
          libghostty-vt,
          ...
        }:
        let
          evp = pkgs.callPackage ./nix/package.nix {
            inherit rustPlatform libghostty-vt;
            gitRev = self.shortRev or self.dirtyShortRev or "unknown";
          };
        in
        {
          inherit evp libghostty-vt;
          default = evp;
        }
      );

      apps = forAllSystems (
        { system, ... }:
        {
          default = {
            type = "app";
            program = "${self.packages.${system}.evp}/bin/evp";
            meta.description = "Run a VHS-format tape and produce demo GIFs or SVGs";
          };
        }
      );

      devShells = forAllSystems (
        {
          pkgs,
          rustToolchain,
          libghostty-vt,
          ...
        }:
        {
          default = pkgs.mkShell {
            packages = [
              rustToolchain
              pkgs.pkg-config
              pkgs.rust-analyzer
              libghostty-vt
            ];

            shellHook = ''
              if [ ! -e assets/libghostty/lib/libghostty-vt.a ]; then
                mkdir -p assets/libghostty/lib assets/libghostty/include assets/libghostty/share/pkgconfig
                ln -sf "${libghostty-vt.dev}/lib/libghostty-vt.a" assets/libghostty/lib/libghostty-vt.a
                ln -sfn "${libghostty-vt.dev}/include/ghostty" assets/libghostty/include/ghostty
                ln -sf "${libghostty-vt.dev}/lib/pkgconfig/libghostty-vt-static.pc" assets/libghostty/share/pkgconfig/libghostty-vt-static.pc
                echo "evp devShell: linked libghostty-vt into assets/libghostty"
              fi
            '';
          };
        }
      );

      overlays.default = final: _prev: {
        evp = self.packages.${final.stdenv.hostPlatform.system}.evp;
      };

      formatter = forAllSystems ({ pkgs, ... }: pkgs.nixfmt);

      checks = forAllSystems (
        { system, ... }:
        {
          evp = self.packages.${system}.evp;
        }
      );
    };
}
