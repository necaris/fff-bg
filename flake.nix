{
  description = "fff-bg — the fff file picker as a JSON-lines daemon";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      lib = nixpkgs.lib;
      systems = [ "aarch64-linux" ];
      manifest = lib.importTOML ./Cargo.toml;
      # Imported once per system; every output below reads it from here.
      pkgsBySystem = lib.genAttrs systems (
        system:
        import nixpkgs {
          inherit system;
          overlays = [ rust-overlay.overlays.default ];
        }
      );
      # The package and toolchain are built once per system; every output that
      # needs them shares the same evaluation. `packages.default` and
      # `checks.default` are therefore the same derivation, as they should be.
      shared = lib.genAttrs systems (
        system:
        let
          pkgs = pkgsBySystem.${system};
          toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
          # `makeRustPlatform` is required to build against the custom toolchain
          # from rust-toolchain.toml; plain `buildRustPackage` would silently
          # use nixpkgs' default rustc.
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };
          package = rustPlatform.buildRustPackage {
            pname = manifest.package.name;
            version = manifest.package.version;
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            # lmdb-master-sys and libmimalloc-sys both compile vendored C with cc
            nativeBuildInputs = [ pkgs.pkg-config ];
            # fff turns on git2's vendored-libgit2, which would build libgit2 from
            # source -- nixpkgs' cargo-setup-hook overrides this and ships a compatible
            # version, so we need to declare the dependency
            buildInputs = [ pkgs.libgit2 ];
            strictDeps = true;
            meta.license = lib.licenses.mit;
            postCheck = ''
              cargo fmt --all --check
              cargo clippy --all-targets -- -D warnings
            '';
          };
        in
        {
          inherit pkgs toolchain package;
        }
      );
      perSystem = f: lib.genAttrs systems (system: f shared.${system});
    in
    {
      packages = perSystem (o: {
        default = o.package;
        toolchain = o.toolchain;
      });

      checks = perSystem (o: {
        default = o.package;
      });

      devShells = perSystem (o: {
        default = o.pkgs.mkShell {
          packages = [
            o.toolchain
            o.pkgs.prek
            o.pkgs.nixfmt
          ];
        };
      });

      formatter = perSystem (o: o.pkgs.nixfmt);
    };
}
