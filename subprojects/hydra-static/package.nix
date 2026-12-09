{
  stdenv,
  lib,
  version,
  meson,
  ninja,
  unzip,
}:

stdenv.mkDerivation (finalAttrs: {
  pname = "hydra-static";
  inherit version;

  src = lib.fileset.toSource {
    root = ../..;
    fileset = lib.fileset.unions [
      ../../subprojects/hydra-static
      ../../version.txt
    ];
  };

  sourceRoot = "${finalAttrs.src.name}/subprojects/hydra-static";

  strictDeps = true;
  __structuredAttrs = true;

  nativeBuildInputs = [
    meson
    ninja
    unzip
  ];

  meta.description = "Hydra's web app's static files";
})
