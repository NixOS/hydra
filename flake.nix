{
  description = "A Nix-based continuous build system";

  inputs.nixpkgs.url = "https://channels.nixos.org/nixos-26.11/nixexprs.tar.xz";

  inputs.nix = {
    url = "github:NixOS/nix/2.36-maintenance";
    # We want to control the deps precisely
    flake = false;
  };

  inputs.nix-eval-jobs = {
    url = "github:NixOS/nix-eval-jobs/v2.36.0";
    # We want to control the deps precisely
    flake = false;
  };

  inputs.treefmt-nix = {
    url = "github:numtide/treefmt-nix";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  inputs.crane.url = "github:ipetkov/crane";

  inputs.flake-compat = {
    url = "github:NixOS/flake-compat";
    flake = false;
  };

  outputs =
    {
      self,
      nixpkgs,
      nix,
      nix-eval-jobs,
      treefmt-nix,
      crane,
      ...
    }:
    let
      linuxSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forEachLinuxSystem = nixpkgs.lib.genAttrs linuxSystems;
      darwinSystems = [
        "aarch64-darwin"
      ];
      forEachSystem = nixpkgs.lib.genAttrs (linuxSystems ++ darwinSystems);

      # Platforms we cross-compile `hydra-builder` for, as nixpkgs `config`
      # strings. Only built from x86_64-linux.
      crossSystems = [
        "x86_64-unknown-freebsd"
      ];
      forEachCrossSystem = nixpkgs.lib.genAttrs crossSystems;

      version = nixpkgs.lib.strings.trim (builtins.readFile ./version.txt);

      releaseVersion = "${version}.${
        builtins.substring 0 8 (self.lastModifiedDate or "19700101")
      }.${self.shortRev or "DIRTY"}";

      # makeScope adds non-derivation attrs that fail `nix flake check`
      nonPackageAttrs = [
        "newScope"
        "callPackage"
        "overrideScope"
        "packages"
        "version"
        "releaseVersion"
        "rustWorkspace"
        "hydraPrograms"
      ];

      inherit
        (import ./packaging/scopes.nix {
          inherit (nixpkgs) lib;
          inherit version releaseVersion crane;
          nix-src = nix;
          nix-eval-jobs-src = nix-eval-jobs;
          rawSrc = self;
        })
        packageSetsFor
        ;

      packageSetsForSystem = forEachSystem (
        system:
        packageSetsFor {
          pkgs = nixpkgs.legacyPackages.${system};
        }
      );

      packageSetsForCross = forEachLinuxSystem (
        system:
        forEachCrossSystem (
          crossSystem:
          packageSetsFor {
            pkgs = import nixpkgs {
              localSystem = {
                inherit system;
              };
              crossSystem = {
                config = crossSystem;
              };
            };
          }
        )
      );

      treefmtConfig =
        { ... }:
        {
          projectRootFile = "flake.lock";
          programs.rustfmt = {
            enable = true;
            edition = "2024";
          };
          programs.nixfmt.enable = true;
          programs.taplo.enable = true;
          programs.zizmor.enable = true;
        };

      treefmtEval = system: treefmt-nix.lib.evalModule nixpkgs.legacyPackages.${system} treefmtConfig;
    in
    rec {

      overlays.default =
        final: prev:
        let
          packageSets = packageSetsFor { pkgs = final; };
        in
        {
          craneLib = crane.mkLib final;
          nixDependenciesForHydra = packageSets.nixDependencies;
          nixComponentsForHydra = packageSets.nixComponents;
          inherit (packageSets) hydraComponents;
          inherit (final.hydraComponents)
            hydra-perl
            hydra-static
            hydra
            hydra-notify
            hydra-evaluator-helpers
            hydra-tests
            hydra-manual
            hydra-perl-linters
            hydra-queue-runner
            hydra-builder
            hydra-ad-hoc
            hydra-evaluator
            ;
        };

      hydraJobs = {
        build = forEachSystem (system: packages.${system}.hydra);

        systemTests = forEachSystem (system: packages.${system}.hydra-tests);

        manual = forEachSystem (system: packages.${system}.hydra-manual);

        linters = forEachSystem (system: packages.${system}.hydra-perl-linters);

        queueRunner = forEachSystem (system: packages.${system}.hydra-queue-runner);

        builder = forEachSystem (system: packages.${system}.hydra-builder);

        builderCross = forEachCrossSystem (crossSystem: {
          x86_64-linux = packages.x86_64-linux."hydra-builder-${crossSystem}";
        });

        adHoc = forEachSystem (system: packages.${system}.hydra-ad-hoc);

        nixosTests = import ./nixos-tests {
          inherit nixpkgs nixosModules;
          forEachSystem = forEachLinuxSystem;
        };

        migrations = forEachSystem (
          system:
          let
            pkgs = nixpkgs.legacyPackages.${system};
          in
          import ./subprojects/hydra/sql/check-migrations.nix {
            inherit (pkgs)
              lib
              stdenv
              postgresql_17
              pg-schema-diff
              ;
          }
        );

        container = nixosConfigurations.container.config.system.build.toplevel;
      };

      checks = forEachSystem (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        hydraJobs.migrations.${system}
        // {
          systemTests = hydraJobs.systemTests.${system};
          clippy = packages.${system}.hydra-clippy;
          clippyAll = packages.${system}.hydra-clippy-all;
          rustTests = packages.${system}.hydra-rust-tests;
          dbix-up-to-date = pkgs.callPackage ./packaging/check-dbix-up-to-date.nix {
            inherit (packages.${system}) hydra;
          };
          perlcritic = pkgs.callPackage ./packaging/check-perlcritic.nix {
            inherit (packages.${system}) hydra-perl-linters;
          };
          formatter = (treefmtEval system).config.build.check self;
          dependency-diagram = pkgs.callPackage ./packaging/check-dependency-diagram.nix {
            src = self;
          };
        }
        // (nixpkgs.lib.optionalAttrs (builtins.elem system linuxSystems) {
          install = hydraJobs.nixosTests.install.${system};
          validate-openapi = hydraJobs.nixosTests.validate-openapi.${system};
          module-docs = pkgs.callPackage ./packaging/check-module-docs.nix {
            inherit (self) nixosModules darwinModules;
          };
        })
      );

      packages = forEachSystem (
        system:
        let
          inherit (packageSetsForSystem.${system}) hydraComponents;
        in
        removeAttrs hydraComponents nonPackageAttrs
        // {
          default = hydraComponents.hydra-tests;
        }
        // nixpkgs.lib.optionalAttrs (system == "x86_64-linux") (
          nixpkgs.lib.mapAttrs' (
            crossSystem: packageSets:
            nixpkgs.lib.nameValuePair "hydra-builder-${crossSystem}" packageSets.hydraComponents.hydra-builder
          ) packageSetsForCross.${system}
        )
      );

      devShells = forEachSystem (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
        in
        {
          default = import ./packaging/dev-shell.nix {
            inherit pkgs;
            inherit (self.packages.${system})
              nix-perl
              hydra-perl
              hydra-static
              hydra
              hydra-notify
              hydra-evaluator-helpers
              hydra-tests
              hydra-manual
              hydra-perl-linters
              hydra-queue-runner
              hydra-builder
              hydra-evaluator
              hydra-ad-hoc
              hydra-cargo-deps
              nix-eval-jobs
              ;
          };
        }
      );

      nixosModules = import ./nixos-modules {
        flakePackages = packages;
      };

      darwinModules = import ./darwin-modules {
        flakePackages = packages;
      };

      formatter = forEachSystem (system: (treefmtEval system).config.build.wrapper);

      nixosConfigurations.container = nixpkgs.lib.nixosSystem {
        system = "x86_64-linux";
        modules = [
          self.nixosModules.hydra
          self.nixosModules.hydraProxy
          {
            system.configurationRevision = self.lastModifiedDate;

            boot.isContainer = true;
            networking.useDHCP = false;
            networking.firewall.allowedTCPPorts = [ 80 ];
            networking.hostName = "hydra";

            services.hydra-dev.enable = true;
            services.hydra-dev.settings = {
              base_uri = "http://hydra.example.org";
              notification_sender = "admin@hydra.example.org";
              use-substitutes = true;
            };

            services.hydra-queue-runner-dev.enable = true;

            services.hydra-queue-builder-dev.enable = true;
            services.hydra-queue-builder-dev.queueRunnerAddr = "http://[::1]:50051";
            systemd.services.hydra-queue-builder-dev.after = [ "hydra-queue-runner-dev.service" ];

            services.postgresql.enable = true;

            # The following is to work around the following error from hydra-server:
            #   [error] Caught exception in engine "Cannot determine local time zone"
            time.timeZone = "UTC";
          }
        ];
      };

    };
}
