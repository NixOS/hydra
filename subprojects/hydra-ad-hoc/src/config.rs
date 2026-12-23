//! Command line and TOML configuration, shaped like that of `hydra-ws`
//! and `hydra-queue-runner`. The sockets to listen on and the mTLS
//! material come from the command line. Everything else comes from a TOML
//! file, and a missing file means all defaults.

use std::path::PathBuf;

use clap::Parser;
use harmonia_store_path::StoreDir;
use server_utils::{BindSocket, InheritedSockets, Listener, MtlsConfig, TokenEntry};
use tokio::net::UnixListener;

/// Where the nix daemon socket comes from.
#[derive(Debug, Clone)]
pub(crate) enum DaemonSocket {
    /// Create the socket file ourselves.
    Path(PathBuf),
    /// Take it from systemd socket activation (`--socket -`).
    ListenFd,
}

impl std::fmt::Display for DaemonSocket {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Path(path) => write!(f, "unix:{}", path.display()),
            Self::ListenFd => write!(f, "listen-fd"),
        }
    }
}

impl std::str::FromStr for DaemonSocket {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(if s == "-" {
            Self::ListenFd
        } else {
            Self::Path(s.into())
        })
    }
}

impl DaemonSocket {
    /// Takes the Unix socket named `daemon` from systemd socket activation.
    pub(crate) fn inherited(inherited: &mut InheritedSockets) -> std::io::Result<UnixListener> {
        match inherited.take("daemon", 0)? {
            Listener::Unix(l) => Ok(l),
            Listener::Tcp(_) => Err(std::io::Error::other(
                "inherited daemon socket is not a Unix socket",
            )),
        }
    }
}

#[derive(Parser, Debug)]
#[command(about = "Nix daemon proxy that turns build requests into ad-hoc Hydra builds")]
pub(crate) struct Cli {
    /// Unix socket to listen on for nix daemon connections, or `-` to
    /// inherit one from systemd socket activation.
    #[arg(short, long, default_value = "/tmp/hydra-ad-hoc.sock")]
    pub socket: DaemonSocket,

    /// Config path
    #[arg(short, long, default_value = "ad-hoc.toml")]
    pub config_path: String,

    /// Serve the `adhoc.v1.AdhocService` gRPC API on a `SocketAddr`, a
    /// Unix socket path, or `-` to inherit the socket named `grpc` from
    /// systemd. Not served when absent.
    #[arg(long)]
    pub grpc_bind: Option<BindSocket>,

    #[command(flatten)]
    pub mtls: MtlsConfig,
}

fn default_db_url() -> secrecy::SecretString {
    db::DEFAULT_LOCAL_URL.into()
}

const fn default_max_db_connections() -> u32 {
    4
}

fn default_upstream_socket() -> PathBuf {
    "/nix/var/nix/daemon-socket/socket".into()
}

fn default_data_dir() -> PathBuf {
    "/var/lib/hydra".into()
}

/// A jobset, written `project:jobset` like elsewhere in Hydra's config.
#[derive(Debug, Clone, PartialEq, Eq, Hash, serde::Deserialize)]
#[serde(try_from = "String")]
pub(crate) struct JobsetName {
    pub project: String,
    pub jobset: String,
}

impl TryFrom<String> for JobsetName {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        match s.split_once(':') {
            Some((project, jobset))
                if !project.is_empty() && !jobset.is_empty() && !jobset.contains(':') =>
            {
                Ok(Self {
                    project: project.to_owned(),
                    jobset: jobset.to_owned(),
                })
            }
            _ => Err(format!("expected `project:jobset`, got `{s}`")),
        }
    }
}

impl std::fmt::Display for JobsetName {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:{}", self.project, self.jobset)
    }
}

/// Main configuration of the application
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AppConfig {
    #[serde(default = "default_db_url")]
    db_url: secrecy::SecretString,

    #[serde(default = "default_max_db_connections")]
    max_db_connections: u32,

    /// Upstream nix daemon socket to proxy read operations to.
    #[serde(default = "default_upstream_socket")]
    upstream_socket: PathBuf,

    /// Nix store directory.
    #[serde(default)]
    store_dir: StoreDir,

    /// Hydra data directory; step logs are read from its `build-logs`.
    #[serde(default = "default_data_dir")]
    hydra_data_dir: PathBuf,

    /// Files holding the bearer tokens the gRPC API accepts. Unset disables
    /// the token check.
    #[serde(default)]
    token_paths: Option<Vec<PathBuf>>,

    /// Jobsets the gRPC API may create builds in and report on, written
    /// `project:jobset`. Missing ones are created as hidden jobsets at
    /// startup.
    #[serde(default)]
    jobsets: Vec<JobsetName>,
}

impl TryFrom<AppConfig> for App {
    type Error = server_utils::Error;

    fn try_from(val: AppConfig) -> Result<Self, Self::Error> {
        Ok(Self {
            db_url: std::env::var(db::URL_ENV_VAR)
                .map(secrecy::SecretString::from)
                .unwrap_or(val.db_url),
            max_db_connections: val.max_db_connections,
            upstream_socket: val.upstream_socket,
            store_dir: val.store_dir,
            log_prefix: val.hydra_data_dir.join("build-logs"),
            token_list: server_utils::load_token_list(val.token_paths.as_deref())?,
            jobsets: val.jobsets,
        })
    }
}

#[derive(Debug)]
pub(crate) struct App {
    pub db_url: secrecy::SecretString,
    pub max_db_connections: u32,
    pub upstream_socket: PathBuf,
    pub store_dir: StoreDir,
    pub log_prefix: PathBuf,
    pub token_list: Option<Vec<TokenEntry>>,
    pub jobsets: Vec<JobsetName>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ConfigError {
    #[error("Failed to parse TOML from '{path}': {source}")]
    ParseToml {
        path: String,
        source: toml::de::Error,
    },

    #[error("Failed to parse default config: {0}")]
    ParseDefault(toml::de::Error),

    #[error("Failed to read config from '{path}': {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },

    #[error(transparent)]
    Tokens(#[from] server_utils::Error),
}

impl App {
    #[tracing::instrument(err)]
    pub(crate) fn init(filepath: &str) -> Result<Self, ConfigError> {
        tracing::info!("Trying to load file: {filepath}");
        let toml: AppConfig = match fs_err::read_to_string(filepath) {
            Ok(content) => toml::from_str(&content).map_err(|e| ConfigError::ParseToml {
                path: filepath.to_string(),
                source: e,
            })?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                tracing::warn!("no config file found at '{filepath}'! Using default config");
                toml::from_str("").map_err(ConfigError::ParseDefault)?
            }
            Err(e) => {
                return Err(ConfigError::Read {
                    path: filepath.to_string(),
                    source: e,
                });
            }
        };
        tracing::info!("Loaded config: {toml:?}");
        Ok(toml.try_into()?)
    }
}
