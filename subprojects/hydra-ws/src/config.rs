use std::path::PathBuf;
use std::pin::Pin;
use std::task::{Context, Poll};

use clap::Parser;
use server_utils::{BindSocket, Listener};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpStream, UnixStream};

pub(crate) async fn accept(listener: &Listener) -> std::io::Result<Stream> {
    Ok(match listener {
        Listener::Tcp(l) => Stream::Tcp(l.accept().await?.0),
        Listener::Unix(l) => Stream::Unix(l.accept().await?.0),
    })
}

#[derive(Debug)]
pub(crate) enum Stream {
    Tcp(TcpStream),
    Unix(UnixStream),
}

impl AsyncRead for Stream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_read(cx, buf),
            Self::Unix(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for Stream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_write(cx, buf),
            Self::Unix(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_flush(cx),
            Self::Unix(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Tcp(s) => Pin::new(s).poll_shutdown(cx),
            Self::Unix(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

#[derive(Parser, Debug)]
#[clap(
    author,
    version,
    about,
    long_about = None,
)]
pub(crate) struct Cli {
    /// Address to bind the WebSocket server
    #[arg(short, long, default_value = "[::1]:9283")]
    pub bind: BindSocket,

    /// Config path
    #[clap(short, long, default_value = "ws-config.toml")]
    pub config_path: String,
}

impl Default for Cli {
    fn default() -> Self {
        Self::new()
    }
}

impl Cli {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::parse()
    }
}

fn default_pg_socket_url() -> secrecy::SecretString {
    "postgres://hydra@%2Frun%2Fpostgresql:5432/hydra".into()
}

const fn default_max_db_connections() -> u32 {
    128
}

const fn default_idle_grace() -> u64 {
    128
}

fn default_data_dir() -> PathBuf {
    "/tmp/hydra".into()
}

/// Main configuration of the application
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AppConfig {
    #[serde(default = "default_pg_socket_url")]
    db_url: secrecy::SecretString,

    #[serde(default = "default_max_db_connections")]
    max_db_connections: u32,

    #[serde(default = "default_idle_grace")]
    idle_grace: u64,

    #[serde(default = "default_data_dir")]
    hydra_data_dir: PathBuf,
}

impl From<AppConfig> for App {
    fn from(val: AppConfig) -> Self {
        let hydra_log_dir = val.hydra_data_dir.join("build-logs");
        Self {
            db_url: std::env::var("HYDRA_DATABASE_URL")
                .map(secrecy::SecretString::from)
                .unwrap_or(val.db_url),
            max_db_connections: val.max_db_connections,
            idle_grace: val.idle_grace,
            log_prefix: hydra_log_dir,
        }
    }
}

#[derive(Debug)]
pub(crate) struct App {
    pub db_url: secrecy::SecretString,
    pub max_db_connections: u32,
    pub idle_grace: u64,
    pub log_prefix: PathBuf,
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
        Ok(toml.into())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn missing_config_falls_back_to_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.toml");
        let app = App::init(path.to_str().unwrap()).expect("missing file should use defaults");
        assert!(app.log_prefix.ends_with("build-logs"));
    }

    #[test]
    fn unreadable_config_is_an_error_not_a_silent_default() {
        let dir = tempfile::tempdir().unwrap();
        let err = App::init(dir.path().to_str().unwrap())
            .expect_err("a directory must not be treated as a missing config");
        assert!(matches!(err, ConfigError::Read { .. }), "got {err:?}");
    }
}
