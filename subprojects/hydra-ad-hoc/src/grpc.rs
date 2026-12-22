//! `adhoc.v1.AdhocService`, which queues builds for an external evaluator
//! such as ofborg.
//!
//! The evaluator uploads its `.drv` closure into the upstream store with
//! `UploadDrvs`. `CreateBuilds` then queues one build per derivation in one
//! of the configured jobsets. `GetBuildStatuses` reads the builds' state
//! from Hydra's database.

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use futures::{StreamExt as _, TryStreamExt as _};
use harmonia_protocol::types::DaemonStore as _;
use harmonia_store_path::{StoreDir, StorePath, StorePathName};
use hydra_proto::adhoc::v1::{
    BuildState, BuildStatus, CreateBuildsRequest, CreateBuildsResponse, GetBuildStatusesRequest,
    GetBuildStatusesResponse,
    adhoc_service_server::{AdhocService, AdhocServiceServer},
    build_state::State,
};
use tonic::{Request, Response, Status};

use db::models::{BuildID, UnevaluatedBuild};
use server_utils::{Listener, MtlsConfig, TokenAuth, TokenEntry};

use crate::config::JobsetName;
use crate::submit::ensure_jobset;

/// Maximum number of build ids per `GetBuildStatuses` call.
const MAX_STATUS_IDS: usize = 10_000;
/// Maximum number of derivations per `CreateBuilds` call.
const MAX_CREATE_DRVS: usize = 10_000;
/// How many `.drv` files `CreateBuilds` reads concurrently.
const DRV_READ_CONCURRENCY: usize = 32;
/// How many missing derivations a `CreateBuilds` error lists.
const MISSING_SHOWN: usize = 5;

#[derive(Debug, Clone)]
pub(crate) struct AdhocGrpc {
    db: db::Database,
    upstream: daemon_client_utils::DaemonConnector,
    /// The configured jobsets and their ids.
    jobsets: Arc<HashMap<JobsetName, i32>>,
}

impl AdhocGrpc {
    /// Creates missing `jobsets` with [`ensure_jobset`] and looks up all
    /// their ids.
    pub(crate) async fn new(
        db: db::Database,
        upstream: daemon_client_utils::DaemonConnector,
        jobsets: &[JobsetName],
    ) -> Result<Self, db::Error> {
        let mut conn = db.get().await?;
        let mut ids = HashMap::with_capacity(jobsets.len());
        for name in jobsets {
            let id = ensure_jobset(conn.raw(), &name.project, &name.jobset).await?;
            ids.insert(name.clone(), id);
        }
        Ok(Self {
            db,
            upstream,
            jobsets: Arc::new(ids),
        })
    }

    /// Checks that all derivations are in the upstream store, then reads
    /// each one's name and platform.
    async fn read_drvs(
        &self,
        drv_paths: &BTreeSet<StorePath>,
    ) -> Result<Vec<UnevaluatedBuild>, Status> {
        let store_dir = self.upstream.store_dir();
        let valid = self
            .upstream
            .connect()
            .await
            .map_err(|e| Status::unavailable(format!("upstream daemon: {e}")))?
            .query_valid_paths(drv_paths, false)
            .await
            .map_err(|e| Status::internal(format!("upstream daemon: {e}")))?;
        let missing: Vec<&StorePath> = drv_paths.difference(&valid).collect();
        if !missing.is_empty() {
            let shown: Vec<String> = missing
                .iter()
                .take(MISSING_SHOWN)
                .map(|&p| store_dir.display(p).to_string())
                .collect();
            return Err(Status::failed_precondition(format!(
                "{} derivations are not in Hydra's store, among them {}; upload them with UploadDrvs first",
                missing.len(),
                shown.join(", "),
            )));
        }
        // Collect the futures first. A closure inside the stream makes the
        // handler's future fail the `Send` check.
        let reads: Vec<_> = drv_paths.iter().map(|p| read_drv(store_dir, p)).collect();
        futures::stream::iter(reads)
            .buffer_unordered(DRV_READ_CONCURRENCY)
            .try_collect()
            .await
    }

