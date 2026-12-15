{
  stdenv,
  lib,
  meson,
  ninja,
  perl,
  hydra-perl-linters,
}:

# Lints Hydra's Perl by running the `run-perl-linters` meson test, the same
# one the top-level `meson test` runs locally. `hydra-perl-linters` is an
# input so that its own tests, of the policies, pass first.
stdenv.mkDerivation (finalAttrs: {
  name = "check-perlcritic";

  strictDeps = true;
  __structuredAttrs = true;

  # The linting project, its configuration, and what it lints.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../version.txt
      ../.perlcriticrc
      ../subprojects/run-perl-linters
      ../subprojects/hydra
      ../subprojects/hydra-perl-linters
      ../subprojects/hydra-tests
      ../subprojects/nix-perl
      ../scripts
    ];
  };

  sourceRoot = "${finalAttrs.src.name}/subprojects/run-perl-linters";

  nativeBuildInputs = [
    meson
    ninja
    perl
    hydra-perl-linters
  ];

  doCheck = true;

  # Linting builds and installs nothing.
  installPhase = ''
    touch $out
  '';
})
