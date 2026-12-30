# A producer of a `.drv` and a consumer of what that `.drv` builds, as in
# `dyn-drv.nix`, shared by `dyn-drv-prebuilt-producer.nix` and
# `dyn-drv-prebuilt-consumer.nix` so both see the same producer.
let
  cfg = import ./config.nix;

  hello = cfg.mkContentAddressedDerivation {
    name = "prebuilt-hello";
    builder = "/bin/sh";
    args = [
      "-c"
      ''
        mkdir -p "$out"
        echo "saving greeting to output: $GREETING" > $out/result
      ''
    ];
    GREETING = "XXXX derivation";
  };

  # Its output is `hello`'s `.drv`, with the greeting rewritten so the
  # derivation it names differs from the statically known one.
  producingDrv = cfg.mkDerivation {
    name = "prebuilt-hello.drv";
    builder = "/bin/sh";
    args = [
      "-c"
      ''
        tr X Y < ${builtins.unsafeDiscardOutputDependency hello.drvPath} > "$out"
      ''
    ];
    __contentAddressed = true;
    outputHashMode = "text";
    outputHashAlgo = "sha256";
  };
in
{
  inherit producingDrv;

  consumer = cfg.mkContentAddressedDerivation {
    name = "dyn-drv-prebuilt-consumer";
    builder = "/bin/sh";
    args = [
      "-c"
      ''
        result=${builtins.outputOf producingDrv.outPath "out"}
        case "$(cat "$result/result")" in
          *YYYY*) ;;
          *) echo "expected YYYY in result" >&2; exit 1 ;;
        esac
        cp -r "$result" $out
      ''
    ];
  };
}
