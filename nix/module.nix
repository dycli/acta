# services.hippo2: runs `hippo2 serve`, which reads the harness logs of one
# account and files them into the memories under dataDir.
#
# Access. The service runs as the account whose logs it reads (`user`).
# Claude Code writes its session logs with mode 0600 and OpenCode its
# database with mode 0600, so no group can be given read access to them;
# only their owner reads them. Libri's stores (/srv/storage/hippo and
# Libri's state folder) are read when /etc/libri/libri.toml names them,
# which needs that account to be able to read them too.
#
# The memories are owned by `user` and the group `group`: folder 0750, files
# 0640. Accounts listed in `readers` join the group and so can run
# `hippo2 mcp`, which opens the memories read-only (SQLite's WAL lets
# readers without write access read beside the running writer).
#
# One instance, or several. The top-level options (`services.hippo2.enable`,
# `user`, `dataDir`, ...) describe the single instance `hippo2.service`, whose
# `hippo2` is installed system-wide. `services.hippo2.instances.<name>` adds
# further, fully separate instances: `hippo2-<name>.service`, with its own
# account, group and dataDir. An instance's program is its `finalPackage`,
# which sets HIPPO2_HOME to that instance's dataDir unconditionally (the
# top-level one only by default), so a reader that runs it, such as another
# user's `hippo2 mcp`, can never reach another instance's memories. It is not
# installed system-wide: name it by store path. An instance files no Libri
# store (/etc/libri/libri.toml) unless its `libriConfig` names one.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.hippo2;

  # `hippo2` on the path finds the instance's memories, and shows times in its
  # zone, with no setting: so does a program that runs it by store path.
  # `force` sets HIPPO2_HOME outright rather than as a default.
  wrap =
    {
      force,
      name,
      inst,
    }:
    pkgs.symlinkJoin {
      name = "${name}-${inst.package.version}";
      paths = [ inst.package ];
      nativeBuildInputs = [ pkgs.makeWrapper ];
      postBuild =
        "wrapProgram $out/bin/hippo2 --${
          if force then "set" else "set-default"
        } HIPPO2_HOME ${inst.dataDir}"
        + lib.optionalString (inst.timeZone != null) " --set-default HIPPO2_TZ ${inst.timeZone}";
      inherit (inst.package) meta;
    };

  # The options an instance shares with the top-level single instance.
  commonOptions = {
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "hippo2.packages.\${system}.default";
    };
    readers = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Accounts that run `hippo2 mcp` and so read the memories.";
    };
    timeZone = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      example = "America/New_York";
      description = "The zone days are grouped and times shown in; null for the system's.";
    };
    directoryMemories = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      example = {
        "/home/me/ark/evaluations" = "trial";
        "/tmp" = "trial";
      };
      description = ''
        Folders whose sessions file to a memory of their own instead of main,
        from their first message, folders below them included (the deepest
        listed folder wins). memory_use still switches such a session.
      '';
    };
    libriCoreSocket = lib.mkOption {
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "The Libri core's client socket (HIPPO2_LIBRI_CORE_SOCKET); null for hippo2's default.";
    };
    libriCoreTokenFile = lib.mkOption {
      # A string, not a path: a path literal would copy the secret into /nix/store.
      type = lib.types.nullOr lib.types.str;
      default = null;
      description = "The Libri core read credential (HIPPO2_LIBRI_CORE_TOKEN_FILE); null for libri-core.token in dataDir.";
    };
    extraEnvironment = lib.mkOption {
      type = lib.types.attrsOf lib.types.str;
      default = { };
      description = "More environment for the service. HIPPO2_HOME cannot be changed here: dataDir sets it.";
    };
    extraReadWritePaths = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "More paths the service may write, besides dataDir.";
    };
    disabledReaders = lib.mkOption {
      type = lib.types.listOf (
        lib.types.enum [
          "claude-code"
          "codex"
          "omp"
          "pi"
          "opencode"
          "muse"
          "agy"
          "dsh"
          "grok"
          "vibe"
          "libri"
          "libri-core"
        ]
      );
      default = [ ];
      description = "Harness readers to leave off.";
    };
  };

  instanceModule =
    { name, config, ... }:
    {
      options = commonOptions // {
        enable = lib.mkEnableOption "this hippo2 instance";
        user = lib.mkOption {
          type = lib.types.str;
          description = "The account whose harness logs are read; the service runs as it.";
        };
        group = lib.mkOption {
          type = lib.types.str;
          default = "hippo2-${name}";
          description = "The group that may read the memories.";
        };
        dataDir = lib.mkOption {
          type = lib.types.path;
          default = "/var/lib/hippo2-${name}";
          description = "Where the memories and the ingest state live.";
        };
        libriConfig = lib.mkOption {
          type = lib.types.nullOr lib.types.str;
          default = null;
          description = ''
            Libri's settings file (HIPPO2_LIBRI_CONFIG), whose stores the `libri`
            reader files. hippo2 otherwise reads /etc/libri/libri.toml, a store
            this instance would share with every other: null turns the reader off.
          '';
        };
        finalPackage = lib.mkOption {
          type = lib.types.package;
          readOnly = true;
          default = wrap {
            force = true;
            name = "hippo2-${name}";
            inst = config;
          };
          defaultText = lib.literalExpression "package, wrapped so HIPPO2_HOME is dataDir";
          description = "The program as this instance installs it: for a host that runs `hippo2 mcp` by store path.";
        };
      };
    };

  # The top-level single instance, in the shape of an instance.
  legacy = {
    inherit (cfg)
      package
      user
      group
      readers
      dataDir
      timeZone
      directoryMemories
      disabledReaders
      libriCoreSocket
      libriCoreTokenFile
      extraEnvironment
      extraReadWritePaths
      ;
    description = "hippo2 memory daemon";
  };

  # A named instance reads no Libri store unless libriConfig names one: the
  # `libri` reader would otherwise take /etc/libri/libri.toml, shared by all.
  named =
    name: inst:
    inst
    // {
      description = "hippo2 memory daemon (${name})";
      disabledReaders = inst.disabledReaders ++ lib.optional (inst.libriConfig == null) "libri";
      extraEnvironment =
        inst.extraEnvironment
        // lib.optionalAttrs (inst.libriConfig != null) { HIPPO2_LIBRI_CONFIG = inst.libriConfig; };
    };

  enabledInstances =
    lib.optionalAttrs cfg.enable { hippo2 = legacy; }
    // lib.mapAttrs' (name: inst: lib.nameValuePair "hippo2-${name}" (named name inst)) (
      lib.filterAttrs (_: inst: inst.enable) cfg.instances
    );

  serviceFor = _: inst: {
    description = inst.description;
    wantedBy = [ "multi-user.target" ];
    after = [ "local-fs.target" ];
    environment =
      inst.extraEnvironment
      // {
        HIPPO2_HOME = inst.dataDir;
        HIPPO2_OFF = lib.concatStringsSep "," inst.disabledReaders;
        HIPPO2_DIRECTORY_MEMORIES = lib.concatStringsSep "," (
          lib.mapAttrsToList (dir: memory: "${dir}=${memory}") inst.directoryMemories
        );
      }
      // lib.optionalAttrs (inst.timeZone != null) { HIPPO2_TZ = inst.timeZone; }
      // lib.optionalAttrs (inst.libriCoreSocket != null) {
        HIPPO2_LIBRI_CORE_SOCKET = toString inst.libriCoreSocket;
      }
      // lib.optionalAttrs (inst.libriCoreTokenFile != null) {
        HIPPO2_LIBRI_CORE_TOKEN_FILE = toString inst.libriCoreTokenFile;
      };
    serviceConfig = {
      ExecStart = "${inst.package}/bin/hippo2 serve";
      User = inst.user;
      Group = inst.group;
      UMask = "0027";
      Restart = "always";
      RestartSec = 5;
      # Reads logs anywhere the account can; writes only the memories.
      ProtectSystem = "strict";
      ProtectHome = "read-only";
      ReadWritePaths = [ inst.dataDir ] ++ inst.extraReadWritePaths;
      PrivateTmp = true;
      NoNewPrivileges = true;
      ProtectKernelTunables = true;
      ProtectKernelModules = true;
      ProtectControlGroups = true;
      RestrictAddressFamilies = [ "AF_UNIX" ];
      RestrictNamespaces = true;
      LockPersonality = true;
      MemoryDenyWriteExecute = true;
      SystemCallArchitectures = "native";
      Nice = 10;
      IOSchedulingClass = "idle";
    };
  };

  # Path components, so that /var/lib/a/ equals /var/lib/a and /var/lib/ab does
  # not lie inside /var/lib/a.
  components = path: lib.filter (c: c != "") (lib.splitString "/" (toString path));
  within = outer: inner: lib.take (lib.length outer) inner == outer;
  overlaps = a: b: within (components a) (components b) || within (components b) (components a);

  names = lib.attrNames enabledInstances;
  pairs = lib.concatMap (
    a:
    map (b: {
      inherit a b;
    }) (lib.filter (b: a < b) names)
  ) names;
  # Every message starts "services.hippo2:", which the checks filter on.
  refuse = message: {
    assertion = false;
    message = "services.hippo2: ${message}";
  };
  pairAssertions = lib.concatMap (
    { a, b }:
    let
      x = enabledInstances.${a};
      y = enabledInstances.${b};
      both = "${a} and ${b}";
      writable = from: to: lib.any (p: overlaps p to.dataDir) from.extraReadWritePaths;
    in
    lib.optional (x.user == y.user) (refuse "${both} run as the same user, ${x.user}.")
    ++ lib.optional (x.group == y.group) (refuse "${both} share the group ${x.group}.")
    ++ lib.optional (overlaps x.dataDir y.dataDir) (
      refuse "${both} have dataDirs that are equal or nested (${toString x.dataDir}, ${toString y.dataDir})."
    )
    ++ lib.optional (writable x y || writable y x) (
      refuse "${both}: extraReadWritePaths reach into the other's dataDir."
    )
  ) pairs;
  instanceAssertions = lib.concatLists (
    lib.mapAttrsToList (
      name: inst:
      lib.optional (inst.extraEnvironment ? HIPPO2_HOME) (
        refuse "${name}: extraEnvironment cannot set HIPPO2_HOME; dataDir does."
      )
      ++
        lib.optional
          (
            !lib.all (lib.hasPrefix "/") (
              inst.extraReadWritePaths
              ++ lib.optional (inst.libriCoreSocket != null) inst.libriCoreSocket
              ++ lib.optional (inst.libriCoreTokenFile != null) inst.libriCoreTokenFile
            )
          )
          (
            refuse "${name}: extraReadWritePaths, libriCoreSocket and libriCoreTokenFile must be absolute paths."
          )
    ) enabledInstances
  );
  nameAssertions = lib.mapAttrsToList (name: _: {
    assertion = builtins.match "[a-z0-9][a-z0-9_-]*" name != null;
    message = "services.hippo2: instance name \"${name}\" must match [a-z0-9][a-z0-9_-]*.";
  }) cfg.instances;
