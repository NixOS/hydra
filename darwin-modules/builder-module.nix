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
  user = config.users.users.hydra-queue-builder;

  format = pkgs.formats.toml { };

  common = import ../nixos-modules/builder-options.nix { inherit lib config; };

  suffix = name: lib.optionalString (name != "default") "-${name}";
  configPath = name: "hydra/builder${suffix name}.toml";

  # `enable` keeps the original daemon. Each entry in `instances` adds one more.
  instances = lib.optionalAttrs cfg.enable { default = cfg; } // cfg.instances;
  logFiles = lib.mapAttrsToList (_: i: i.logFile) instances;
  quotedLogFiles = lib.concatMapStringsSep " " (f: "'${f}'") logFiles;

  mkDaemon = name: icfg: {
    script = ''
      exec ${
        lib.escapeShellArgs (
          [
            "${icfg.package}/bin/hydra-builder"
            "--gateway-endpoint"
            icfg.queueRunnerAddr
            # The store path, not /etc: nix-darwin only reloads a daemon
            # when its plist changes.
            "--config-path"
            config.environment.etc.${configPath name}.source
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
        )
      }
    '';

    environment = {
      RUST_BACKTRACE = "1";
      inherit (config.environment.variables) NIX_SSL_CERT_FILE;
    }
    // hydraPrograms.envFor { } hydraPrograms.programs.hydra-builder;

    path = [
      config.nix.package
      config.environment.systemPath
    ];

    serviceConfig = {
      KeepAlive = true;
      StandardErrorPath = icfg.logFile;
      StandardOutPath = icfg.logFile;

      GroupName = "hydra";
      UserName = "hydra-queue-builder";
      WorkingDirectory = user.home;
    };
  };
in
{
  options = {
    services.hydra-queue-builder-dev = common.connectionOptions // {
      enable = lib.mkEnableOption "QueueBuilder";

      settings = common.settingsOption;

      package = lib.mkOption {
        type = lib.types.package;
        default = pkgs.hydraComponents.hydra-builder;
        defaultText = lib.literalExpression "pkgs.hydraComponents.hydra-builder";
        description = "The `hydra-builder` package.";
      };

      logFile = lib.mkOption {
        type = lib.types.path;
        default = "/var/log/hydra-queue-builder.log";
        description = "The logfile to use for the hydra-queue-builder service.";
      };

      instances = lib.mkOption {
        description = common.instancesDescription;
        default = { };
        type = lib.types.attrsOf (
          lib.types.submodule [
            common.instanceModule
            (
              { name, ... }:
              {
                options.logFile = lib.mkOption {
                  type = lib.types.path;
                  default = "/var/log/hydra-queue-builder-${name}.log";
                  defaultText = lib.literalExpression ''"/var/log/hydra-queue-builder-''${name}.log"'';
                  description = "The logfile to use for this instance.";
                };
              }
            )
          ]
        );
      };
    };
  };

  config = lib.mkIf (instances != { }) {
    assertions = [
      {
        assertion = !(cfg.instances ? default);
        message = "services.hydra-queue-builder-dev.instances.default is reserved for the top-level builder.";
      }
      {
        assertion = lib.allUnique logFiles;
        message = "services.hydra-queue-builder-dev: every builder needs its own logFile.";
      }
    ];

    launchd.daemons = lib.mapAttrs' (
      name: icfg: lib.nameValuePair "hydra-queue-builder-dev${suffix name}" (mkDaemon name icfg)
    ) instances;

    environment.etc = lib.mapAttrs' (
      name: icfg:
      lib.nameValuePair (configPath name) {
        source = format.generate "builder${suffix name}.toml" (
          lib.filterAttrsRecursive (_: v: v != null) icfg.settings
        );
      }
    ) instances;

    nix = {
      settings = {
        trusted-users = [ user.name ];
        experimental-features = [ "nix-command" ];
      };
    };

    users = {
      users.hydra-queue-builder = {
        uid = lib.mkDefault 535;
        gid = lib.mkDefault config.users.groups.hydra.gid;
        home = lib.mkDefault "/var/lib/hydra-queue-builder";
        shell = "/bin/bash";
        description = "hydra-queue-builder service user";
      };
      knownUsers = [ "hydra-queue-builder" ];
      groups.hydra = {
        gid = lib.mkDefault 535;
        description = "Nix group for hydra-queue-builder service";
      };
      knownGroups = [ "hydra" ];
    };

    # FIXME: create logfiles automatically if defined.
    system.activationScripts.preActivation.text = ''
      mkdir -p '${user.home}'
      touch ${quotedLogFiles}
      chown ${toString user.uid}:${toString user.gid} '${user.home}' ${quotedLogFiles}

      # create gcroots
      mkdir -p /nix/var/nix/gcroots/per-user/hydra-queue-builder
      chown ${toString user.uid}:${toString user.gid} /nix/var/nix/gcroots/per-user/hydra-queue-builder
      chmod 0755 /nix/var/nix/gcroots/per-user/hydra-queue-builder
    '';
  };
}
