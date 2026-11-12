# hippo2: the package, a NixOS module that runs `hippo2 serve`, and checks
# (tests, clippy with warnings denied, the module evaluating).
{
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      each = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
      source = nixpkgs.lib.fileset.toSource {
        root = ./.;
        fileset = nixpkgs.lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
          ./src
        ];
      };
    in
    {
      packages = each (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "hippo2";
          version = (nixpkgs.lib.importTOML ./Cargo.toml).package.version;
          src = source;
          cargoLock.lockFile = ./Cargo.lock;
          # nixpkgs' cargo hook links the system SQLite (LIBSQLITE3_SYS_USE_PKG_CONFIG)
          # rather than the copy rusqlite bundles; nixpkgs' SQLite has FTS5.
          nativeBuildInputs = [ pkgs.pkg-config ];
          buildInputs = [ pkgs.sqlite ];
          # The time tests need the zone database, which the build sandbox lacks.
          preCheck = "export TZDIR=${pkgs.tzdata}/share/zoneinfo";
          meta = {
            description = "Memory daemon: every harness conversation verbatim in SQLite FTS5, read over MCP";
            license = nixpkgs.lib.licenses.asl20;
            mainProgram = "hippo2";
          };
        };
      });

      nixosModules.default = import ./nix/module.nix self;

      checks = each (pkgs: {
        package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
        clippy = self.packages.${pkgs.stdenv.hostPlatform.system}.default.overrideAttrs (old: {
          pname = "hippo2-clippy";
          nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.clippy ];
          buildPhase = "cargo clippy --release --all-targets --offline -- -D warnings";
          doCheck = false;
          installPhase = "touch $out";
        });
        module =
          (nixpkgs.lib.nixosSystem {
            inherit (pkgs.stdenv.hostPlatform) system;
            modules = [
              self.nixosModules.default
              {
                fileSystems."/" = {
                  device = "none";
                  fsType = "tmpfs";
                };
                services.hippo2 = {
                  enable = true;
                  user = "alice";
                  readers = [ "alice" ];
                };
                users.users.alice.isNormalUser = true;
                boot.loader.grub.enable = false;
                system.stateVersion = "26.05";
              }
            ];
          }).config.system.build.toplevel;
      });

      formatter = each (pkgs: pkgs.nixfmt);
    };
}
