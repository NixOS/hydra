# The scope holding every component hydra itself builds, on top of a Nix
# component set. Like Nix's own `packaging/components.nix`, this is the scope
# function; the caller applies `makeScope`.
{
  version,
  releaseVersion,
  craneLib,
  # Source of the `nix-eval-jobs` flake input, which carries its own package.nix.
  nix-eval-jobs-src,
  # The flake itself, which `hydra` wants unfiltered for its version stamp.
  rawSrc,
  nixComponents,
}:

self': {
  inherit version releaseVersion;
  rustWorkspace = self'.callPackage ./rust-workspace.nix {
    inherit craneLib;
  };
  hydra-cargo-deps = self'.rustWorkspace.cargoArtifacts;
  hydra-clippy = self'.rustWorkspace.clippy;
  hydra-clippy-all = self'.rustWorkspace.clippyAll;
  hydra-rust-tests = self'.rustWorkspace.tests;
  nix-eval-jobs = self'.callPackage nix-eval-jobs-src {
    inherit nixComponents;
  };
  nix-perl = self'.callPackage ../subprojects/nix-perl/package.nix {
    inherit (nixComponents) nix-store;
  };
  hydra-perl = self'.callPackage ../subprojects/hydra/package.nix {
    inherit nixComponents rawSrc;
  };
  hydra-static = self'.callPackage ../subprojects/hydra-static/package.nix { };
  inherit
    (self'.callPackage ../subprojects/hydra/wrappers.nix {
      inherit nixComponents;
    })
    hydra
    hydra-notify
    hydra-evaluator-helpers
    ;
  # Which programs each of Hydra's programs runs; not a package.
  hydraPrograms = self'.callPackage ./programs.nix {
    nix = nixComponents.nix-cli;
  };
  hydra-tests = self'.callPackage ../subprojects/hydra-tests/package.nix {
    inherit nixComponents;
  };
  hydra-manual = self'.callPackage ../subprojects/hydra-manual/package.nix { };
  hydra-perl-linters = self'.callPackage ../subprojects/hydra-perl-linters/package.nix { };
  inherit (self'.rustWorkspace)
    hydra-queue-runner
    hydra-builder
    hydra-evaluator
    hydra-ws
    hydra-ad-hoc
    ;
}
