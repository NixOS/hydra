# Only the producer, to be built before the consumer is queued.
{ producer = (import ./dyn-drv-prebuilt-common.nix).producingDrv; }
