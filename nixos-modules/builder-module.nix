{
  config,
  pkgs,
  lib,
  ...
}:
let
  cfg = config.services.hydra-queue-builder-dev;

  # What it runs, with the Nix this machine uses.
  hydraPrograms = pkgs.callPackage ../packaging/programs.nix { nix = config.nix.package; };
  user = "hydra-queue-builder";

  format = pkgs.formats.toml { };

  otel = import ./otel.nix { inherit lib; };

  common = import ./builder-options.nix { inherit lib config; };

  suffix = name: lib.optionalString (name != "default") "-${name}";
  configPath = name: "hydra/builder${suffix name}.toml";

  # `enable` keeps the original unit. Each entry in `instances` adds one more.
  instances = lib.optionalAttrs cfg.enable { default = cfg; } // cfg.instances;

  mkService = name: icfg: {
    # Hydra names every program it runs by its own variable, never by
    # `PATH`; see the `hydra-programs` crate.
    enableDefaultPath = false;
    description = "Hydra Queue Builder main service${
      lib.optionalString (name != "default") " (${name})"
    }";

    requires = [ "nix-daemon.socket" ];
    after = [ "network.target" ];
    wantedBy = [ "multi-user.target" ];
    # The builder has no hot-reload; restart it when the config changes.
    restartTriggers = [ config.environment.etc.${configPath name}.source ];

    environment = {
      NIX_REMOTE = "daemon";
      LIBEV_FLAGS = "4"; # go ahead and mandate epoll(2)
      RUST_BACKTRACE = "1";

      # Note: it's important to set this for nix-store, because it wants to use
      # $HOME in order to use a temporary cache dir. bizarre failures will occur
      # otherwise
      HOME = "/run/hydra-queue-builder${suffix name}";
    }
    // hydraPrograms.envFor { } hydraPrograms.programs.hydra-builder
    // otel.otelEnv (cfg.otel // { serviceName = cfg.otel.serviceName + suffix name; });

    serviceConfig = {
      Type = "notify";
      Restart = "always";
      RestartSec = "5s";
      LimitNOFILE = 1024 * 1024; # the default of 1024 is low
      ManagedOOMPreference = "avoid";

      ExecStart = lib.escapeShellArgs (
        [
          "${icfg.package}/bin/hydra-builder"
          "--gateway-endpoint"
          icfg.queueRunnerAddr
          "--config-path"
          "/etc/${configPath name}"
        ]
        ++ lib.optionals (icfg.authorizationFile != null) [
          "--authorization-file"
          icfg.authorizationFile
        ]
        ++ lib.optionals (icfg.mtls != null) [
          "--server-root-ca-cert-path"
          icfg.mtls.serverRootCaCertPath
          "--client-cert-path"
          icfg.mtls.clientCertPath
          "--client-key-path"
          icfg.mtls.clientKeyPath
          "--domain-name"
          icfg.mtls.domainName
        ]
      );

      User = user;
      Group = "hydra";

      PrivateNetwork = false;
      SystemCallFilter = [
        "@system-service"
        "~@privileged"
        "~@resources"
      ];

      ReadWritePaths = [
        "/nix/var/nix/gcroots/"
        "/nix/var/nix/daemon-socket/socket"
      ];
      ReadOnlyPaths = [ "/nix/" ];
      RuntimeDirectory = "hydra-queue-builder${suffix name}";

      ProtectSystem = "strict";
      ProtectHome = true;
      PrivateTmp = true;
      PrivateDevices = true;
      ProtectKernelTunables = true;
      ProtectControlGroups = true;
      RestrictSUIDSGID = true;
      PrivateMounts = true;
      RemoveIPC = true;
      UMask = "0077";

      CapabilityBoundingSet = "";
      NoNewPrivileges = true;

      ProtectKernelModules = true;
      SystemCallArchitectures = "native";
      ProtectKernelLogs = true;
      ProtectClock = true;

      RestrictAddressFamilies = "";

      LockPersonality = true;
      ProtectHostname = true;
      RestrictRealtime = true;
      MemoryDenyWriteExecute = true;
      PrivateUsers = true;
      RestrictNamespaces = true;
    };
  };
in
{
  options = {
    services.hydra-queue-builder-dev = common.connectionOptions // {
      enable = lib.mkEnableOption "QueueBuilder";

      settings = common.settingsOption;

      otel = otel.mkOtelOption {
        component = "the builder";
        binary = "hydra-builder";
      };

      package = lib.mkOption {
        type = lib.types.package;
        # `withOtel` is a knob on the rust workspace, not on this crate: cargo
        # resolves features once for the whole workspace build.
        default =
          (pkgs.hydraComponents.overrideScope (_: _: { withOtel = cfg.otel.enable; })).hydra-builder;
        defaultText = lib.literalExpression "pkgs.hydraComponents.hydra-builder";
        description = "The `hydra-builder` package.";
      };

      instances = lib.mkOption {
        description = common.instancesDescription;
        default = { };
        type = lib.types.attrsOf (lib.types.submodule common.instanceModule);
      };
    };
  };

  config = lib.mkIf (instances != { }) {
    assertions = [
      {
        assertion = !(cfg.instances ? default);
        message = "services.hydra-queue-builder-dev.instances.default is reserved for the top-level builder.";
      }
    ];

    systemd.services = lib.mapAttrs' (
      name: icfg: lib.nameValuePair "hydra-queue-builder-dev${suffix name}" (mkService name icfg)
    ) instances;

    environment.etc = lib.mapAttrs' (
      name: icfg:
      lib.nameValuePair (configPath name) {
        source = format.generate "builder${suffix name}.toml" (
          lib.filterAttrsRecursive (_: v: v != null) icfg.settings
        );
      }
    ) instances;

    systemd.tmpfiles.rules = [
      "d /nix/var/nix/gcroots/per-user/${user} 0755 ${user} hydra -"
    ];

    nix = {
      settings = {
        trusted-users = [ user ];
        experimental-features = [ "nix-command" ];
      };
    };

    users = {
      groups.hydra = { };
      users.${user} = {
        group = "hydra";
        isSystemUser = true;
      };
    };

  };
}
