//! Hydra as one giant nix daemon: a nix-daemon protocol endpoint for
//! ad hoc jobs and ad hoc store usage. This is a new, optional and
//! still experimental component; nothing else in Hydra depends on it.
//!
//! A client that speaks the
//! protocol — `nix-build`, `nix-store --realise` — asks its store to
//! realise a derivation and blocks. Pointing it at this socket makes
//! that request land in Hydra's `Builds` table instead of building
//! locally, so the queue runner and its builders do the host-side
//! work. Read operations and store uploads are proxied to an upstream
//! nix-daemon.
//!
//! Such a request carries no context, so every build it asks for is
//! filed under one hidden `adhoc/adhoc` jobset (see [`AdhocSubmitter`]).
//!
//! With `--grpc-bind` it also serves `adhoc.v1.AdhocService`, see
//! [`grpc`]. External evaluators such as ofborg use it to queue builds in
//! their own jobsets and poll their status.

mod config;
mod grpc;
mod handler;
mod logs;
mod queries;
mod server;
mod submit;
mod waiter;

use clap::Parser;
use color_eyre::eyre;
use secrecy::ExposeSecret as _;

use crate::handler::HydraDaemonHandler;
use crate::logs::LogSource;
use crate::server::DaemonServer;
use crate::waiter::BuildWaiter;

use crate::config::{App, Cli, DaemonSocket};
use crate::grpc::AdhocGrpc;
use crate::submit::AdhocSubmitter;

#[tokio::main]
async fn main() -> eyre::Result<()> {
    let _tracing_guard = hydra_tracing::init()?;

    let cli = Cli::parse();
    let config = App::init(&cli.config_path)?;
    let store_dir = config.store_dir;
    let database =
        db::Database::new(config.db_url.expose_secret(), config.max_db_connections).await?;
    let waiter = BuildWaiter::start(&database).await?;
    let submitter = AdhocSubmitter::new(database.clone()).await?;
    let logs = LogSource {
        db: database.clone(),
        store_dir: store_dir.clone(),
        log_prefix: config.log_prefix.clone(),
        tails: std::sync::Arc::new(build_logs::tailer::TailManager::new(
            std::time::Duration::from_secs(5),
        )),
    };
    let grpc_service = AdhocGrpc::new(
        database.clone(),
        daemon_client_utils::DaemonConnector::new(&config.upstream_socket, store_dir.clone()),
        &config.jobsets,
    )
    .await?;
    let handler = HydraDaemonHandler::new(
        store_dir.clone(),
        database,
        &config.upstream_socket,
        waiter,
        submitter,
        logs,
    );

    let mut inherited = server_utils::InheritedSockets::from_env();
    let server = match &cli.socket {
        DaemonSocket::Path(path) => DaemonServer::bind(handler, path, store_dir)?,
        DaemonSocket::ListenFd => DaemonServer::from_listener(
            handler,
            DaemonSocket::inherited(&mut inherited)?,
            store_dir,
        ),
    };
    tracing::info!(bind = %cli.socket);

    let grpc = match &cli.grpc_bind {
        Some(bind) => {
            let listener = bind.listen(&mut inherited, "grpc", 1).await?;
            tracing::info!(grpc_bind = %listener);
            Some(grpc::serve(
                listener,
                grpc_service,
                config.token_list,
                &cli.mtls,
            ))
        }
        None => None,
    };

    let _notify = sd_notify::notify(&[
        sd_notify::NotifyState::Status("Running"),
        sd_notify::NotifyState::Ready,
    ]);

    let daemon = async { Ok(server.serve().await?) };
    match grpc {
        Some(grpc) => {
            tokio::try_join!(daemon, grpc)?;
        }
        None => daemon.await?,
    }
    Ok(())
}
