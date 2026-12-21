use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;

use listenfd::ListenFd;
use tokio::net::{TcpListener, UnixListener};

/// Where a server listens: a `SocketAddr`, `-` for systemd socket
/// activation, anything else a Unix socket path.
#[derive(Debug, Clone)]
pub enum BindSocket {
    Tcp(SocketAddr),
    Unix(PathBuf),
    ListenFd,
}

impl std::str::FromStr for BindSocket {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(match s.parse::<SocketAddr>() {
            Ok(addr) => Self::Tcp(addr),
            Err(_) if s == "-" => Self::ListenFd,
            Err(_) => Self::Unix(s.into()),
        })
    }
}

impl BindSocket {
    /// Binds the socket, replacing a stale Unix socket file. For
    /// [`Self::ListenFd`] it takes the inherited socket, see
    /// [`InheritedSockets::take`].
    pub async fn listen(
        &self,
        inherited: &mut InheritedSockets,
        name: &str,
        fallback: usize,
    ) -> io::Result<Listener> {
        Ok(match self {
            Self::Tcp(addr) => Listener::Tcp(TcpListener::bind(addr).await?),
            Self::Unix(path) => {
                let _ = std::fs::remove_file(path);
                Listener::Unix(UnixListener::bind(path)?)
            }
            Self::ListenFd => inherited.take(name, fallback)?,
        })
    }
}

#[derive(Debug)]
pub enum Listener {
    Tcp(TcpListener),
    Unix(UnixListener),
}

impl std::fmt::Display for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp(l) => match l.local_addr() {
                Ok(addr) => write!(f, "{addr}"),
                Err(e) => write!(f, "tcp:<unknown: {e}>"),
            },
            Self::Unix(l) => match l.local_addr() {
                Ok(addr) => match addr.as_pathname() {
                    Some(path) => write!(f, "unix:{}", path.display()),
                    None => write!(f, "unix:<unnamed>"),
                },
                Err(e) => write!(f, "unix:<unknown: {e}>"),
            },
        }
    }
}

/// Sockets passed by systemd socket activation. Create only one per
/// process, because [`ListenFd::from_env`] clears the variables it reads.
#[allow(missing_debug_implementations)]
pub struct InheritedSockets {
    fds: ListenFd,
    names: Vec<String>,
}

impl InheritedSockets {
    #[must_use]
    pub fn from_env() -> Self {
        Self {
            fds: ListenFd::from_env(),
            names: std::env::var("LISTEN_FDNAMES")
                .unwrap_or_default()
                .split(':')
                .map(String::from)
                .collect(),
        }
    }

    /// Takes the TCP or Unix socket named `name`, as set by
    /// `FileDescriptorName=` in the socket unit. Falls back to index
    /// `fallback` if no socket has that name.
    pub fn take(&mut self, name: &str, fallback: usize) -> io::Result<Listener> {
        let idx = self
            .names
            .iter()
            .position(|n| n == name)
            .unwrap_or(fallback);
        // On a type mismatch `take_*` leaves the fd in place, so both can
        // be tried.
        if let Ok(Some(l)) = self.fds.take_tcp_listener(idx) {
            l.set_nonblocking(true)?;
            return Ok(Listener::Tcp(TcpListener::from_std(l)?));
        }
        let l = self.fds.take_unix_listener(idx)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no inherited TCP or Unix socket at index {idx} for {name}"),
            )
        })?;
        l.set_nonblocking(true)?;
        Ok(Listener::Unix(UnixListener::from_std(l)?))
    }
}