in
{
  options.services.hippo2 = commonOptions // {
    enable = lib.mkEnableOption "hippo2, the memory daemon";
    finalPackage = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      default = wrap {
        force = false;
        name = "hippo2";
        inst = legacy;
      };
      defaultText = lib.literalExpression "package, wrapped to find dataDir";
      description = "The program as installed: for a host that runs `hippo2 mcp` by store path, such as Libri's memory.command.";
    };
    user = lib.mkOption {
      type = lib.types.str;
      description = "The account whose harness logs are read; the service runs as it.";
    };
    group = lib.mkOption {
      type = lib.types.str;
      default = "hippo2";
      description = "The group that may read the memories.";
    };
    dataDir = lib.mkOption {
      type = lib.types.path;
      default = "/var/lib/hippo2";
      description = "Where the memories and the ingest state live.";
    };
    instances = lib.mkOption {
      type = lib.types.attrsOf (lib.types.submodule instanceModule);
      default = { };
      description = ''
        Further instances beside the top-level one, each `hippo2-<name>.service`
        with its own account, group and dataDir.
      '';
    };
  };

  config = lib.mkMerge [
    {
      assertions = pairAssertions ++ instanceAssertions ++ nameAssertions;

      users.groups = lib.mapAttrs' (_: inst: lib.nameValuePair inst.group { }) enabledInstances;
      users.users = lib.mkMerge (
        lib.mapAttrsToList (
          _: inst:
          lib.genAttrs inst.readers (_: {
            extraGroups = [ inst.group ];
          })
        ) enabledInstances
      );

      systemd.tmpfiles.settings = lib.mapAttrs' (
        name: inst:
        lib.nameValuePair name {
          ${inst.dataDir}.d = {
            inherit (inst) user group;
            mode = "2750";
          };
        }
      ) enabledInstances;

      systemd.services = lib.mapAttrs serviceFor enabledInstances;
    }
    (lib.mkIf cfg.enable {
      environment.systemPackages = [ cfg.finalPackage ];
      environment.variables = lib.mkIf (cfg.timeZone != null) { HIPPO2_TZ = cfg.timeZone; };
    })
  ];
}
