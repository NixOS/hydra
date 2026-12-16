{
  config,
  pkgs,
  lib,
  ...
}:

let

  cfg = config.services.hydra-dev;

  baseDir = "/var/lib/hydra";

  localDBUrl = "postgres://hydra@%2Frun%2Fpostgresql:5432/hydra";

  haveLocalDB = cfg.dbUrl == localDBUrl;

in

{
  config = lib.mkIf cfg.enable {

    systemd.tmpfiles.rules = [
      "d ${baseDir} 0750 hydra hydra"
      "d ${cfg.settings.gc_roots_dir} 2775 hydra hydra"
    ];

    users.groups.hydra = { };

    users.users.hydra = {
      description = "Hydra";
      group = "hydra";
      home = baseDir;
      isSystemUser = true;
      useDefaultShell = true;
    };

    nix.settings = {
      keep-outputs = true;
      keep-derivations = true;
    };

    systemd.services.hydra-init = {
      wantedBy = [ "multi-user.target" ];

      after = lib.mkIf haveLocalDB [
        # user won't exist until setup is done
        "postgresql-setup.service"
        # hydra-init accesses postgres
        "postgresql.service"
      ];
      environment = {
        # See the comment on `dbUrlWithAppName` in web-app.nix for why `%`
        # has to be doubled here.
        HYDRA_DATABASE_URL =
          lib.replaceStrings [ "%" ] [ "%%" ]
            "${cfg.dbUrl}${if lib.hasInfix "?" cfg.dbUrl then "&" else "?"}application_name=hydra-init";
        HYDRA_CONFIG = "${baseDir}/hydra.json";
        HYDRA_DATA = baseDir;
        PGPASSFILE = "${baseDir}/pgpass";
      };
      path = [ pkgs.util-linux ];
      preStart = ''
        ${lib.optionalString haveLocalDB ''
          echo "create extension if not exists pg_trgm" | runuser -u ${config.services.postgresql.superUser} -- ${config.services.postgresql.package}/bin/psql hydra
        ''}

        if [ ! -e ${cfg.settings.gc_roots_dir} ]; then
          # Move legacy roots directory.
          if [ -e /nix/var/nix/gcroots/per-user/hydra/hydra-roots ]; then
            mv /nix/var/nix/gcroots/per-user/hydra/hydra-roots ${cfg.settings.gc_roots_dir}
          fi
        fi

        # Move legacy hydra-www roots.
        if [ -e /nix/var/nix/gcroots/per-user/hydra-www/hydra-roots ]; then
          find /nix/var/nix/gcroots/per-user/hydra-www/hydra-roots/ -type f \
            | xargs -r mv -f -t ${cfg.settings.gc_roots_dir}/
          rmdir /nix/var/nix/gcroots/per-user/hydra-www/hydra-roots
        fi

        # Move legacy hydra-queue-runner roots, which nothing tidied.
        if [ -e /nix/var/nix/gcroots/per-user/hydra-queue-runner/hydra-roots ]; then
          find /nix/var/nix/gcroots/per-user/hydra-queue-runner/hydra-roots/ -mindepth 1 -maxdepth 1 \
            | xargs -r mv -f -t ${cfg.settings.gc_roots_dir}/
          rmdir /nix/var/nix/gcroots/per-user/hydra-queue-runner/hydra-roots
        fi
      '';
      serviceConfig = {
        ExecStart = lib.escapeShellArgs [
          "${cfg.package}/bin/hydra-init"
        ];
        PermissionsStartOnly = true;
        User = "hydra";
        Type = "oneshot";
        RemainAfterExit = true;
      };
    };

    services.postgresql = lib.mkIf haveLocalDB {
      enable = true;
      ensureDatabases = [ "hydra" ];
      ensureUsers = [
        {
          name = "hydra";
          ensureDBOwnership = true;
        }
      ];
      identMap = ''
        hydra-users hydra hydra
        hydra-users root hydra
        # The postgres user is used to create the pg_trgm extension for the hydra database
        hydra-users postgres postgres
      '';

      authentication = ''
        local hydra all ident map=hydra-users
      '';
    };
  };
}