    /// Inserts all builds in one transaction and notifies the queue runner.
    async fn insert_builds(
        &self,
        jobset_id: i32,
        builds: &[UnevaluatedBuild],
    ) -> Result<HashMap<String, BuildID>, db::Error> {
        let mut conn = self.db.get().await?;
        let mut tx = conn.begin_transaction().await?;
        let ids = tx
            .insert_unevaluated_builds(jobset_id, builds, false)
            .await?;
        tx.notify_builds_added().await?;
        tx.commit().await?;
        Ok(ids
            .into_iter()
            .map(|(id, drv_path)| (drv_path, id))
            .collect())
    }
}

/// The `Builds` row for the derivation at `path`.
async fn read_drv(store_dir: &StoreDir, path: &StorePath) -> Result<UnevaluatedBuild, Status> {
    let drv_path = store_dir.display(path).to_string();
    let name: StorePathName = path
        .name()
        .as_ref()
        .strip_suffix(".drv")
        .and_then(|n| n.parse().ok())
        .ok_or_else(|| Status::invalid_argument(format!("{drv_path} is not a .drv")))?;
    let content = fs_err::tokio::read(&drv_path)
        .await
        .map_err(|e| Status::internal(e.to_string()))?;
    let drv = harmonia_store_aterm::parse_derivation_aterm(store_dir, &content, name)
        .map_err(|e| Status::invalid_argument(format!("parsing {drv_path}: {e}")))?;
    let system = std::str::from_utf8(&drv.platform)
        .map_err(|e| Status::invalid_argument(format!("{drv_path}: platform: {e}")))?
        .to_owned();
    Ok(UnevaluatedBuild {
        job: drv.name.to_string(),
        drv_path,
        system,
    })
}

/// The API's view of a build found in the database.
fn build_state(b: crate::queries::BuildState) -> BuildState {
    let state = if b.finished {
        State::Finished
    } else if b.running {
        State::Running
    } else {
        State::Queued
    };
    let status = match b.status {
        Some(s) if b.finished => BuildStatus::from(s),
        _ => BuildStatus::Unspecified,
    };
    BuildState {
        build_id: b.id,
        state: state.into(),
        status: status.into(),
        machine: b.machine,
    }
}

#[tonic::async_trait]
impl AdhocService for AdhocGrpc {
    #[tracing::instrument(skip_all, err)]
    async fn upload_drvs(
        &self,
        req: Request<tonic::Streaming<hydra_proto::AddToStoreRequest>>,
    ) -> Result<Response<hydra_proto::Empty>, Status> {
        let mut conn = self
            .upstream
            .connect()
            .await
            .map_err(|e| Status::unavailable(format!("upstream daemon: {e}")))?;
        store_transfer::import::import(
            &mut conn,
            req.into_inner(),
            store_transfer::import::Trust::Untrusted,
        )
        .await
        .map_err(|e| match e {
            store_transfer::Error::Protocol(e) => Status::invalid_argument(e.to_string()),
            e => Status::internal(format!("import error: {e}")),
        })?;
        Ok(Response::new(hydra_proto::Empty {}))
    }

