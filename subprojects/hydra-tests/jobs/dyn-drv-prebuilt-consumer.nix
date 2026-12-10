# The consumer, queued after its producer has already been built.
{ consumer = (import ./dyn-drv-prebuilt-common.nix).consumer; }
