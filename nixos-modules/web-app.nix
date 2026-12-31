{
  config,
  pkgs,
  lib ? pkgs.lib,
  ...
}:

with lib;

let

  cfg = config.services.hydra-dev;

  sharedEnv = import ./web-app-env.nix { inherit lib pkgs cfg; };

  inherit (sharedEnv)
    baseDir
    settingsFormat
    hydraEnv
    hydraConf
    dbUrlWithAppName
    ;

  env = sharedEnv.emailEnv // sharedEnv.env;

  serverEnv =
    env
    // {
      COLUMNS = "80";
      PGPASSFILE = "${baseDir}/pgpass-www"; # grrr
      XDG_CACHE_HOME = "${baseDir}/www/.cache";
    }
    // (optionalAttrs cfg.debugServer { DBIC_TRACE = "1"; });

  localDBUrl = "postgres://hydra@%2Frun%2Fpostgresql:5432/hydra";

  haveLocalDB = cfg.dbUrl == localDBUrl;

in

{
  imports = [
    ./postgresql.nix
    (mkRemovedOptionModule [ "services" "hydra-dev" "buildMachinesFiles" ]
      "The queue runner no longer reads Nix build machines files. Builders now connect to the queue runner via gRPC."
    )
    (mkRemovedOptionModule [ "services" "hydra-dev" "dbi" ]
      "Hydra services are now configured with a postgres:// URL via `services.hydra-dev.dbUrl` instead of a Perl DBI string."
    )
    (mkRemovedOptionModule [ "services" "hydra-dev" "extraConfig" ]
      "The module writes hydra.json now, so there is nowhere to put a block of Apache-style configuration. Use `services.hydra-dev.settings`, which is the same settings as structured Nix, and `services.hydra-dev.includes` for the secrets that used to need an `Include` directive."
    )
    (mkRenamedOptionModule
      [ "services" "hydra-dev" "using_frontend_proxy" ]
      [ "services" "hydra-dev" "settings" "using_frontend_proxy" ]
    )
    (mkRenamedOptionModule
      [ "services" "hydra-dev" "hydraURL" ]
      [ "services" "hydra-dev" "settings" "base_uri" ]
    )
    (mkRenamedOptionModule
      [ "services" "hydra-dev" "notificationSender" ]
      [ "services" "hydra-dev" "settings" "notification_sender" ]
    )
    (mkRenamedOptionModule
      [ "services" "hydra-dev" "compress_num_threads" ]
      [ "services" "hydra-dev" "settings" "compress_num_threads" ]
    )
    (mkRenamedOptionModule
      [ "services" "hydra-dev" "gcRootsDir" ]
      [ "services" "hydra-dev" "settings" "gc_roots_dir" ]
    )
    (mkRenamedOptionModule
      [ "services" "hydra-dev" "useSubstitutes" ]
      [ "services" "hydra-dev" "settings" "use-substitutes" ]
    )
    (mkRenamedOptionModule
      [ "services" "hydra-dev" "tracker" ]
      [ "services" "hydra-dev" "settings" "tracker" ]
    )
    (mkRenamedOptionModule
      [ "services" "hydra-dev" "logo" ]
      [ "services" "hydra-dev" "settings" "hydra_logo" ]
    )
  ];

  ###### interface
  options = {

    services.hydra-dev = {

      enable = mkOption {
        type = types.bool;
        default = false;
        description = ''
          Whether to run Hydra services.
        '';
      };

      dbUrl = mkOption {
        type = types.str;
        default = localDBUrl;
        example = "postgres://foo@postgres.example.org/hydra";
        description = ''
          The `postgres://` URL for the Hydra database connection, used
          by all Hydra services (Perl services convert it to a DBI string
          internally).

          NOTE: an `application_name` query parameter is appended per
          service (e.g. `hydra-evaluator`) to more easily distinguish
          where queries are coming from, so do not set one here.
        '';
      };

      package = mkOption {
        type = types.path;
        description = "The Hydra package.";
      };

      listenHost = mkOption {
        type = types.str;
        default = "*";
        example = "localhost";
        description = ''
          The hostname or address to listen on or <literal>*</literal> to listen
          on all interfaces.
        '';
      };

      port = mkOption {
        type = types.int;
        default = 3000;
        description = ''
          TCP port the web server should listen to.
        '';
      };

      smtpHost = mkOption {
        type = types.nullOr types.str;
        default = null;
        example = [ "localhost" ];
        description = ''
          Hostname of the SMTP server to use to send email.
        '';
      };

      sendmail = mkOption {
        type = types.str;
        default = "${config.security.wrapperDir}/sendmail";
        defaultText = literalExpression ''"''${config.security.wrapperDir}/sendmail"'';
        description = ''
          The `sendmail` program to send email with, when no
          {option}`services.hydra-dev.smtpHost` is set. The default is the
          setuid wrapper that mail servers such as Postfix install.
        '';
      };

      debugServer = mkOption {
        type = types.bool;
        default = false;
        description = "Whether to run the server in debug mode.";
      };

      settings = mkOption {
        type = types.submodule {
          freeformType = settingsFormat.type;
          options = {
            using_frontend_proxy = mkOption {
              type = types.bool;
              default = true;
              description = "Whether Hydra runs behind a reverse proxy.";
              apply = x: if x then 1 else 0;
            };

            base_uri = mkOption {
              type = types.str;
              example = "https://hydra.example.com";
              description = ''
                Base URL where the hydra web-app is served.
              '';
            };

            compress_num_threads = mkOption {
              type = types.ints.unsigned;
              default = 0;
              description = ''
                How many threads used to compress when serving store paths.
              '';
            };

            gc_roots_dir = mkOption {
              type = types.path;
              default = "/nix/var/nix/gcroots/hydra";
              description = ''
                Path that holds Hydra's garbage collection roots.
              '';
            };

            use-substitutes = mkOption {
              type = types.bool;
              default = false;
              description = ''
                Whether to use binary caches for downloading store paths. Note that
                binary substitutions trigger (a potentially large number of) additional
                HTTP requests that slow down the queue monitor thread significantly.
                Also, this Hydra instance will serve those downloaded store paths to
                its users with its own signature attached as if it had built them
                itself, so don't enable this feature unless your active binary caches
                are absolute trustworthy.
              '';
              apply = x: if x then 1 else 0;
            };
          };
        };
        default = { };
        description = ''
          Hydra configuration, written to `hydra.json`.

          See the Hydra manual for the available settings. Nested attribute
          sets are the blocks the Apache-style syntax writes with `<...>`, and
          lists are those blocks repeated.
        '';
      };

      extraEnv = mkOption {
        type = types.attrsOf types.str;
        default = { };
        description = ''
          Extra environment variables for Hydra.

          Setting `HYDRA_CONFIG` here points Hydra at a configuration file of
          your own instead of the generated `hydra.json`, which is how a
          deployment keeps secrets out of the Nix store: a `.conf` file gets
          the Apache-style parser, whose `Include` directive can read them from
          elsewhere.
        '';
      };

      includes = mkOption {
        type = types.listOf types.str;
        default = [ ];
        example = [ "/run/keys/hydra/secrets.json" ];
        description = ''
          Files to read settings from, alongside {option}`settings`.

          These are read at runtime and are deliberately not copied into the
          Nix store, which is what makes them the place for secrets: tokens,
          webhook secrets, the LDAP bind password. A file may be JSON or the
          Apache-style syntax, decided by its extension, and holds settings the
          same way this configuration does.

          A setting given both here and in {option}`settings` is an error
          rather than one of them quietly winning.
        '';
      };

      pluginPath = mkOption {
        type = types.listOf types.package;
        default = [ ];
        description = ''
          Packages whose programs are on the `PATH` of the services that run
          plugins (the evaluator and `hydra-notify`), for plugins from outside
          Hydra and for the commands `RunCommand` runs.

          Hydra itself does not use this: every program it runs is named by its
          own `HYDRA_PROGRAM_*` variable, which Hydra's packaging sets.
        '';
      };
    };
  };

  ###### implementation

  config = mkIf cfg.enable {

    systemd.tmpfiles.rules = [
      "d ${baseDir} 0750 hydra hydra"
      "d ${baseDir}/www 0700 hydra-www hydra"
      "d ${baseDir}/runcommand-logs 0750 hydra hydra"
      "L+ ${baseDir}/hydra.json - - - - ${hydraConf}"
    ];

    users.users.hydra-www = {
      description = "Hydra web server";
      group = "hydra";
      isSystemUser = true;
      useDefaultShell = true;
      home = "${baseDir}/www";
    };

    services.postgresql.identMap = optionalString haveLocalDB ''
      hydra-users hydra-www hydra
    '';

    environment.systemPackages = [ cfg.package ];

    environment.variables = hydraEnv;

    systemd.services.hydra-server = {
      # Hydra names every program it runs by its own variable, never by
      # `PATH`; see the `hydra-programs` crate.
      enableDefaultPath = false;
      wantedBy = [ "multi-user.target" ];
      requires = [
        "hydra-init.service"
        "hydra-server.socket"
      ];
      after = [
        "hydra-init.service"
        "hydra-server.socket"
      ];
      environment = serverEnv // {
        HYDRA_DATABASE_URL = dbUrlWithAppName "hydra-server";
      };
      restartTriggers = [ hydraConf ];
      serviceConfig = {
        ExecStart = escapeShellArgs (
          [
            "@${cfg.package}/bin/hydra-server"
            "hydra-server"
            "-f"
            "--max_spare_servers"
            "5"
            "--max_servers"
            "25"
            "--max_requests"
            "100"
          ]
          ++ optionals cfg.debugServer [ "-d" ]
        );
        User = "hydra-www";
        PermissionsStartOnly = true;
        Restart = "always";
      };
    };

    systemd.sockets.hydra-server = {
      description = "Hydra web server socket";
      wantedBy = [ "sockets.target" ];
      socketConfig = {
        ListenStream =
          if cfg.listenHost == "*" then toString cfg.port else "${cfg.listenHost}:${toString cfg.port}";
        Service = "hydra-server.service";
      };
    };

    systemd.services.hydra-update-gc-roots = {
      # Hydra names every program it runs by its own variable, never by
      # `PATH`; see the `hydra-programs` crate.
      enableDefaultPath = false;
      requires = [ "hydra-init.service" ];
      after = [ "hydra-init.service" ];
      environment = env // {
        HYDRA_DATABASE_URL = dbUrlWithAppName "hydra-update-gc-roots";
      };
      serviceConfig = {
        ExecStart = escapeShellArgs [
          "@${cfg.package}/bin/hydra-update-gc-roots"
          "hydra-update-gc-roots"
        ];
        User = "hydra";
      };
      startAt = "2,14:15";
    };

    systemd.services.hydra-send-stats = {
      # Hydra names every program it runs by its own variable, never by
      # `PATH`; see the `hydra-programs` crate.
      enableDefaultPath = false;
      wantedBy = [ "multi-user.target" ];
      after = [ "hydra-init.service" ];
      environment = env // {
        HYDRA_DATABASE_URL = dbUrlWithAppName "hydra-send-stats";
      };
      serviceConfig = {
        ExecStart = escapeShellArgs [
          "@${cfg.package}/bin/hydra-send-stats"
          "hydra-send-stats"
        ];
        User = "hydra";
      };
    };

  };

}
