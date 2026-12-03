{
  description = "Property development environment and native CLI";
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };
  outputs = {self, nixpkgs, rust-overlay, ...}: let
    systems = ["aarch64-darwin" "aarch64-linux" "x86_64-linux"];
    # Shared App Kit crates must resolve to one tagged Git source.
    kitSources = nixpkgs.lib.unique (
      map (package: package.source or "") (
        builtins.filter
          (package: builtins.elem package.name ["ha-app-ui" "ha-app-kit-ha" "ha-app-kit-runtime"])
          (builtins.fromTOML (builtins.readFile ./Cargo.lock)).package
      )
    );
    cargoLockFile =
      assert nixpkgs.lib.assertMsg (
        builtins.length kitSources <= 1
        && builtins.all
          (source: builtins.match "git[+]https://github[.]com/jessfraz/ha-app-kit[?]tag=v[0-9]+[.][0-9]+[.][0-9]+(-[0-9A-Za-z.-]+)?#[0-9a-f]{40}" source != null)
          kitSources
      ) "App Kit crates must use one tagged release from github.com/jessfraz/ha-app-kit.";
      ./Cargo.lock;
    eachSystem = nixpkgs.lib.genAttrs systems;
    pkgsFor = system: import nixpkgs {
      inherit system;
      overlays = [(import rust-overlay)];
    };
  in {
    devShells = eachSystem (system: let pkgs = pkgsFor system; in {
      default = pkgs.mkShell ({
        packages = with pkgs; [
          (rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
          python314 uv cmake pkg-config sqlite jq just cargo-deny
          actionlint shellcheck nodejs
        ];
      } // pkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
        # Playwright's greenlet wheel links the C++ runtime through Nix Python.
        LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath [pkgs.stdenv.cc.cc.lib];
      });
    });
    packages = eachSystem (system: let
      pkgs = pkgsFor system;
      toolchain = pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
      platform = pkgs.makeRustPlatform {cargo = toolchain; rustc = toolchain;};
      cli = platform.buildRustPackage {
        pname = "ha-property";
        version = (builtins.fromTOML (builtins.readFile ./Cargo.toml)).package.version;
        src = pkgs.lib.cleanSource ./.;
        cargoLock = {
          lockFile = cargoLockFile;
          allowBuiltinFetchGit = true;
          outputHashes."sqlx-0.9.0" = "sha256-kLvUfUy6vmL9LYU7nzHv+iB6cIJm2CjDf9Yo6wpWrWg=";
        };
        cargoBuildFlags = ["--bin" "ha-property"];
        cargoTestFlags = ["--test" "cli"];
        __darwinAllowLocalNetworking = true;
        nativeBuildInputs = [pkgs.pkg-config pkgs.cmake];
        buildInputs = [pkgs.aws-lc pkgs.sqlite];
        meta = {mainProgram = "ha-property"; license = pkgs.lib.licenses.mit; platforms = systems;};
      };
    in {ha-property = cli; default = cli;});
    apps = eachSystem (system: let app = {
      type = "app";
      meta.description = "Property tax ledger client";
      program = "${self.packages.${system}.ha-property}/bin/ha-property";
    }; in {ha-property = app; default = app;});
  };
}
