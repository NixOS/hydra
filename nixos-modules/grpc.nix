# gRPC listener and mTLS options for the queue runner and hydra-ad-hoc, plus
# the socket unit and CLI arguments built from them. systemd always passes
# the listener in, so the service gets `--grpc-bind -`.
{ lib }:

{
  # Listener options. `unit` is the service's systemd unit name.
  listenerOptions =
    { unit, port }:
    {
      address = lib.mkOption {
        type = lib.types.singleLineStr;
        default = "[::1]";
        description = "The IP address the gRPC listener should bind to.";
      };

      port = lib.mkOption {
        description = "Which gRPC port this app should listen on.";
        type = lib.types.port;
        default = port;
      };

      unixSocket = lib.mkOption {
        description = ''
          Listen on this Unix socket instead of `address`/`port`, e.g. behind a
          reverse proxy. Set `SocketUser`, `SocketGroup` and `SocketMode` in
          `systemd.sockets.${unit}-grpc.socketConfig` to control its
          ownership and mode.
        '';
        type = lib.types.nullOr lib.types.path;
        default = null;
        example = "/run/${unit}-grpc.sock";
      };
    };

  mtlsOption = lib.mkOption {
    description = "mTLS options for the gRPC listener";
    default = null;
    type = lib.types.nullOr (
      lib.types.submodule {
        options = {
          serverCertPath = lib.mkOption {
            description = "Server certificate path";
            type = lib.types.path;
          };
          serverKeyPath = lib.mkOption {
            description = "Server key path";
            type = lib.types.path;
          };
          clientCaCertPath = lib.mkOption {
            description = "Client ca certificate path";
            type = lib.types.path;
          };
        };
      }
    );
  };

  args =
    mtls:
    [
      "--grpc-bind"
      "-"
    ]
    ++ lib.optionals (mtls != null) [
      "--server-cert-path"
      mtls.serverCertPath
      "--server-key-path"
      mtls.serverKeyPath
      "--client-ca-cert-path"
      mtls.clientCaCertPath
    ];

  # The `${unit}-grpc` socket unit.
  socket =
    {
      unit,
      description,
      listener,
    }:
    {
      inherit description;
      wantedBy = [ "sockets.target" ];
      socketConfig = {
        ListenStream = lib.defaultTo "${listener.address}:${toString listener.port}" listener.unixSocket;
        FileDescriptorName = "grpc";
        Service = "${unit}.service";
      };
    };
}
