{
  stdenv,
  lib,
  version,
  perlPackages,
  perl,
  meson,
  ninja,
}:

# Hydra's own perlcritic policies, as a Perl library, tested here by this
# subproject's meson tests. Running them over Hydra's code is
# `run-perl-linters`, which `packaging/check-perlcritic.nix` builds.
stdenv.mkDerivation (finalAttrs: {
  pname = "hydra-perl-linters";
  inherit version;

  src = lib.fileset.toSource {
    root = ../..;
    fileset = lib.fileset.unions [
      ../../subprojects/hydra-perl-linters
      ../../scripts/yath-job-count.pl
      ../../version.txt
    ];
  };

  sourceRoot = "${finalAttrs.src.name}/subprojects/hydra-perl-linters";

  strictDeps = true;
  __structuredAttrs = true;

  # Perl::Critic is here rather than in `nativeCheckInputs`, which the tests
  # need it in, because the dev shell takes `nativeBuildInputs`, and its
  # top-level `meson test` runs perlcritic too.
  nativeBuildInputs = [
    meson
    ninja
    perl
    perlPackages.PerlCriticCommunity
  ];

  # The policies are run by Perl::Critic, so whoever runs them needs it too.
  propagatedBuildInputs = [
    perlPackages.PerlCriticCommunity
  ];

  # `perlPackages.Test2Harness`, which provides `yath`, is marked broken for
  # Darwin.
  doCheck = !stdenv.hostPlatform.isDarwin;

  nativeCheckInputs = [
    perlPackages.Test2Harness
  ];

  mesonFlags = [
    (lib.mesonEnable "tests" finalAttrs.finalPackage.doCheck)
  ];

  meta.description = "Hydra's perlcritic policies";
})