    #[tracing::instrument(
        skip_all,
        fields(project = %req.get_ref().project, jobset = %req.get_ref().jobset),
        err,
    )]
    async fn create_builds(
        &self,
        req: Request<CreateBuildsRequest>,
    ) -> Result<Response<CreateBuildsResponse>, Status> {
        let req = req.into_inner();
        let name = JobsetName {
            project: req.project,
            jobset: req.jobset,
        };
        let Some(&jobset_id) = self.jobsets.get(&name) else {
            return Err(Status::permission_denied(format!(
                "jobset {name} does not accept ad-hoc builds"
            )));
        };
        if req.drv_paths.len() > MAX_CREATE_DRVS {
            return Err(Status::invalid_argument(format!(
                "at most {MAX_CREATE_DRVS} derivations per request"
            )));
        }
        let drv_paths = req.drv_paths.into_iter().map(|p| p.0).collect();
        let builds = self.read_drvs(&drv_paths).await?;
        let build_ids = self
            .insert_builds(jobset_id, &builds)
            .await
            .map_err(|e| Status::internal(format!("queueing builds: {e}")))?;
        Ok(Response::new(CreateBuildsResponse { build_ids }))
    }

    #[tracing::instrument(skip_all, err)]
    async fn get_build_statuses(
        &self,
        req: Request<GetBuildStatusesRequest>,
    ) -> Result<Response<GetBuildStatusesResponse>, Status> {
        let ids = req.into_inner().build_ids;
        if ids.len() > MAX_STATUS_IDS {
            return Err(Status::invalid_argument(format!(
                "at most {MAX_STATUS_IDS} build ids per request"
            )));
        }
        let jobsets: Vec<i32> = self.jobsets.values().copied().collect();
        let mut conn = self
            .db
            .get()
            .await
            .map_err(|e| Status::unavailable(format!("hydra db: {e}")))?;
        let found: HashMap<BuildID, BuildState> =
            crate::queries::build_states(conn.raw(), &ids, &jobsets)
                .await
                .map_err(|e| Status::internal(format!("reading builds: {e}")))?
                .into_iter()
                .map(|b| (b.id, build_state(b)))
                .collect();
        let builds = ids
            .into_iter()
            .map(|id| {
                found.get(&id).cloned().unwrap_or(BuildState {
                    build_id: id,
                    state: State::Unknown.into(),
                    ..BuildState::default()
                })
            })
            .collect();
        Ok(Response::new(GetBuildStatusesResponse { builds }))
    }
}

