# acta: the package, a NixOS module that runs `acta serve`, and checks
# (tests, clippy with warnings denied, and the module evaluating).
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    {
      self,
      nixpkgs,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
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
      single = {
        enable = true;
        user = "alice";
        readers = [ "alice" ];
      };
      evaluate =
        pkgs: extra:
        nixpkgs.lib.nixosSystem {
          inherit (pkgs.stdenv.hostPlatform) system;
          modules = [
            self.nixosModules.default
            {
              fileSystems."/" = {
                device = "none";
                fsType = "tmpfs";
              };
              users.users.alice.isNormalUser = true;
              boot.loader.grub.enable = false;
              system.stateVersion = "26.05";
            }
            extra
          ];
        };
    in
    {
      packages = each (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "acta";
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
            mainProgram = "acta";
          };
        };
      });

      nixosModules.default = import ./nix/module.nix self;

      checks = each (
        pkgs:
        {
          package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
          clippy = self.packages.${pkgs.stdenv.hostPlatform.system}.default.overrideAttrs (old: {
            pname = "acta-clippy";
            nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.clippy ];
            buildPhase = "cargo clippy --release --all-targets --offline -- -D warnings";
            doCheck = false;
            installPhase = "touch $out";
          });
        }
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # The single-instance configuration, with only the top-level options.
          module = (evaluate pkgs { services.acta = single; }).config.system.build.toplevel;
          # Two instances, for bob and for grace, share nothing.
          instances =
            let
              system = evaluate pkgs {
                services.acta.instances = {
                  alpha = {
                    enable = true;
                    user = "bob";
                    readers = [ "bob" ];
                  };
                  beta = {
                    enable = true;
                    user = "grace";
                    readers = [ "grace" ];
                    libriCoreSocket = "/run/beta/client.sock";
                    extraReadWritePaths = [ "/srv/beta" ];
                  };
                };
                users.users.bob.isNormalUser = true;
                users.users.grace.isNormalUser = true;
              };
              services = system.config.systemd.services;
              alpha = services.acta-alpha;
              beta = services.acta-beta;
              wrapper = name: system.config.services.acta.instances.${name}.finalPackage;
              home = s: s.environment.ACTA_HOME;
              rw = s: s.serviceConfig.ReadWritePaths;
              checked =
                assert alpha.serviceConfig.User != beta.serviceConfig.User;
                assert alpha.serviceConfig.Group != beta.serviceConfig.Group;
                assert home alpha == "/var/lib/acta-alpha";
                assert home beta == "/var/lib/acta-beta";
                assert nixpkgs.lib.intersectLists (rw alpha) (rw beta) == [ ];
                assert !(services ? acta);
                assert beta.environment.ACTA_LIBRI_CORE_SOCKET == "/run/beta/client.sock";
                assert !(alpha.environment ? ACTA_LIBRI_CORE_SOCKET);
                # Only the top-level instance installs a system-wide `acta`.
                assert !(builtins.elem (wrapper "beta") system.config.environment.systemPackages);
                # A named instance reads no shared Libri store unless it names one.
                assert nixpkgs.lib.hasInfix "libri" alpha.environment.ACTA_OFF;
                assert !(alpha.environment ? ACTA_LIBRI_CONFIG);
                system.config.system.build.toplevel;
            in
            # The wrapper forces its own ACTA_HOME, so a reader's environment cannot cross over.
            pkgs.runCommand "instances-check" { } ''
              grep -qx "export ACTA_HOME='/var/lib/acta-beta'" ${wrapper "beta"}/bin/acta
              grep -qx "export ACTA_HOME='/var/lib/acta-alpha'" ${wrapper "alpha"}/bin/acta
              test -e ${checked}
              touch $out
            '';
          # The single instance beside one more: the two services stay apart.
          legacy-and-instance =
            let
              system = evaluate pkgs {
                services.acta = single // {
                  instances.beta = {
                    enable = true;
                    user = "grace";
                  };
                };
                users.users.grace.isNormalUser = true;
              };
              services = system.config.systemd.services;
            in
            assert services.acta.environment.ACTA_HOME == "/var/lib/acta";
            assert services.acta-beta.environment.ACTA_HOME == "/var/lib/acta-beta";
            assert services.acta.serviceConfig.User == "alice";
            system.config.system.build.toplevel;
          # Each collision is refused by this module's own assertion (their
          # messages start "services.acta:"; another module's cannot pass for it).
          collisions-refused =
            let
              refused =
                module: extra:
                let
                  failed = nixpkgs.lib.filter (
                    a: !a.assertion && nixpkgs.lib.hasPrefix "services.acta:" a.message
                  ) (evaluate pkgs { services.acta = module // extra; }).config.assertions;
                in
                failed != [ ];
              beta = extra: {
                instances.beta = {
                  enable = true;
                  user = "grace";
                  group = "acta-beta";
                }
                // extra;
              };
              two = a: b: {
                instances = {
                  a = {
                    enable = true;
                    user = "alice";
                  }
                  // a;
                  b = {
                    enable = true;
                    user = "grace";
                  }
                  // b;
                };
              };
            in
            # Beside the top-level instance (user alice, group acta).
            assert refused single (beta {
              dataDir = "/var/lib/acta";
            });
            assert refused single (beta {
              group = "acta";
            });
            assert refused single (beta {
              user = "alice";
            });
            assert refused single (beta {
              dataDir = "/var/lib/acta/sub";
            });
            assert refused single (beta {
              extraReadWritePaths = [ "/var/lib/acta" ];
            });
            assert refused single (beta {
              extraReadWritePaths = [ "/var/lib" ];
            });
            assert refused single (beta {
              libriCoreTokenFile = "relative";
            });
            assert refused single (beta {
              extraEnvironment.ACTA_HOME = "/elsewhere";
            });
            assert refused single {
              instances."Bad Name" = {
                enable = true;
                user = "grace";
              };
            };
            # Between named instances.
            assert refused { } (two { dataDir = "/var/lib/x"; } { dataDir = "/var/lib/x/"; });
            assert refused { } (two { dataDir = "/var/lib/x"; } { dataDir = "/var/lib/x/y"; });
            assert refused { } (two { group = "g"; } { group = "g"; });
            assert refused { } (two { } { user = "alice"; });
            assert refused { } (two { extraReadWritePaths = [ "/var/lib/acta-b" ]; } { });
            # Whole components: /var/lib/x and /var/lib/xy are apart.
            assert !refused { } (two { dataDir = "/var/lib/x"; } { dataDir = "/var/lib/xy"; });
            pkgs.runCommand "collisions-refused" { } "touch $out";
        }
      );

      formatter = each (pkgs: pkgs.nixfmt);
    };
}
