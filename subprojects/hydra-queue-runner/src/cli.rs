//! Binary-only command-line parsing. This is the only module that depends
//! on `clap`; keeping it out of the library crate means the library (and
//! its examples) compile without argument parsing pulled in.

use clap::Parser;

use server_utils::{BindSocket, MtlsConfig};

#[derive(Parser, Debug)]
#[clap(author, version, about, long_about = None)]
pub struct Cli {
    /// REST server bind, either a `SocketAddr` or `-` to use `ListenFD` (systemd socket activation)
    #[clap(short, long, default_value = "[::1]:8080")]
    pub rest_bind: BindSocket,

    /// GRPC server bind, either a `SocketAddr`, a Path for a Unix Socket or `-` to use `ListenFD` (systemd socket activation, TCP or Unix)
    #[clap(short, long, default_value = "[::1]:50051")]
    pub grpc_bind: BindSocket,

    /// Config path
    #[clap(short, long, default_value = "config.toml")]
    pub config_path: String,

    #[command(flatten)]
    pub mtls: MtlsConfig,

    /// Dangerous to disable this, this is only implemented so we can manually trigger only one build
    #[clap(long, default_value_t = false)]
    pub disable_queue_monitor_loop: bool,
}

impl Default for Cli {
    fn default() -> Self {
        Self::new()
    }
}

impl Cli {
    #[must_use]
    pub fn new() -> Self {
        Self::parse()
    }
}
