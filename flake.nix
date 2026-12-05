# hippo2: the package, a NixOS module that runs `hippo2 serve`, and checks
# (tests, clippy with warnings denied, the module evaluating, and the Libri
# core's log read once over a read credential).
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    # The Libri core, whose log hippo2 reads, for checks.core-log alone.
    libri = {
      url = "git+https://github.com/dycli/libri";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      libri,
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

      checks = each (
        pkgs:
        {
          package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
          clippy = self.packages.${pkgs.stdenv.hostPlatform.system}.default.overrideAttrs (old: {
            pname = "hippo2-clippy";
            nativeBuildInputs = old.nativeBuildInputs ++ [ pkgs.clippy ];
            buildPhase = "cargo clippy --release --all-targets --offline -- -D warnings";
            doCheck = false;
            installPhase = "touch $out";
          });
        }
        // nixpkgs.lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          # The single-instance configuration, with only the top-level options.
          module = (evaluate pkgs { services.hippo2 = single; }).config.system.build.toplevel;
          # Two instances, for bob and for grace, share nothing.
          instances =
            let
              system = evaluate pkgs {
                services.hippo2.instances = {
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
              alpha = services.hippo2-alpha;
              beta = services.hippo2-beta;
              wrapper = name: system.config.services.hippo2.instances.${name}.finalPackage;
              home = s: s.environment.HIPPO2_HOME;
              rw = s: s.serviceConfig.ReadWritePaths;
              checked =
                assert alpha.serviceConfig.User != beta.serviceConfig.User;
                assert alpha.serviceConfig.Group != beta.serviceConfig.Group;
                assert home alpha == "/var/lib/hippo2-alpha";
                assert home beta == "/var/lib/hippo2-beta";
                assert nixpkgs.lib.intersectLists (rw alpha) (rw beta) == [ ];
                assert !(services ? hippo2);
                assert beta.environment.HIPPO2_LIBRI_CORE_SOCKET == "/run/beta/client.sock";
                assert !(alpha.environment ? HIPPO2_LIBRI_CORE_SOCKET);
                # Only the top-level instance installs a system-wide `hippo2`.
                assert !(builtins.elem (wrapper "beta") system.config.environment.systemPackages);
                # A named instance reads no shared Libri store unless it names one.
                assert nixpkgs.lib.hasInfix "libri" alpha.environment.HIPPO2_OFF;
                assert !(alpha.environment ? HIPPO2_LIBRI_CONFIG);
                system.config.system.build.toplevel;
            in
            # The wrapper forces its own HIPPO2_HOME, so a reader's environment cannot cross over.
            pkgs.runCommand "instances-check" { } ''
              grep -qx "export HIPPO2_HOME='/var/lib/hippo2-beta'" ${wrapper "beta"}/bin/hippo2
              grep -qx "export HIPPO2_HOME='/var/lib/hippo2-alpha'" ${wrapper "alpha"}/bin/hippo2
              test -e ${checked}
              touch $out
            '';
          # The single instance beside one more: the two services stay apart.
          legacy-and-instance =
            let
              system = evaluate pkgs {
                services.hippo2 = single // {
                  instances.beta = {
                    enable = true;
                    user = "grace";
                  };
                };
                users.users.grace.isNormalUser = true;
              };
              services = system.config.systemd.services;
            in
            assert services.hippo2.environment.HIPPO2_HOME == "/var/lib/hippo2";
            assert services.hippo2-beta.environment.HIPPO2_HOME == "/var/lib/hippo2-beta";
            assert services.hippo2.serviceConfig.User == "alice";
            system.config.system.build.toplevel;
          # Each collision is refused by this module's own assertion (their
          # messages start "services.hippo2:"; another module's cannot pass for it).
          collisions-refused =
            let
              refused =
                module: extra:
                let
                  failed = nixpkgs.lib.filter (
                    a: !a.assertion && nixpkgs.lib.hasPrefix "services.hippo2:" a.message
                  ) (evaluate pkgs { services.hippo2 = module // extra; }).config.assertions;
                in
                failed != [ ];
              beta = extra: {
                instances.beta = {
                  enable = true;
                  user = "grace";
                  group = "hippo2-beta";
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
            # Beside the top-level instance (user alice, group hippo2).
            assert refused single (beta {
              dataDir = "/var/lib/hippo2";
            });
            assert refused single (beta {
              group = "hippo2";
            });
            assert refused single (beta {
              user = "alice";
            });
            assert refused single (beta {
              dataDir = "/var/lib/hippo2/sub";
            });
            assert refused single (beta {
              extraReadWritePaths = [ "/var/lib/hippo2" ];
            });
            assert refused single (beta {
              extraReadWritePaths = [ "/var/lib" ];
            });
            assert refused single (beta {
              libriCoreTokenFile = "relative";
            });
            assert refused single (beta {
              extraEnvironment.HIPPO2_HOME = "/elsewhere";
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
            assert refused { } (two { extraReadWritePaths = [ "/var/lib/hippo2-b" ]; } { });
            # Whole components: /var/lib/x and /var/lib/xy are apart.
            assert !refused { } (two { dataDir = "/var/lib/x"; } { dataDir = "/var/lib/xy"; });
            pkgs.runCommand "collisions-refused" { } "touch $out";
        }
        # hippo2, holding a read credential, files each message of the Libri
        # core's log once across a hippo2 kill and a daemon restart, and none
        # again from the Claude Code transcript of a core session
        # (nix/check_core_log.py). The core is built where Libri builds it.
        // nixpkgs.lib.optionalAttrs (libri.packages ? ${pkgs.stdenv.hostPlatform.system}) {
          core-log =
            let
              system = pkgs.stdenv.hostPlatform.system;
            in
            pkgs.runCommand "core-log-check" { nativeBuildInputs = [ pkgs.python3 ]; } ''
              python3 ${./nix/check_core_log.py} ${libri.packages.${system}.core}/bin/libri \
                ${self.packages.${system}.default}/bin/hippo2 ${libri}/nix/core_claude_stand_in.py
              touch $out
            '';
        }
      );

      formatter = each (pkgs: pkgs.nixfmt);
    };
}
