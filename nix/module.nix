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
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.hippo2;
  # `hippo2` on the path finds the service's memories, and shows times in its
  # zone, with no setting: so does a program that runs it by store path.
  wrapped = pkgs.symlinkJoin {
    name = "hippo2-${cfg.package.version}";
    paths = [ cfg.package ];
    nativeBuildInputs = [ pkgs.makeWrapper ];
    postBuild =
      "wrapProgram $out/bin/hippo2 --set-default HIPPO2_HOME ${cfg.dataDir}"
      + lib.optionalString (cfg.timeZone != null) " --set-default HIPPO2_TZ ${cfg.timeZone}";
    inherit (cfg.package) meta;
  };
in
{
  options.services.hippo2 = {
    enable = lib.mkEnableOption "hippo2, the memory daemon";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "hippo2.packages.\${system}.default";
    };
    finalPackage = lib.mkOption {
      type = lib.types.package;
      readOnly = true;
      default = wrapped;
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
    readers = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      description = "Accounts that run `hippo2 mcp` and so read the memories.";
    };
    dataDir = lib.mkOption {
      type = lib.types.path;
      default = "/var/lib/hippo2";
      description = "Where the memories and the ingest state live.";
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
    disabledReaders = lib.mkOption {
      type = lib.types.listOf (
        lib.types.enum [
          "claude-code"
          "codex"
          "omp"
          "opencode"
          "muse"
          "libri"
        ]
      );
      default = [ ];
      description = "Harness readers to leave off.";
    };
  };

  config = lib.mkIf cfg.enable {
    users.groups.${cfg.group} = { };
    users.users = lib.genAttrs cfg.readers (_: {
      extraGroups = [ cfg.group ];
    });
    environment.systemPackages = [ wrapped ];
    environment.variables = lib.mkIf (cfg.timeZone != null) { HIPPO2_TZ = cfg.timeZone; };

    systemd.tmpfiles.settings.hippo2.${cfg.dataDir}.d = {
      inherit (cfg) user group;
      mode = "2750";
    };

    systemd.services.hippo2 = {
      description = "hippo2 memory daemon";
      wantedBy = [ "multi-user.target" ];
      after = [ "local-fs.target" ];
      environment = {
        HIPPO2_HOME = cfg.dataDir;
        HIPPO2_OFF = lib.concatStringsSep "," cfg.disabledReaders;
        HIPPO2_DIRECTORY_MEMORIES = lib.concatStringsSep "," (
          lib.mapAttrsToList (dir: memory: "${dir}=${memory}") cfg.directoryMemories
        );
      }
      // lib.optionalAttrs (cfg.timeZone != null) { HIPPO2_TZ = cfg.timeZone; };
      serviceConfig = {
        ExecStart = "${cfg.package}/bin/hippo2 serve";
        User = cfg.user;
        Group = cfg.group;
        UMask = "0027";
        Restart = "always";
        RestartSec = 5;
        # Reads logs anywhere the account can; writes only the memories.
        ProtectSystem = "strict";
        ProtectHome = "read-only";
        ReadWritePaths = [ cfg.dataDir ];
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
  };
}
