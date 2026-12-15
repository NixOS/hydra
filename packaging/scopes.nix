# The `nixDependencies`, `nixComponents` and `hydraComponents` scopes for a
# given `pkgs`, spliced for cross compilation. The first two come from Nix's
# own `packaging/scopes.nix`; this adds `hydraComponents` on top.
{
  lib,
  version,
  releaseVersion,
  crane,
  # Source of the `nix` flake input.
  nix-src,
  # Source of the `nix-eval-jobs` flake input.
  nix-eval-jobs-src,
  # The flake itself, which `hydra` wants unfiltered for its version stamp.
  rawSrc,
}:

let
  nixScopes = import (nix-src + "/packaging/scopes.nix") {
    inherit lib;
    officialRelease = true;
    src = nix-src;
  };
in

rec {
  packageSetsFor =
    args@{
      pkgs,
      getStdenv ? pkgs: pkgs.stdenv,
    }:
    let
      inherit (nixScopes.packageSetsFor args) nixDependencies nixComponents;

      hydraComponentsSplices = lib.mapCrossIndex (
        pkgs': (packageSetsFor (args // { pkgs = pkgs'; })).hydraComponents
      ) (lib.renameCrossIndexFrom "pkgs" pkgs);

      # Also on Nix's dependencies, so things that link Nix agree on
      # libraries.
      hydraComponents =
        lib.makeScopeWithSplicing'
          {
            inherit (pkgs) splicePackages;
            inherit (nixDependencies) newScope;
          }
          {
            otherSplices = lib.renameCrossIndexTo "self" hydraComponentsSplices;
            f = import ./components.nix {
              inherit
                version
                releaseVersion
                nixComponents
                nix-eval-jobs-src
                rawSrc
                ;
              craneLib = crane.mkLib pkgs;
            };
          };

      # Some splices, like `pkgsTargetTarget`, are largely empty package sets
      # without `newScope` (or even `lib`, hence the `lib` argument above);
      # give empty scopes for those, as Nix does.
      fixup = lib.mapAttrs (k: v: if !(pkgs ? newScope) then { } else v);
    in
    fixup {
      inherit nixDependencies;
      inherit nixComponents;
      inherit hydraComponents;
    };
}
