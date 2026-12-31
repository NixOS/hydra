# Builder options shared by the NixOS and nix-darwin modules.
{ lib, config }:
let
  cfg = config.services.hydra-queue-builder-dev;
in
rec {
  settingsModule = {
    options = {
      pingInterval = lib.mkOption {
        description = "Interval in which pings are send to the runner";
        type = lib.types.ints.positive;
        default = 10;
      };

      speedFactor = lib.mkOption {
        description = "Additional Speed factor for this machine";
        type = lib.types.oneOf [
          lib.types.ints.positive
          lib.types.float
        ];
        default = 1;
      };

      maxJobs = lib.mkOption {
        description = "Maximum number of concurrent jobs. Only used if the queue runner uses this metric to find free machines.";
        type = lib.types.ints.positive;
        default = 4;
      };

      buildCores = lib.mkOption {
        description = "Cores made available to each build (NIX_BUILD_CORES). 0 means use all available cores.";
        type = lib.types.ints.unsigned;
        default = config.nix.settings.cores;
        defaultText = lib.literalExpression "config.nix.settings.cores";
      };

      buildDirAvailThreshold = lib.mkOption {
        description = "Threshold in percent for nix build dir before jobs are no longer scheduled on the machine";
        type = lib.types.float;
        default = 10.0;
      };

      storeAvailThreshold = lib.mkOption {
        description = "Threshold in percent for /nix/store before jobs are no longer scheduled on the machine";
        type = lib.types.float;
        default = 10.0;
      };

      load1Threshold = lib.mkOption {
        description = "Maximum Load1 threshold before we stop scheduling jobs on that node. Only used if PSI is not available.";
        type = lib.types.float;
        default = 8.0;
      };

      cpuPsiThreshold = lib.mkOption {
        description = "Maximum CPU PSI in the last 10s before we stop scheduling jobs on that node";
        type = lib.types.float;
        default = 75.0;
      };

      memPsiThreshold = lib.mkOption {
        description = "Maximum Memory PSI in the last 10s before we stop scheduling jobs on that node";
        type = lib.types.float;
        default = 80.0;
      };

      ioPsiThreshold = lib.mkOption {
        description = "Maximum IO PSI in the last 10s before we stop scheduling jobs on that node. If null then this pressure check is disabled.";
        type = lib.types.nullOr lib.types.float;
        default = null;
      };

      systems = lib.mkOption {
        description = "List of supported systems. If null, system and extra-platforms are read from nix; an empty list means none.";
        type = lib.types.nullOr (lib.types.listOf lib.types.singleLineStr);
        default = null;
      };

      supportedFeatures = lib.mkOption {
        description = "Supported features for the builder. If null, system features are read from nix; an empty list means none.";
        type = lib.types.nullOr (lib.types.listOf lib.types.singleLineStr);
        default = null;
      };

      mandatoryFeatures = lib.mkOption {
        description = "Mandatory features for the builder.";
        type = lib.types.listOf lib.types.singleLineStr;
        default = [ ];
      };

      useSubstitutes = lib.mkOption {
        description = "Use substitution for paths";
        type = lib.types.bool;
        default = true;
      };
    };
  };

  # How to reach a queue runner. Instances don't inherit these from the
  # top-level builder, so a token never goes to the wrong runner.
  connectionOptions = {
    queueRunnerAddr = lib.mkOption {
      description = "Queue Runner address to the grpc server";
      type = lib.types.singleLineStr;
    };

    authorizationFile = lib.mkOption {
      description = "Path to token authorization file if token auth should be used.";
      type = lib.types.nullOr lib.types.path;
      default = null;
    };

    mtls = lib.mkOption {
      description = "mtls options";
      default = null;
      type = lib.types.nullOr (
        lib.types.submodule {
          options = {
            serverRootCaCertPath = lib.mkOption {
              description = "Server root ca certificate path";
              type = lib.types.path;
            };
            clientCertPath = lib.mkOption {
              description = "Client certificate path";
              type = lib.types.path;
            };
            clientKeyPath = lib.mkOption {
              description = "Client key path";
              type = lib.types.path;
            };
            domainName = lib.mkOption {
              description = "Domain name for mtls";
              type = lib.types.singleLineStr;
            };
          };
        }
      );
    };
  };

  settingsOption = lib.mkOption {
    description = ''
      Settings for the builder, written to `/etc/hydra/builder.toml`.

      Every service in Rust in hydra has its own separate TOML configuration file,
      with just the settings it needs.
    '';
    type = lib.types.submodule settingsModule;
    default = { };
  };

  instanceModule = {
    options = connectionOptions // {
      settings = lib.mkOption {
        description = ''
          Settings for this instance, written to `/etc/hydra/builder-<name>.toml`.
          Anything not set here falls back to the top-level `settings`.
        '';
        type = lib.types.submodule [
          settingsModule
          { config = lib.mapAttrs (_: lib.mkDefault) (removeAttrs cfg.settings [ "_module" ]); }
        ];
        default = { };
      };

      package = lib.mkOption {
        type = lib.types.package;
        default = cfg.package;
        defaultText = lib.literalExpression "config.services.hydra-queue-builder-dev.package";
        description = "The `hydra-builder` package for this instance.";
      };
    };
  };

  instancesDescription = ''
    Extra builders on this machine, one per additional queue runner. The name
    `default` is reserved for the top-level builder.

    Each instance gets its own `hydra-queue-builder-dev-<name>` service and
    `/etc/hydra/builder-<name>.toml`. Connection options are not inherited.

    All instances build as the same Nix user into the same store, so only
    serve queue runners you trust equally. Instances don't coordinate, so
    their `settings.maxJobs` add up.

    The queue runner rejects builders with a different `PROTO_API_VERSION`.
    Set `package` per instance if the runners are built from different trees.
  '';
}
