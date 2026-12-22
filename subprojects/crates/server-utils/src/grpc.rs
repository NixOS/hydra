use std::path::PathBuf;

use tonic::service::Routes;
use tonic::transport::{Certificate, Identity, ServerTlsConfig};
use tower::ServiceBuilder;

use crate::{Error, Listener, TokenEntry};

/// mTLS material for a gRPC server. Set all three paths or none.
#[derive(Debug, Clone, Default, clap::Args)]
pub struct MtlsConfig {
    /// Path to Server cert
    #[arg(long, requires_all = ["server_key_path", "client_ca_cert_path"])]
    pub server_cert_path: Option<PathBuf>,

    /// Path to Server key
    #[arg(long, requires_all = ["server_cert_path", "client_ca_cert_path"])]
    pub server_key_path: Option<PathBuf>,

    /// Path to Client ca cert
    #[arg(long, requires_all = ["server_cert_path", "server_key_path"])]
    pub client_ca_cert_path: Option<PathBuf>,
}

impl MtlsConfig {
    /// Server TLS config requiring client certificates signed by the
    /// configured CA. `None` if mTLS is not configured.
    #[tracing::instrument(skip(self), err)]
    pub async fn server_tls_config(&self) -> Result<Option<ServerTlsConfig>, Error> {
        let (Some(cert), Some(key), Some(ca)) = (
            &self.server_cert_path,
            &self.server_key_path,
            &self.client_ca_cert_path,
        ) else {
            return Ok(None);
        };
        let read = |p: &PathBuf| fs_err::tokio::read_to_string(p.clone());
        let ca = read(ca).await.map_err(Error::Mtls)?;
        let cert = read(cert).await.map_err(Error::Mtls)?;
        let key = read(key).await.map_err(Error::Mtls)?;
        Ok(Some(
            ServerTlsConfig::new()
                .identity(Identity::from_pem(cert, key))
                .client_ca_root(Certificate::from_pem(ca)),
        ))
    }
}

/// The bearer tokens a [`TokenAuth`] accepts.
pub trait TokenList {
    /// Whether tokens are checked at all.
    fn enabled(&self) -> bool;
    fn find(&self, token: &str) -> Option<TokenEntry>;
}

/// A fixed list. `None` disables the check.
impl TokenList for Option<Vec<TokenEntry>> {
    fn enabled(&self) -> bool {
        self.is_some()
    }

    fn find(&self, token: &str) -> Option<TokenEntry> {
        self.iter().flatten().find(|e| e.token == token).cloned()
    }
}

/// Interceptor that admits requests whose `authorization: Bearer <token>`
/// header names a token in `T`. It stores the matching [`TokenEntry`] in the
/// request extensions.
#[derive(Debug, Clone)]
pub struct TokenAuth<T>(pub T);

impl<T: TokenList> tonic::service::Interceptor for TokenAuth<T> {
    fn call(&mut self, mut req: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
        if !self.0.enabled() {
            return Ok(req);
        }
        let entry = req
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .and_then(|t| self.0.find(t))
            .ok_or_else(|| tonic::Status::unauthenticated("No valid auth token"))?;
        req.extensions_mut().insert(entry);
        Ok(req)
    }
}

/// Errors from gRPC server setup and serving.
#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error("gRPC transport error")]
    Transport(#[from] tonic::transport::Error),
    #[error("loading mTLS certificate and identity")]
    Mtls(#[from] Error),
    #[error("reflection service: {0}")]
    Reflection(#[from] tonic_reflection::server::Error),
}

/// Serves `routes` on `listener` with request tracing, the health service
/// and reflection for `file_descriptor_set`. Uses mTLS if `mtls` is set.
pub async fn serve(
    listener: Listener,
    routes: Routes,
    mtls: &MtlsConfig,
    file_descriptor_set: &'static [u8],
) -> Result<(), ServeError> {
    let mut server = tonic::transport::Server::builder();
    if let Some(tls) = mtls.server_tls_config().await? {
        tracing::info!("Using mtls");
        server = server.tls_config(tls)?;
    }
    let reflection = tonic_reflection::server::Builder::configure()
        .register_encoded_file_descriptor_set(file_descriptor_set)
        .build_v1()?;
    let (_health_reporter, health) = tonic_health::server::health_reporter();

    let grpc_router = server
        .layer(
            ServiceBuilder::new()
                .layer(
                    tower_http::trace::TraceLayer::new_for_grpc().make_span_with(
                        tower_http::trace::DefaultMakeSpan::new()
                            .level(tracing::Level::INFO)
                            .include_headers(false),
                    ),
                )
                .map_request(hydra_tracing::propagate::accept_trace),
        )
        .add_routes(routes.add_service(health).add_service(reflection));

    match listener {
        Listener::Tcp(l) => {
            grpc_router
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(l))
                .await?;
        }
        Listener::Unix(l) => {
            grpc_router
                .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(l))
                .await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::MtlsConfig;

    #[derive(Parser)]
    struct Cli {
        #[command(flatten)]
        mtls: MtlsConfig,
    }

    #[test]
    fn mtls_args_are_all_or_none() {
        let parse = |args: &[&str]| Cli::try_parse_from(["x"].iter().chain(args)).is_ok();
        assert!(parse(&[]));
        assert!(parse(&[
            "--server-cert-path=c",
            "--server-key-path=k",
            "--client-ca-cert-path=ca",
        ]));
        assert!(!parse(&["--server-cert-path=c"]));
        assert!(!parse(&["--server-cert-path=c", "--server-key-path=k"]));
        assert!(!parse(&["--client-ca-cert-path=ca"]));
    }
}