/// Serves the API on `listener` until it fails. Clients must present a
/// listed token, a client certificate, or both. Refuses to serve without
/// either, since `UploadDrvs` writes to Hydra's store.
pub(crate) async fn serve(
    listener: Listener,
    service: AdhocGrpc,
    tokens: Option<Vec<TokenEntry>>,
    mtls: &MtlsConfig,
) -> color_eyre::eyre::Result<()> {
    if tokens.is_none() && mtls.server_cert_path.is_none() {
        color_eyre::eyre::bail!("the gRPC API needs tokenPaths or mTLS");
    }
    let service = AdhocServiceServer::new(service)
        .max_decoding_message_size(hydra_proto::MAX_MESSAGE_SIZE)
        .max_encoding_message_size(hydra_proto::MAX_MESSAGE_SIZE);
    let service = tonic::service::interceptor::InterceptedService::new(service, TokenAuth(tokens));
    server_utils::serve(
        listener,
        tonic::service::Routes::new(service),
        mtls,
        hydra_proto::adhoc::v1::FILE_DESCRIPTOR_SET,
    )
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Env {
        _pg: test_utils::TestPg,
        db: db::Database,
        svc: AdhocGrpc,
        /// A jobset the service accepts.
        allowed: i32,
        /// A jobset it does not accept.
        other: i32,
    }

    async fn setup() -> Env {
        let (pg, _pool) = test_utils::TestPg::new().await;
        let db = db::Database::new(&pg.url(), 4).await.unwrap();
        let upstream =
            daemon_client_utils::DaemonConnector::new("/nonexistent", StoreDir::default());
        let name = JobsetName::try_from("p:allowed".to_owned()).unwrap();
        let svc = AdhocGrpc::new(db.clone(), upstream, std::slice::from_ref(&name))
            .await
            .unwrap();
        let allowed = svc.jobsets[&name];
        let other = ensure_jobset(db.get().await.unwrap().raw(), "p", "other")
            .await
            .unwrap();
        Env {
            _pg: pg,
            db,
            svc,
            allowed,
            other,
        }
    }

    fn build(name: &str) -> UnevaluatedBuild {
        UnevaluatedBuild {
            job: name.to_owned(),
            drv_path: format!("/nix/store/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa0-{name}.drv"),
            system: "x86_64-linux".to_owned(),
        }
    }

    #[tokio::test]
    async fn create_builds_rejects_unconfigured_jobset() {
        let env = setup().await;
        let err = env
            .svc
            .create_builds(Request::new(CreateBuildsRequest {
                project: "p".to_owned(),
                jobset: "other".to_owned(),
                drv_paths: vec![],
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::PermissionDenied);
    }

    #[tokio::test]
    async fn insert_builds_keys_ids_by_drv_path() {
        let env = setup().await;
        let builds = [build("hello"), build("world")];
        let ids = env.svc.insert_builds(env.allowed, &builds).await.unwrap();

        assert_eq!(ids.len(), builds.len());
        let mut conn = env.db.get().await.unwrap();
        for b in &builds {
            let row: (i32, String, String, String, i32, i32) = sqlx::query_as(
                "SELECT jobset_id, job, nixname, system, keep, finished FROM Builds WHERE id = $1",
            )
            .bind(ids[&b.drv_path])
            .fetch_one(conn.raw())
            .await
            .unwrap();
            let expected = (
                env.allowed,
                b.job.clone(),
                b.job.clone(),
                b.system.clone(),
                0,
                0,
            );
            assert_eq!(row, expected);
        }
    }

    #[tokio::test]
    async fn get_build_statuses_reads_db_state() {
        let env = setup().await;
        let mut conn = env.db.get().await.unwrap();
        let mut tx = conn.begin_transaction().await.unwrap();
        let mut insert = async |jobset_id: i32, name: &str| -> BuildID {
            tx.insert_unevaluated_builds(jobset_id, &[build(name)], false)
                .await
                .unwrap()[0]
                .0
        };
        let queued = insert(env.allowed, "queued").await;
        let running = insert(env.allowed, "running").await;
        let succeeded = insert(env.allowed, "succeeded").await;
        let cancelled = insert(env.allowed, "cancelled").await;
        let elsewhere = insert(env.other, "elsewhere").await;
        tx.commit().await.unwrap();
        // `running` has an older step still busy and a newer one done.
        sqlx::query(
            "INSERT INTO BuildSteps (build, stepnr, type, drvPath, busy, machine) VALUES
               ($1, 1, 0, 'x', 1, 'builder1'), ($1, 2, 0, 'x', 0, 'builder2'),
               ($2, 1, 0, 'x', 0, 'builder3'), ($3, 1, 0, 'x', 1, 'builder4')",
        )
        .bind(running)
        .bind(succeeded)
        .bind(elsewhere)
        .execute(conn.raw())
        .await
        .unwrap();
        for (id, status) in [(succeeded, 0), (cancelled, 4)] {
            sqlx::query(
                "UPDATE Builds SET finished = 1, buildStatus = $2, startTime = 1, stopTime = 1
                 WHERE id = $1",
            )
            .bind(id)
            .bind(status)
            .execute(conn.raw())
            .await
            .unwrap();
        }

        let missing = 999_999;
        let ids = vec![queued, running, succeeded, cancelled, elsewhere, missing];
        let builds = env
            .svc
            .get_build_statuses(Request::new(GetBuildStatusesRequest {
                build_ids: ids.clone(),
            }))
            .await
            .unwrap()
            .into_inner()
            .builds;

        let state = |build_id, state: State, status: BuildStatus, machine: &str| BuildState {
            build_id,
            state: state.into(),
            status: status.into(),
            machine: machine.to_owned(),
        };
        assert_eq!(
            builds,
            vec![
                state(queued, State::Queued, BuildStatus::Unspecified, ""),
                state(
                    running,
                    State::Running,
                    BuildStatus::Unspecified,
                    "builder2"
                ),
                state(succeeded, State::Finished, BuildStatus::Success, "builder3"),
                state(cancelled, State::Finished, BuildStatus::Cancelled, ""),
                state(elsewhere, State::Unknown, BuildStatus::Unspecified, ""),
                state(missing, State::Unknown, BuildStatus::Unspecified, ""),
            ]
        );
    }
}
