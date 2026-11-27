{
  description = "fff-bg — the fff file picker as a JSON-lines daemon";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      # Following nixpkgs keeps one evaluation for the whole flake.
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
      systems = [
        "aarch64-linux"
        "x86_64-linux"
      ];

      manifest = lib.importTOML ./Cargo.toml;

      # Everything below needs the same three things, so resolve them once per
      # system and hand the attrset to each output.
      #
      # rust-overlay is what makes rust-toolchain.toml authoritative rather than
      # decorative: the toolchain is resolved from that file, so the dev shell,
      # the check, and a developer's rustup cannot drift apart. flake.lock pins
      # when a toolchain is *resolved*; the file pins which version.
      scopeFor =
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
        in
        {
          inherit pkgs toolchain;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };
        };

      perSystem = f: lib.genAttrs systems (system: f (scopeFor system));

      # Kept as an attribute set rather than a derivation so the check can start
      # from the same recipe instead of overriding a built derivation's env.
      crateArgs =
        { pkgs, ... }:
        {
          pname = manifest.package.name;
          version = manifest.package.version;
          # gitTracked keeps target/ and stray scratch files out of the store.
          # It reads the git index, which a jj-colocated repo keeps updated, but
          # only as of the last jj command — snapshot before building a new file.
          src = lib.fileset.toSource {
            root = ./.;
            fileset = lib.fileset.gitTracked ./.;
          };
          cargoLock.lockFile = ./Cargo.lock;
          # lmdb-master-sys and libmimalloc-sys both compile vendored C with cc,
          # so a C toolchain is needed despite this crate being pure Rust.
          #
          # fff turns on git2's vendored-libgit2, which would build libgit2 from
          # source. nixpkgs' cargo-setup-hook exports LIBGIT2_NO_VENDOR=1, which
          # overrides that and demands a system libgit2 instead — and nixpkgs
          # ships 1.9.7, the exact version libgit2-sys 0.18.8 wants. So the
          # dependency just has to be declared; overriding the hook is not
          # needed, and the system route avoids a second copy of libgit2 in the
          # closure.
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.libgit2 ];
          strictDeps = true;
        };
    in
    {
      packages = perSystem (
        scope:
        let
          inherit (scope) rustPlatform;
        in
        {
          default = rustPlatform.buildRustPackage (crateArgs scope);
          # The resolved toolchain, for a caller who wants clippy or rustfmt
          # without importing rust-overlay as well.
          inherit (scope) toolchain;
        }
      );

      # `nix flake check` compiles the crate and runs its tests in the sandbox,
      # then applies the same gate prek applies on the host.
      checks = perSystem (
        scope:
        let
          inherit (scope) rustPlatform;
        in
        {
          default = rustPlatform.buildRustPackage (
            (crateArgs scope)
            // {
              pname = "${manifest.package.name}-check";
              # clippy and rustfmt arrive as part of the toolchain, which lists
              # them in rust-toolchain.toml's `components`.
              nativeCheckInputs = [ scope.toolchain ];
              # Both are gates, so they only print on failure: a green check run
              # shows no evidence they ran. `nix log` shows clippy's
              # "Finished dev profile" line after cargo test's output.
              postCheck = ''
                cargo fmt --all --check
                cargo clippy --all-targets -- -D warnings
              '';
            }
          );
        }
      );

      devShells = perSystem (
        scope:
        let
          inherit (scope) pkgs toolchain;
        in
        {
          default = pkgs.mkShell {
            packages = [
              toolchain
              # Same hook runner the git hook calls, so a Nix developer runs the
              # identical lint locally.
              pkgs.prek
              pkgs.nixfmt
            ];
          };
        }
      );

      # `nix fmt` — the flake and prek.toml get no formatting coverage from
      # prek itself, which has no Nix formatter configured.
      formatter = perSystem (scope: scope.pkgs.nixfmt);
    };
}
