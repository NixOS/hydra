# Renders the option docs of Hydra's NixOS and nix-darwin modules the way
# `documentation.nixos.options.warningsAreErrors` does, so an option without a
# description or with a default that can't be rendered fails the check.
{
  lib,
  pkgs,
  nixosOptionsDoc,
  runCommand,
  nixosModules,
  darwinModules,
}:
let
  src = toString ../.;
  ours = opt: lib.any (d: lib.hasPrefix src (toString d)) opt.declarations;

  docsFor =
    options:
    (nixosOptionsDoc {
      inherit options;
      # Only document what Hydra declares, not the rest of NixOS.
      transformOptions = opt: opt // { visible = opt.visible && ours opt; };
    }).optionsJSON;

  nixos = import (pkgs.path + "/nixos/lib/eval-config.nix") {
    inherit (pkgs.stdenv.hostPlatform) system;
    modules = [
      nixosModules.hydra
      nixosModules.postgresql
    ];
  };

  # nix-darwin isn't a flake input. Its options aren't needed to render ours,
  # so evaluate the darwin modules alone and ignore their config.
  darwin = lib.evalModules {
    modules = lib.attrValues darwinModules ++ [
      {
        _module.check = false;
        _module.args.pkgs = pkgs;
      }
    ];
  };
in
runCommand "check-module-docs" { } ''
  mkdir $out
  ln -s ${docsFor nixos.options} $out/nixos
  ln -s ${docsFor darwin.options} $out/darwin
''
