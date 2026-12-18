mod atomic;
mod build;
mod cached_output;
pub mod drv;
mod fod_checker;
mod inspectable_channel;
mod jobset;
mod machine;
mod metrics;
mod queue;
mod step;
mod step_info;
mod uploader;

pub use atomic::AtomicDateTime;

/// Errors from external subsystems, plus the combined state-logic errors
/// under [`Logic`](`Self::Logic`).
#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("database error")]
    Db(#[from] db::Error),

    #[error("I/O error")]
    Io(#[from] std::io::Error),

    #[error("nix daemon error")]
    Daemon(#[from] harmonia_store_remote::DaemonError),

    #[error("jobset error")]
    Jobset(#[from] jobset::JobsetError),

    #[error("build output error")]
    BuildOutput(#[from] build::BuildOutputError),

    #[error("machine error")]
    Machine(#[from] machine::MachineError),

    #[error("metrics error")]
    Metrics(#[from] prometheus::Error),

    #[error("configuration error")]
    Config(#[from] crate::config::ConfigError),

    #[error("binary cache error")]
    Cache(#[from] binary_cache::CacheError),

    #[error("invalid overflow store URI")]
    OverflowStoreUri(#[from] binary_cache::UrlParseError),

    #[error("integer conversion error")]
    IntConversion(#[from] std::num::TryFromIntError),

    #[error("time computation error")]
    Jiff(#[from] jiff::Error),

    #[error("invalid platform UTF-8: {0}")]
    InvalidPlatformUtf8(std::str::Utf8Error),

    #[error("failed to construct log path string")]
    LogPathNotUtf8,

    #[error("reading derivation `{drv}`: {reason}")]
    ReadDerivation {
        drv: StorePath,
        reason: &'static str,
    },

    #[error("state logic error")]
    Logic(#[from] StateLogicError),
}

/// All state logic errors combined. Sub-enums are defined alongside
/// the `impl State` blocks that use them.
#[derive(Debug, thiserror::Error)]
pub enum StateLogicError {
    #[error(transparent)]
    Resolution(#[from] ResolutionError),
    #[error(transparent)]
    StepLookup(#[from] StepLookupError),
    #[error(transparent)]
    MachineLookup(#[from] MachineLookupError),
    #[error(transparent)]
    DrvLookup(#[from] DrvLookupError),
}

impl From<ResolutionError> for StateError {
    fn from(e: ResolutionError) -> Self {
        Self::Logic(StateLogicError::Resolution(e))
    }
}
impl From<StepLookupError> for StateError {
    fn from(e: StepLookupError) -> Self {
        Self::Logic(StateLogicError::StepLookup(e))
    }
}
impl From<MachineLookupError> for StateError {
    fn from(e: MachineLookupError) -> Self {
        Self::Logic(StateLogicError::MachineLookup(e))
    }
}
impl From<DrvLookupError> for StateError {
    fn from(e: DrvLookupError) -> Self {
        Self::Logic(StateLogicError::DrvLookup(e))
    }
}

impl db::RetryableError for StateError {
    fn is_retryable_serialization_failure(&self) -> bool {
        matches!(self, Self::Db(e) if e.is_retryable_serialization_failure())
    }
}

pub use build::{Build, BuildOutput, BuildResultState, BuildTimings, Builds, RemoteBuild};
use harmonia_store_derivation::derivation::Derivation;
use harmonia_store_path::StorePath;
use hydra_programs::Program as _;
pub use jobset::{Jobset, JobsetID, Jobsets};
pub use machine::{
    CapacityLimit, LimitReading, Machine, Message as MachineMessage, Pressure,
    Stats as MachineStats,
};
pub use queue::{BuildQueueStats, Queues};
pub use step::{Step, Steps};
pub use step_info::StepInfo;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Instant;

use futures::TryStreamExt as _;
use harmonia_store_remote::DaemonStore as _;
use hashbrown::{HashMap, HashSet};
use secrecy::ExposeSecret as _;
use tracing::Instrument as _;

use db::models::{BuildID, BuildStatus};
use harmonia_store_derivation::derivation::DerivationOutput;
use harmonia_store_derivation::derived_path::OutputName;
use harmonia_store_derivation::realisation::{DrvOutput, Realisation, UnkeyedRealisation};
use inspectable_channel::InspectableChannel;
use sha2::{Digest as _, Sha256};

use crate::config::{App, MtlsConfig};
use crate::state::build::get_mark_build_sccuess_data;
pub use crate::state::fod_checker::FodChecker;
use crate::state::machine::Machines;
use crate::utils::finish_build_step;

pub type System = String;
const MAX_CONCURRENT_BUILD_INJECTION: usize = 50;
/// Cap on pooled daemon connections. Each connection forks a daemon worker.
const MAX_DAEMON_READ_CONNS: usize = 16;
const BUILD_STEP_LOCK_SHARDS: usize = 1024;

enum CreateStepResult {
    None,
    Valid(Arc<Step>),
    PreviousFailure(Arc<Step>),
}

/// Pass-wide state threaded through build and step creation during one queue
/// ingestion pass.
struct InjectCtx {
    /// Derivations already decided finished in this pass
    finished_drvs: parking_lot::RwLock<HashSet<StorePath>>,
    /// Builds still to be injected, by id
    new_builds_by_id: parking_lot::RwLock<HashMap<BuildID, Arc<Build>>>,
    /// Builds indexed by the derivation they build
    new_builds_by_path: HashMap<StorePath, HashSet<BuildID>>,
    /// Shared daemon connections for validity checks.
    pool: Arc<daemon_client_utils::DaemonConnPool>,
}

impl InjectCtx {
    /// A context for a single step created outside the bulk ingestion pass
    /// (e.g. a resolved derivation), with empty build maps.
    fn oneshot(pool: Arc<daemon_client_utils::DaemonConnPool>) -> Arc<Self> {
        Arc::new(Self {
            finished_drvs: parking_lot::RwLock::default(),
            new_builds_by_id: parking_lot::RwLock::default(),
            new_builds_by_path: HashMap::new(),
            pool,
        })
    }
}

/// Output availability as discovered by [`State::prefetch_step_facts`].
#[derive(Debug)]
enum OutputAvailability {
    /// All outputs are available where builders fetch their inputs from.
    Complete,
    /// All outputs are valid locally, but builders fetch their inputs from
    /// the remote binary cache (presigned uploads) and these paths are
    /// missing there. The step must not count as finished before the upload
    /// completed.
    PendingUpload(Vec<StorePath>),
    /// All outputs are in the overflow store but missing from the default
    /// store. The step must not count as finished before the copy completed.
    PendingCopy(Vec<StorePath>),
    /// Outputs are missing; the step has to be built.
    Incomplete,
}

/// What the IO phase ([`State::prefetch_step_facts`]) learned about a
/// derivation, used by the synchronous [`attach_step`].
struct StepFacts {
    drv: Derivation,
    availability: OutputAvailability,
    previous_failure: bool,
}

enum AttachOutcome {
    Finished,
    PreviousFailure,
    /// Created but gated: the caller must schedule an upload of these paths
    /// and finish the step via [`complete_step`] once it is done.
    PendingUpload(Vec<StorePath>),
    /// Created but gated on a copy from the overflow store.
    PendingCopy(Vec<StorePath>),
    Attached,
}

/// Mark a step finished and wake its reverse dependencies.
fn complete_step(step: &Arc<Step>) {
    step.set_finished(true);
    step.make_rdeps_runnable();
}

/// Synchronously attach a prefetched step to the in-memory step graph:
/// finished/failure marking, dep registration, created flag and runnability
/// all happen here, with no IO in between. Deps are inserted via
/// [`Step::add_dep_if_unfinished`], so a dep that finished since the
/// prefetch is never added and the step cannot get stuck waiting on it.
fn attach_step(
    step: &Arc<Step>,
    availability: OutputAvailability,
    previous_failure: bool,
    deps: Vec<Arc<Step>>,
    new_runnable: &mut HashSet<Arc<Step>>,
) -> AttachOutcome {
    if previous_failure {
        step.set_previous_failure(true);
        return AttachOutcome::PreviousFailure;
    }
    match availability {
        OutputAvailability::Complete => {
            complete_step(step);
            AttachOutcome::Finished
        }
        OutputAvailability::PendingUpload(paths) => {
            // No deps and not runnable: nothing to build, but rdeps must
            // wait for the upload before they may be dispatched.
            step.atomic_state.set_created(true);
            AttachOutcome::PendingUpload(paths)
        }
        OutputAvailability::PendingCopy(paths) => {
            step.atomic_state.set_created(true);
            AttachOutcome::PendingCopy(paths)
        }
        OutputAvailability::Incomplete => {
            for dep in deps {
                if dep.get_previous_failure() {
                    continue;
                }
                step.add_dep_if_unfinished(dep);
            }
            step.atomic_state.set_created(true);
            if step.get_deps_size() == 0 {
                new_runnable.insert(step.clone());
            }
            AttachOutcome::Attached
        }
    }
}

enum RealiseStepResult {
    None,
    /// Created a new resolved `BuildStep`
    Resolved,
    /// The step was sent to a machine and is scheduled on it.
    Valid,
    MaybeCancelled,
    CachedFailure,
}

struct ProcessedBuild {
    _id: BuildID,
    nr_added: Arc<AtomicI64>,
    new_runnable: Arc<parking_lot::RwLock<HashSet<Arc<Step>>>>,
    elapsed: u64,
}

#[allow(missing_debug_implementations)]
pub enum RemoteStoreBackend {
    S3(Box<binary_cache::S3BinaryCacheClient>),
    /// A nix store reachable via `nix copy --to <uri>`.
    NixCopy(String),
}

/// Presence-cache filename derived from the store URI, so reordering the
/// store list cannot alias one store's cache onto another.
fn presence_cache_file(uri: &str) -> String {
    let digest = hex::encode(Sha256::digest(uri.as_bytes()));
    format!("narinfo-presence-{digest}.db")
}

/// Build the S3 client for `uri`, with its presence cache in `presence_cache_dir`.
async fn new_s3_client(
    cfg: binary_cache::S3CacheConfig,
    uri: &str,
    presence_cache_dir: &std::path::Path,
    presence_cache_ttl: std::time::Duration,
) -> Result<binary_cache::S3BinaryCacheClient, StateError> {
    let cfg = cfg.with_presence_cache(
        presence_cache_dir.join(presence_cache_file(uri)),
        presence_cache_ttl,
    );
    Ok(binary_cache::S3BinaryCacheClient::new(cfg).await?)
}

/// Build the configured remote stores; non-S3 URIs go through `nix copy`.
async fn new_remote_stores(
    uris: &[String],
    presence_cache_dir: &std::path::Path,
    presence_cache_ttl: std::time::Duration,
) -> Result<Vec<RemoteStoreBackend>, StateError> {
    let mut stores = Vec::with_capacity(uris.len());
    for uri in uris {
        stores.push(match uri.parse::<binary_cache::S3CacheConfig>() {
            Ok(cfg) => RemoteStoreBackend::S3(Box::new(
                new_s3_client(cfg, uri, presence_cache_dir, presence_cache_ttl).await?,
            )),
            Err(_) => RemoteStoreBackend::NixCopy(uri.clone()),
        });
    }
    Ok(stores)
}

/// Build the S3 client for the configured overflow store, if any.
async fn new_overflow_store(
    overflow: Option<&crate::config::OverflowStore>,
    presence_cache_dir: &std::path::Path,
    presence_cache_ttl: std::time::Duration,
) -> Result<Option<Arc<binary_cache::S3BinaryCacheClient>>, StateError> {
    let Some(overflow) = overflow else {
        return Ok(None);
    };
    let cfg = overflow.store.parse::<binary_cache::S3CacheConfig>()?;
    Ok(Some(Arc::new(
        new_s3_client(cfg, &overflow.store, presence_cache_dir, presence_cache_ttl).await?,
    )))
}

#[allow(missing_debug_implementations)]
pub struct State {
    pub connector: daemon_client_utils::DaemonConnector,
    /// Reads store validity and path info through the nix-daemon.
    pub store: daemon_client_utils::DaemonStoreReader,
    /// Daemon connections shared by ingestion and `has_path`.
    pub read_pool: Arc<daemon_client_utils::DaemonConnPool>,
    pub remote_stores: parking_lot::RwLock<Vec<RemoteStoreBackend>>,
    /// Overflow S3 store for steps only referenced by the configured jobsets.
    pub overflow_store: parking_lot::RwLock<Option<Arc<binary_cache::S3BinaryCacheClient>>>,
    pub config: App,
    pub mtls: MtlsConfig,
    pub db: db::Database,

    pub machines: Machines,

    pub log_dir: std::path::PathBuf,

    pub builds: Builds,
    pub jobsets: Jobsets,
    pub steps: Steps,
    pub queues: Queues,

    pub fod_checker: Option<Arc<FodChecker>>,

    pub started_at: jiff::Timestamp,

    /// Per-build locks (sharded by build id) serializing build step
    /// inserts; the queue runner is the only writer of `buildsteps`, so
    /// stepnr allocation only needs in-process serialization.
    build_step_locks: [tokio::sync::Mutex<()>; BUILD_STEP_LOCK_SHARDS],

    /// Caps concurrent queue-ingestion prefetches. `create_step` recurses with
    /// per-level `buffered` concurrency, so a deep graph fans out into many more
    /// in-flight prefetches than any single level, each acquiring a DB
    /// connection. Bounding them below the pool size keeps connections free for
    /// the critical path.
    ingest_prefetch_sem: Arc<tokio::sync::Semaphore>,

    pub metrics: metrics::PromMetrics,
    pub notify_dispatch: tokio::sync::Notify,
    pub uploader: Arc<uploader::Uploader>,
    /// Receiver for upload completions of steps gated on
    /// [`OutputAvailability::PendingUpload`]; consumed by
    /// [`State::start_upload_completion_loop`].
    upload_completion_rx:
        parking_lot::Mutex<Option<tokio::sync::mpsc::UnboundedReceiver<StorePath>>>,

    /// Parsed nix daemon store config (for reconstructing URIs etc).
    pub nix_daemon_config: daemon_client_utils::NixDaemonStoreConfig,
    /// Physical store directory on disk (for chroot stores).
    /// Cached from `nix_daemon_config.real_store_dir()`.
    /// `None` means the logical store dir is the filesystem path.
    pub real_store_dir: Option<std::path::PathBuf>,

    /// `nix`, for copying outputs to the extra destinations.
    nix: hydra_programs::NixPath,
}

impl State {
    /// Resolve a store path to a filesystem path, accounting for chroot stores.
    fn real_path(&self, path: &StorePath) -> std::path::PathBuf {
        match &self.real_store_dir {
            Some(real) => real.join(path.to_string()),
            None => std::path::PathBuf::from(self.connector.store_dir().display(path).to_string()),
        }
    }

    /// Read and parse a `.drv` file from the store.
    async fn read_derivation(&self, drv_path: &StorePath) -> Result<Derivation, StateError> {
        let content = fs_err::tokio::read_to_string(self.real_path(drv_path)).await?;
        let drv_name_str = drv_path.name().to_string();
        let name = drv_name_str
            .strip_suffix(".drv")
            .ok_or_else(|| StateError::ReadDerivation {
                drv: drv_path.clone(),
                reason: "name does not end in `.drv`",
            })?
            .parse()
            .map_err(|_| StateError::ReadDerivation {
                drv: drv_path.clone(),
                reason: "parsing derivation name",
            })?;
        harmonia_store_aterm::parse_derivation_aterm(
            self.connector.store_dir(),
            content.as_bytes(),
            name,
        )
        .map_err(|_| StateError::ReadDerivation {
            drv: drv_path.clone(),
            reason: "parsing derivation ATerm",
        })
    }

    #[tracing::instrument(skip_all, err)]
    pub async fn new(mtls: MtlsConfig, config: App) -> Result<Arc<Self>, StateError> {
        let nix_config = daemon_client_utils::parse_nix_remote()
            .map_err(crate::config::ConfigError::ParseNixStore)?;
        let nix = hydra_programs::NixPath::locate().map_err(crate::config::ConfigError::from)?;
        let store_dir = nix_config.store_dir.clone();
        let connector =
            daemon_client_utils::DaemonConnector::new(nix_config.socket.clone(), store_dir.clone());

        tracing::info!("LocalStore dir={store_dir}");

        let log_dir = config.get_hydra_log_dir();
        let max_db_connections = config.get_max_db_connections();
        let db = db::Database::new(config.get_db_url().expose_secret(), max_db_connections).await?;
        let ingest_prefetch_sem = Arc::new(tokio::sync::Semaphore::new(
            (max_db_connections as usize / 4).max(4),
        ));

        match fs_err::tokio::create_dir_all(&log_dir).await {
            Ok(()) => tracing::info!("successfully created hydra log_dir={log_dir:?}"),
            Err(e) => tracing::error!("Failed to create hydra log_dir={log_dir:?} e={e}"),
        }

        let presence_cache_dir = config.get_hydra_data_dir().join("queue-runner");
        let remote_stores = new_remote_stores(
            &config.get_remote_store_addrs(),
            &presence_cache_dir,
            config.get_presence_cache_ttl(),
        )
        .await?;

        let overflow_store = new_overflow_store(
            config.get_overflow_store().as_ref(),
            &presence_cache_dir,
            config.get_presence_cache_ttl(),
        )
        .await?;

        let fod_checker = if config.get_enable_fod_checker() {
            Some(Arc::new(FodChecker::new(connector.clone(), None)))
        } else {
            None
        };

        let (upload_completion_tx, upload_completion_rx) = tokio::sync::mpsc::unbounded_channel();

        let store = daemon_client_utils::DaemonStoreReader::new(connector.clone());
        let read_pool =
            daemon_client_utils::DaemonConnPool::new(store.clone(), MAX_DAEMON_READ_CONNS);

        Ok(Arc::new(Self {
            connector,
            store,
            read_pool,
            remote_stores: parking_lot::RwLock::new(remote_stores),
            overflow_store: parking_lot::RwLock::new(overflow_store),
            mtls,
            db,
            machines: Machines::new(),
            log_dir,
            builds: Builds::new(),
            jobsets: Jobsets::new(),
            steps: Steps::new(),
            queues: Queues::new(),
            fod_checker,
            started_at: jiff::Timestamp::now(),
            build_step_locks: std::array::from_fn(|_| tokio::sync::Mutex::new(())),
            ingest_prefetch_sem,
            metrics: metrics::PromMetrics::new()?,
            notify_dispatch: tokio::sync::Notify::new(),
            uploader: Arc::new(
                uploader::Uploader::new(
                    config.get_hydra_data_dir().join("uploader_state.json"),
                    upload_completion_tx,
                )
                .await,
            ),
            upload_completion_rx: parking_lot::Mutex::new(Some(upload_completion_rx)),
            real_store_dir: nix_config.real_store_dir(),
            nix_daemon_config: nix_config,
            nix,
            config,
        }))
    }

    #[tracing::instrument(skip(self, new_config), err)]
    pub async fn reload_config_callback(
        &self,
        new_config: &crate::config::PreparedApp,
    ) -> Result<(), StateError> {
        // IF this gets more complex we need a way to trap the state and revert.
        // right now it doesnt matter because only reconfigure_pool can fail and this is the first
        // thing we do.

        let curr_db_url = self.config.get_db_url();
        let curr_machine_sort_fn = self.config.get_machine_sort_fn();
        let curr_step_sort_fn = self.config.get_step_sort_fn();
        let curr_remote_stores = self.config.get_remote_store_addrs();
        let curr_enable_fod_checker = self.config.get_enable_fod_checker();
        let presence_cache_dir = self.config.get_hydra_data_dir().join("queue-runner");
        // Store clients get the presence cache TTL when built, so a TTL change rebuilds them.
        let ttl_changed = self.config.get_presence_cache_ttl() != new_config.presence_cache_ttl;
        let rebuilt_remote_stores =
            if ttl_changed || curr_remote_stores != new_config.remote_store_addr {
                Some(
                    new_remote_stores(
                        &new_config.remote_store_addr,
                        &presence_cache_dir,
                        new_config.presence_cache_ttl,
                    )
                    .await?,
                )
            } else {
                None
            };

        if curr_db_url.expose_secret() != new_config.db_url.expose_secret() {
            self.db
                .reconfigure_pool(new_config.db_url.expose_secret())?;
        }
        if curr_machine_sort_fn != new_config.machine_sort_fn {
            self.machines.sort(new_config.machine_sort_fn);
        }
        if curr_step_sort_fn != new_config.step_sort_fn {
            self.queues.sort_queues(new_config.step_sort_fn).await;
        }
        if let Some(stores) = rebuilt_remote_stores {
            *self.remote_stores.write() = stores;
        }

        if ttl_changed || self.config.get_overflow_store() != new_config.overflow_store {
            let overflow_store = new_overflow_store(
                new_config.overflow_store.as_ref(),
                &presence_cache_dir,
                new_config.presence_cache_ttl,
            )
            .await?;
            *self.overflow_store.write() = overflow_store;
        }

        if curr_enable_fod_checker != new_config.enable_fod_checker {
            tracing::warn!(
                "Changing the value of enable_fod_checker currently requires a restart!"
            );
        }

        self.machines
            .publish_new_config(machine::ConfigUpdate {
                max_concurrent_downloads: new_config.max_concurrent_downloads,
            })
            .await;

        Ok(())
    }

    #[tracing::instrument(skip(self, machine))]
    pub async fn insert_machine(&self, machine: Machine) -> uuid::Uuid {
        if !machine.systems.is_empty() {
            self.queues
                .ensure_queues_for_systems(&machine.systems)
                .await;
        }

        let machine_id = self
            .machines
            .insert_machine(machine, self.config.get_machine_sort_fn());
        self.trigger_dispatch();
        machine_id
    }

    #[tracing::instrument(skip(self))]
    pub async fn remove_machine(&self, machine_id: uuid::Uuid) {
        if let Some(m) = self.machines.remove_machine(machine_id) {
            let jobs = m.close();
            for job in &jobs {
                if let Err(e) = self
                    .fail_step(
                        machine_id,
                        &job.path,
                        // The machine went away (disconnect or shutdown); the
                        // step itself did not fail. Record Aborted, like
                        // clear_busy, and let the retry reschedule it.
                        BuildResultState::Aborted,
                        BuildTimings::default(),
                        None,
                    )
                    .await
                {
                    tracing::error!(
                        "Failed to fail step machine_id={machine_id} drv={} e={e}",
                        job.path
                    );
                    // fail_step did not finalize this step (e.g. the step was
                    // re-dispatched to another machine and now belongs to it).
                    // Reconcile this machine's own orphaned buildstep row so
                    // the DB does not keep showing it busy until the next
                    // queue-runner restart.
                    if let Err(e) = self
                        .abort_orphaned_build_step(job.build_id, job.step_nr)
                        .await
                    {
                        tracing::error!(
                            "Failed to clear orphaned busy step build_id={} step_nr={} e={e}",
                            job.build_id,
                            job.step_nr,
                        );
                    }
                }
            }
        }
    }

    pub async fn remove_all_machines(&self) {
        for m in self.machines.get_all_machines() {
            self.remove_machine(m.id).await;
        }
    }

    #[tracing::instrument(skip(self), err)]
    pub async fn clear_busy(&self) -> Result<(), db::Error> {
        let mut db = self.db.get().await?;
        db.clear_busy(0).await?;
        Ok(())
    }

    async fn abort_orphaned_build_step(
        &self,
        build_id: BuildID,
        step_nr: i32,
    ) -> Result<(), db::Error> {
        self.finalize_orphaned_build_step(build_id, step_nr, BuildStatus::Aborted)
            .await
    }

    async fn finalize_orphaned_build_step(
        &self,
        build_id: BuildID,
        step_nr: i32,
        status: BuildStatus,
    ) -> Result<(), db::Error> {
        let stop_time = jiff::Timestamp::now().as_second();
        let mut db = self.db.get().await?;
        db.clear_busy_step(build_id, step_nr, stop_time, status)
            .await?;
        Ok(())
    }

    /// Resolve the scheduled step a builder is reporting on, rejecting any
    /// reporter that is not its current owner. The returned `StepGuard`
    /// reconciles the busy row if dropped before the caller finalizes and
    /// disarms it.
    async fn claim_owned_step(
        &self,
        machine_id: uuid::Uuid,
        drv_path: &StorePath,
        reported: BuildStatus,
    ) -> Result<(StepGuard, queue::ScheduledItem, machine::Job), StateError> {
        let item = self
            .queues
            .peek_scheduled(drv_path)
            .await
            .ok_or(StateError::from(StepLookupError::StepNotScheduled))?;
        if item.machine.id != machine_id {
            self.reconcile_stale_reporter(machine_id, drv_path, reported)
                .await;
            return Err(StateError::from(StepLookupError::StepOwnedByOtherMachine {
                scheduled: item.machine.id,
                reporting: machine_id,
            }));
        }
        let job = item.machine.get_job(drv_path).ok_or_else(|| {
            StateError::from(StepLookupError::JobNotOnMachine(item.machine.to_string()))
        })?;
        let guard = StepGuard {
            db: self.db.clone(),
            queues: self.queues.clone(),
            drv: drv_path.clone(),
            build_id: job.build_id,
            step_nr: job.step_nr,
            armed: true,
        };
        Ok((guard, item, job))
    }

    /// A builder reported for a step it no longer owns. Drop its defunct job to
    /// free the slot and finalize its duplicate buildstep row with the status
    /// the builder actually reported. The current owner's step has a different
    /// stepnr and is left untouched.
    async fn reconcile_stale_reporter(
        &self,
        machine_id: uuid::Uuid,
        drv_path: &StorePath,
        reported: BuildStatus,
    ) {
        let Some(machine) = self.machines.get_machine_by_id(machine_id) else {
            return;
        };
        let Some(stale) = machine.remove_job(drv_path) else {
            return;
        };
        if let Err(e) = self
            .finalize_orphaned_build_step(stale.build_id, stale.step_nr, reported)
            .await
        {
            tracing::error!(
                "Failed to clear duplicate busy step build_id={} step_nr={} e={e}",
                stale.build_id,
                stale.step_nr,
            );
        }
    }
}

/// Liveness guard for the step a builder is reporting on. Dropped while armed,
/// it reconciles the orphaned busy row and releases the scheduled slot, so an
/// early return, `?`, or panic before finalize cannot leave the step busy
/// until the next queue-runner restart. The caller disarms it once the row is
/// finalized and the slot released.
struct StepGuard {
    db: db::Database,
    queues: Queues,
    drv: StorePath,
    build_id: BuildID,
    step_nr: i32,
    armed: bool,
}

impl StepGuard {
    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StepGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let db = self.db.clone();
        let queues = self.queues.clone();
        let build_id = self.build_id;
        let step_nr = self.step_nr;
        let drv = self.drv.clone();
        tokio::spawn(async move {
            tracing::warn!(
                "step guard dropped while armed; reconciling build_id={build_id} step_nr={step_nr} drv={drv}"
            );
            let stop_time = jiff::Timestamp::now().as_second();
            match db.get().await {
                Ok(mut conn) => {
                    if let Err(e) = conn
                        .clear_busy_step(build_id, step_nr, stop_time, BuildStatus::Aborted)
                        .await
                    {
                        tracing::error!(
                            "step claim drop: clear_busy_step build_id={build_id} step_nr={step_nr} e={e}"
                        );
                    }
                }
                Err(e) => tracing::error!("step claim drop: db.get build_id={build_id} e={e}"),
            }
            queues.remove_job_from_scheduled(&drv).await;
        });
    }
}

/// Errors from derivation resolution (CA floating, dynamic deps).
#[derive(Debug, thiserror::Error)]
pub enum ResolutionError {
    #[error("failed to resolve CAFloating derivation {0}")]
    UnresolvedCAFloating(StorePath),

    #[error("failed to resolve derivation {0}")]
    ResolveFailed(StorePath),

    #[error("failed to fill deferred outputs for {0}")]
    FillDeferredOutputs(StorePath),

    #[error("could not create resolved build step")]
    ResolvedStepCreationFailed,

    #[error("no recorded output path for {drv}^{name}")]
    MissingRecordedOutput { drv: StorePath, name: String },

    #[error("output path mismatch for output `{name}` of {drv}: expected {expected}, got {actual}")]
    OutputPathMismatch {
        name: String,
        drv: StorePath,
        expected: String,
        actual: String,
    },

    #[error("dynamic rdep references output `{output}` not produced by {drv}")]
    DynRdepOutputMissing { output: String, drv: StorePath },
}

impl State {
    #[tracing::instrument(skip(self, constraint), err)]
    #[allow(clippy::too_many_lines)]
    async fn realise_drv_on_valid_machine(
        self: Arc<Self>,
        constraint: queue::JobConstraint,
    ) -> Result<RealiseStepResult, StateError> {
        let free_fn = self.config.get_machine_free_fn();

        let queue = constraint.queue.clone();
        let Some((machine, step_info)) = constraint.resolve(&self.machines, free_fn) else {
            return Ok(RealiseStepResult::None);
        };
        let drv = step_info.step.get_drv_path();
        let default_max_log_size = self.config.max_log_size();
        // Defaults for builds without meta.maxSilent/meta.timeout.
        let default_max_silent_time = self.config.max_silent_time();
        let default_build_timeout = self.config.build_timeout();
        let mut max_silent_time: i32;
        let mut build_timeout: i32;

        let build = {
            let mut dependents = HashSet::new();
            let mut steps = HashSet::new();
            step_info.step.get_dependents(&mut dependents, &mut steps);

            if dependents.is_empty() {
                // Apparently all builds that depend on this derivation are gone (e.g. cancelled). So
                // don't bother. This is very unlikely to happen, because normally Steps are only kept
                // alive by being reachable from a Build. However, it's possible that a new Build just
                // created a reference to this step. So to handle that possibility, we retry this step
                // (putting it back in the runnable queue). If there are really no strong pointers to
                // the step, it will be deleted.
                tracing::info!("maybe cancelling build step {drv}");
                return Ok(RealiseStepResult::MaybeCancelled);
            }

            let Some(build) = dependents
                .iter()
                .find(|b| &b.drv_path == drv)
                .or_else(|| dependents.iter().next())
            else {
                // this should never happen, as we checked is_empty above and fallback is just any build
                return Ok(RealiseStepResult::MaybeCancelled);
            };

            // We want the biggest timeout otherwise we could build a step like llvm with a timeout
            // of 180 because a nixostest with a timeout got scheduled and needs this step
            let biggest_max_silent_time = dependents
                .iter()
                .map(|x| x.max_silent_time.unwrap_or(default_max_silent_time))
                .max();
            let biggest_build_timeout = dependents
                .iter()
                .map(|x| x.timeout.unwrap_or(default_build_timeout))
                .max();

            max_silent_time = biggest_max_silent_time.unwrap_or(default_max_silent_time);
            build_timeout = biggest_build_timeout.unwrap_or(default_build_timeout);

            // A build's meta.timeout describes its own derivation. When this
            // step is only a dependency of other builds (none has it as its
            // top-level), don't let their budgets cut below the hydra
            // defaults: a nixos test with meta.timeout = 180 must not limit
            // building its dependency closure on an empty binary cache.
            if !dependents.iter().any(|b| &b.drv_path == drv) {
                max_silent_time = max_silent_time.max(default_max_silent_time);
                build_timeout = build_timeout.max(default_build_timeout);
            }
            build.clone()
        };

        let build_id = build.id;

        let mut job = machine::Job::new(build_id, drv.to_owned());
        job.result.set_start_time_now();
        if self.check_cached_failure(step_info.step.clone()).await {
            job.result.step_status = BuildStatus::CachedFailure;
            self.inner_fail_job(drv, None, job, step_info.step.clone())
                .await?;
            return Ok(RealiseStepResult::CachedFailure);
        }

        self.construct_log_file_path(drv)
            .await
            .clone_into(&mut job.result.log_file);
        // A Busy buildstep row is only cleared once the job is attached to a
        // machine (build_drv) and finalized via succeed_step/fail_step. The
        // input resolution below can fail or be cancelled before that point,
        // so the row is created later, once dispatch is certain.
        let mut db = self.db.get().await?;

        // Resolve derivation inputs: replace `Built` input references with
        // concrete output store paths using `try_resolve_force`. For
        // input-addressed drvs this keeps the original output paths
        // (the "force" part); for CA floating drvs it doesn't matter
        // since there are no `InputAddressed` outputs. CA floating drvs
        // that resolve to a different drv path still need the two-phase
        // build dance.
        let (basic_drv, was_deferred) = {
            // Steps no longer keep the parsed derivation in memory; re-read it
            // from the local store now that the step is actually being realised.
            let Ok(full_drv) = self.read_derivation(drv).await else {
                return Ok(RealiseStepResult::MaybeCancelled);
            };
            let drv_ref = &full_drv;

            // Resolve `Built` input references to concrete store paths.
            let mut basic_drv =
                StepInfo::try_resolve_force(self.connector.store_dir(), &self.db, drv_ref)
                    .await
                    .ok_or_else(|| ResolutionError::ResolveFailed(drv.clone()))?;

            // Input-addressed outputs that transitively depend on a CA
            // derivation come out of eval as `Deferred` because the IA
            // hash can't be computed until the CA dep's path is known.
            // Now that inputs are resolved, fill in the IA paths and
            // matching `$out` env vars via `fill_outputs`. The resolved
            // drv is then routed through the same two-phase dance as
            // CAFloating below so we can detect if resolution changed
            // the drv path.
            let was_deferred = !basic_drv.outputs.is_empty()
                && basic_drv
                    .outputs
                    .values()
                    .any(|o| matches!(o, DerivationOutput::Deferred));
            if was_deferred {
                let unfilled = basic_drv
                    .clone()
                    .map_outputs(|_| harmonia_store_aterm::input_address::UnfilledOutput);
                let filled = harmonia_store_aterm::input_address::fill_outputs(
                    self.connector.store_dir(),
                    unfilled,
                )
                .map_err(|_| ResolutionError::FillDeferredOutputs(drv.clone()))?;
                basic_drv = filled.map_outputs(DerivationOutput::InputAddressed);
            }
            (basic_drv, was_deferred)
        };

        // CA floating derivations and originally-Deferred derivations
        // both need a two-phase build: write the resolved drv to the
        // store via the daemon, get its assigned path, and (if it
        // differs from the original) dispatch a new step for it.
        if was_deferred
            || basic_drv
                .outputs
                .iter()
                .any(|o| matches!(o.1, DerivationOutput::CAFloating(_)))
        {
            // Write the resolved derivation to the store via daemon
            // protocol so we can compare its path.
            let resolved_path = {
                let mut conn = self.connector.connect().await?;
                harmonia_protocol::daemon::write_derivation(
                    &mut conn,
                    self.connector.store_dir(),
                    &basic_drv,
                    false,
                )
                .await?
                .path
            };
            if &resolved_path != drv {
                tracing::info!("resolved CA derivation {drv} -> {resolved_path}");

                // Record the original step directly as Resolved, with
                // `resolvedDrvPath` set so future output lookups can
                // follow the chain.
                step_info.step.set_finished(true);
                {
                    let _step_lock = self.build_step_lock(build_id).lock().await;
                    let mut tx = db.begin_transaction().await?;
                    tx.create_resolved_build_step(
                        self.connector.store_dir(),
                        job.result.get_start_time_as_i64(),
                        build_id,
                        step_info.step.get_drv_path(),
                        step_info.step.get_system().as_deref(),
                        &machine.hostname,
                        &resolved_path,
                        step_info.step.get_output_paths().unwrap_or_default(),
                    )
                    .await?;
                    tx.commit().await?;
                }

                // Only mark the resolved step as a direct build if the
                // unresolved step was the toplevel derivation of the build.
                // Otherwise, `succeed_step` would prematurely mark the build as
                // finished when an intermediate resolved step completes.
                let is_toplevel = build.toplevel.load().as_deref() == Some(&*step_info.step);
                let referring_build = if is_toplevel {
                    Some(build.clone())
                } else {
                    None
                };
                // Create a resolved in-memory step
                // We do not need the global state because they are only relevant when making
                // multiple steps. Our resolved step, by definition, has no dependencies, so
                // only one step will ever be created.
                // finished_drvs: A list of previously created steps within a build.
                // Without this, it is possible that we will make a duplicate step if two different
                // steps in the same build resolve to the same derivation, but it will not cause
                // problems.
                // new_steps: An output list of all created steps. Since only one is being made, the root,
                // we can take the return of the function.
                // new_runnable: An output list of the runnable steps. Again, only one will be made, so we
                // can take the function return.
                let resolved_step = match self
                    .create_step(
                        build.clone(),
                        resolved_path.clone(),
                        referring_build,
                        None,
                        Arc::new(parking_lot::RwLock::new(HashSet::new())),
                        Arc::new(parking_lot::RwLock::new(HashSet::new())),
                        InjectCtx::oneshot(self.read_pool.clone()),
                    )
                    .await
                {
                    CreateStepResult::None => {
                        // The resolved derivation is already built, so no new
                        // step will run. Finish the owning builds as cached and
                        // wake dependents with the resolved outputs.
                        let (direct, output) = match self
                            .finish_direct_builds_cached(&step_info.step, &resolved_path)
                            .await
                        {
                            Ok(finished) => finished,
                            Err(e) => {
                                // Nothing was recorded for the builds yet, so
                                // unfinish the step and let it be dispatched,
                                // and resolved, again rather than strand them.
                                step_info.step.set_finished(false);
                                return Err(e);
                            }
                        };
                        if direct.is_empty() {
                            self.steps.remove(step_info.step.get_drv_path());
                        }
                        self.finish_step_rdeps(&step_info.step, &resolved_path, &output, &direct)
                            .await;
                        return Ok(RealiseStepResult::Resolved);
                    }
                    CreateStepResult::Valid(step) => step,
                    CreateStepResult::PreviousFailure(step) => {
                        self.handle_previous_failure(build.clone(), step.clone())
                            .await?;
                        return Ok(RealiseStepResult::CachedFailure);
                    }
                };

                // Do not dispatch a resolved step that only waits for its
                // outputs to be uploaded; the upload completion wakes its
                // rdeps instead.
                if !resolved_step.get_finished() && !resolved_step.has_pending_upload() {
                    resolved_step.make_runnable();
                }

                // The in-memory `Arc<Step>` objects are kept alive by having a reference
                // from a `Build` (if they are the root build) or a dependant `Step`
                // (if they are not).
                // Therefore, we must prevent our new resolved step from being garbage
                // collected by marking it as a dependency of the old step's reverse
                // dependencies and, if it was the root derivation, as the new root
                // derivation of the build.

                // Replace the original step with the resolved step in the
                // dependency graph.  Each step that depended on the original
                // (unresolved) step must now depend on the resolved step
                // instead, otherwise it will never become runnable (the
                // original step's drv path differs from the resolved one, so
                // completing the resolved step wouldn't clear the dep).
                let mut late = Vec::new();
                for rdep in step_info.step.clone_rdeps() {
                    if let Some(dep_step) = rdep.step.upgrade() {
                        dep_step.remove_dep(&step_info.step);
                        // relation must survive the swap or pop_dynamic_rdeps never fires
                        if !resolved_step.make_rdep(&dep_step, rdep.relation.clone()) {
                            late.push((dep_step, rdep.relation));
                        }
                    }
                }
                if !late.is_empty() {
                    self.wake_late_rdeps(&resolved_step, &resolved_path, late)
                        .await;
                }

                // Make the resolved step the new root of every build whose
                // root was the unresolved step, not just the one dispatched
                // here; the unresolved step is finished and will never
                // succeed for them.
                let mut roots = step_info.step.get_direct_builds();
                if !roots.iter().any(|b| Arc::ptr_eq(b, &build)) {
                    roots.push(build.clone());
                }
                for b in roots {
                    if *b
                        .toplevel
                        .compare_and_swap(&step_info.step, Some(resolved_step.clone()))
                        == Some(step_info.step.clone())
                    {
                        if !Arc::ptr_eq(&b, &build) {
                            resolved_step.add_referring_data(Some(&b), None);
                        }
                        b.propagate_priorities();
                    }
                }

                // New steps runnable
                self.trigger_dispatch();

                // No more work to do, build will happen in another step
                return Ok(RealiseStepResult::Resolved);
            }
        }

        // Encode the force-resolved derivation as protobuf to send to the builder.
        let resolved_drv = hydra_proto::nix::store::derivation::v1::Basic::from(&basic_drv);

        // Input resolution succeeded; create the Busy row now that the step
        // will be dispatched and finalized by succeed_step/fail_step.
        let step_nr = {
            let _step_lock = self.build_step_lock(build_id).lock().await;
            let mut tx = db.begin_transaction().await?;
            let step_nr = tx
                .create_build_step(
                    self.connector.store_dir(),
                    Some(job.result.get_start_time_as_i64()),
                    build_id,
                    step_info.step.get_drv_path(),
                    step_info.step.get_system().as_deref(),
                    &machine.hostname,
                    BuildStatus::Busy,
                    None,
                    None,
                    step_info.step.get_output_paths().unwrap_or_default(),
                )
                .await?;
            tx.commit().await?;
            step_nr
        };
        job.step_nr = step_nr;

        // Schedule the step before the builder sees it, so builder reports and
        // a concurrent remove_machine find it. Nothing can fail between here
        // and `dispatch_result`, so only its error path has to remove the entry.
        self.queues
            .add_job_to_scheduled(&step_info, &queue, machine.clone())
            .await;
        // Finalize the Busy row if dispatch fails below; otherwise it lingers
        // busy until restart while the step is re-dispatched under a new stepnr.
        let dispatch_result: Result<(), StateError> = async {
        db.notify_build_started(build_id).await?;
        tracing::info!(
            "Submitting build drv={drv} on machine={} hostname={} build_id={build_id} step_nr={}",
            machine.id,
            machine.hostname,
            job.step_nr,
        );
        self.db
            .get()
            .await?
            .update_build_step(db::models::UpdateBuildStep {
                build_id,
                step_nr: job.step_nr,
                status: db::models::StepStatus::Connecting,
            })
            .await?;
        machine
            .build_drv(
                job,
                drv.clone(),
                default_max_log_size,
                self.config.max_output_size(),
                max_silent_time,
                build_timeout,
                // TODO: cleanup
                if self.config.use_presigned_uploads() {
                    let remote_stores = self.remote_stores.read();
                    remote_stores.iter().find_map(|s| match s {
                        RemoteStoreBackend::S3(s) => Some(hydra_proto::PresignedUploadOpts {
                            upload_debug_info: s.cfg.write_debug_info,
                        }),
                        RemoteStoreBackend::NixCopy(_) => None,
                    })
                } else {
                    None
                },
                resolved_drv,
            )?;
        Ok(())
        }
        .await;
        if let Err(e) = dispatch_result {
            self.queues.remove_job_from_scheduled(drv).await;
            if let Err(e2) = self.abort_orphaned_build_step(build_id, step_nr).await {
                tracing::error!(
                    "Failed to clear busy step after dispatch failure build_id={build_id} step_nr={step_nr} e={e2}"
                );
            }
            return Err(e);
        }
        self.metrics.nr_steps_started.inc();
        self.metrics.nr_steps_building.add(1);
        Ok(RealiseStepResult::Valid)
    }

    #[tracing::instrument(skip(self), fields(%drv))]
    async fn construct_log_file_path(&self, drv: &StorePath) -> std::path::PathBuf {
        let mut log_file = self.log_dir.clone();
        let base = drv.to_string();
        let (dir, file) = base.split_at(2);
        log_file.push(format!("{dir}/"));
        if let Err(e) = fs_err::tokio::create_dir_all(&log_file).await {
            tracing::warn!("failed to create log directory {log_file:?}: {e}");
        }
        log_file.push(file);
        log_file
    }

    #[tracing::instrument(skip(self), fields(%drv), err)]
    pub async fn new_log_file(
        &self,
        drv: &StorePath,
    ) -> Result<fs_err::tokio::File, std::io::Error> {
        let log_file = self.construct_log_file_path(drv).await;
        tracing::debug!("opening {log_file:?}");

        fs_err::tokio::File::options()
            .create(true)
            .truncate(true)
            .write(true)
            .read(false)
            .mode(0o666)
            .open(log_file)
            .await
    }

    #[allow(clippy::cast_possible_truncation)]
    #[tracing::instrument(skip(self, ctx), err)]
    async fn process_single_build(
        self: &Arc<Self>,
        id: BuildID,
        ctx: Arc<InjectCtx>,
    ) -> Result<Option<ProcessedBuild>, StateError> {
        let Some(build) = ctx.new_builds_by_id.read().get(&id).cloned() else {
            return Ok(None);
        };

        let new_runnable = Arc::new(parking_lot::RwLock::new(HashSet::<Arc<Step>>::new()));
        let nr_added: Arc<AtomicI64> = Arc::new(0.into());
        let now = Instant::now();

        self.create_build(build, nr_added.clone(), new_runnable.clone(), ctx)
            .await?;

        // we should never run into this issue
        #[allow(clippy::cast_possible_truncation)]
        let elapsed = now.elapsed().as_millis() as u64;

        Ok(Some(ProcessedBuild {
            _id: id,
            nr_added,
            new_runnable,
            elapsed,
        }))
    }

    #[tracing::instrument(skip(self, new_ids, new_builds_by_id, new_builds_by_path), err)]
    async fn process_new_builds(
        self: &Arc<Self>,
        new_ids: Vec<BuildID>,
        new_builds_by_id: HashMap<BuildID, Arc<Build>>,
        new_builds_by_path: HashMap<StorePath, HashSet<BuildID>>,
    ) -> Result<bool, StateError> {
        use futures::stream::StreamExt as _;

        let starttime = jiff::Timestamp::now();
        let ctx = Arc::new(InjectCtx {
            finished_drvs: parking_lot::RwLock::new(HashSet::new()),
            new_builds_by_id: parking_lot::RwLock::new(new_builds_by_id),
            new_builds_by_path,
            pool: self.read_pool.clone(),
        });

        let mut futures = futures::stream::FuturesUnordered::new();
        let mut ids_iter = new_ids.into_iter();

        for _ in 0..MAX_CONCURRENT_BUILD_INJECTION {
            if let Some(id) = ids_iter.next() {
                futures.push(Box::pin(Self::process_single_build(self, id, ctx.clone())));
            }
        }

        let mut early_exit = false;

        while let Some(result) = futures.next().await {
            let processed = result?;

            // Check early exit only once, after each completed build.
            // If already exiting, we let in-flight tasks drain naturally.
            if !early_exit {
                let stop_queue_run_after = self.config.get_stop_queue_run_after();
                if let Some(stop_queue_run_after) = stop_queue_run_after
                    && jiff::Timestamp::now() > (starttime + stop_queue_run_after)
                {
                    early_exit = true;
                    self.metrics.queue_checks_early_exits.inc();
                }
            }

            // Refill for every completed future, also those that resolved to
            // None, otherwise the in-flight set shrinks until the run ends.
            if !early_exit && let Some(id) = ids_iter.next() {
                futures.push(Box::pin(Self::process_single_build(self, id, ctx.clone())));
            }

            let Some(ProcessedBuild {
                nr_added,
                new_runnable,
                elapsed,
                ..
            }) = processed
            else {
                continue;
            };

            self.metrics.build_read_time_ms.inc_by(elapsed);

            {
                let new_runnable = new_runnable.read();
                tracing::debug!(
                    "got {} new runnable steps from {} new builds",
                    new_runnable.len(),
                    nr_added.load(Ordering::Relaxed)
                );
                for r in new_runnable.iter() {
                    r.make_runnable();
                }
            }
            if let Ok(added_u64) = u64::try_from(nr_added.load(Ordering::Relaxed)) {
                self.metrics.nr_builds_read.inc_by(added_u64);
            }
        }

        // This is here to ensure that we dont have any deps to finished steps
        // This can happen because step creation is async and is_new can return a step that is
        // still undecided if its finished or not.
        self.steps.make_rdeps_runnable();

        // we can just always trigger dispatch as we might have a free machine and its cheap
        self.metrics.queue_checks_finished.inc();
        self.trigger_dispatch();
        if let Some(fod_checker) = &self.fod_checker {
            fod_checker.trigger_traverse();
        }
        Ok(early_exit)
    }

    #[tracing::instrument(skip(self), err)]
    async fn process_queue_change(&self) -> Result<(), db::Error> {
        let mut db = self.db.get().await?;
        let curr_ids: HashMap<_, _> = db
            .get_not_finished_builds_fast()
            .await?
            .into_iter()
            .map(|b| (b.id, b.globalpriority))
            .collect();
        self.builds.update_priorities(&curr_ids);

        let cancelled_steps = self.queues.kill_active_steps().await;
        for (drv_path, machine_id) in cancelled_steps {
            if let Err(e) = self
                .fail_step(
                    machine_id,
                    &drv_path,
                    BuildResultState::Cancelled,
                    BuildTimings::default(),
                    None,
                )
                .await
            {
                tracing::error!(
                    "Failed to abort step machine_id={machine_id} drv={drv_path} e={e}",
                );
            }
        }
        Ok(())
    }
}

/// Errors from looking up derivations.
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum DrvLookupError {
    #[error("drv not found")]
    DrvNotFound,

    #[error("derivation not found")]
    DerivationNotFound,
}

impl State {
    #[tracing::instrument(skip(self), fields(%drv_path))]
    pub async fn queue_one_build(
        &self,
        jobset_id: i32,
        drv_path: &StorePath,
    ) -> Result<(), StateError> {
        let mut db = self.db.get().await?;
        let drv = self.read_derivation(drv_path).await?;
        let mut tx = db.begin_transaction().await?;
        tx.insert_debug_build(
            self.connector.store_dir(),
            jobset_id,
            drv_path,
            std::str::from_utf8(&drv.platform).map_err(StateError::InvalidPlatformUtf8)?,
        )
        .await?;
        tx.notify_builds_added().await?;
        tx.commit().await?;
        Ok(())
    }

    #[tracing::instrument(skip(self), err)]
    pub(crate) async fn manually_add_queue_build(
        self: &Arc<Self>,
        build_id: BuildID,
    ) -> Result<(), StateError> {
        let mut new_ids = Vec::<BuildID>::new();
        let mut new_builds_by_id = HashMap::<BuildID, Arc<Build>>::new();
        let mut new_builds_by_path = HashMap::<StorePath, HashSet<BuildID>>::new();

        {
            let mut conn = self.db.get().await?;
            for b in conn
                .get_not_finished_builds(self.connector.store_dir())
                .await?
                .into_iter()
                .filter(|b| b.id == build_id)
            {
                let jobset = self
                    .jobsets
                    .create(&mut conn, b.jobset_id, &b.project, &b.jobset)
                    .await?;
                let build = Build::new(b, jobset)?;
                new_ids.push(build.id);
                new_builds_by_id.insert(build.id, build.clone());
                new_builds_by_path
                    .entry(build.drv_path.clone())
                    .or_insert_with(HashSet::new)
                    .insert(build.id);
            }
        }
        tracing::debug!("new_ids: {new_ids:?}");
        tracing::debug!("new_builds_by_id: {new_builds_by_id:?}");
        tracing::debug!("new_builds_by_path: {new_builds_by_path:?}");

        if new_ids.is_empty() {
            return Ok(());
        }

        let _early_exit =
            Box::pin(self.process_new_builds(new_ids, new_builds_by_id, new_builds_by_path))
                .await?;
        Ok(())
    }

    #[tracing::instrument(skip(self), err)]
    pub async fn get_queued_builds(self: &Arc<Self>) -> Result<bool, StateError> {
        self.metrics.queue_checks_started.inc();

        let mut new_ids = Vec::<BuildID>::with_capacity(1000);
        let mut new_builds_by_id = HashMap::<BuildID, Arc<Build>>::with_capacity(1000);
        let mut new_builds_by_path = HashMap::<StorePath, HashSet<BuildID>>::with_capacity(1000);
        let mut known_builds = Vec::new();

        {
            let mut conn = self.db.get().await?;
            for b in conn
                .get_not_finished_builds(self.connector.store_dir())
                .await?
            {
                if let Some(build) = self.builds.get(b.id) {
                    known_builds.push(build);
                    continue;
                }
                let jobset = self
                    .jobsets
                    .create(&mut conn, b.jobset_id, &b.project, &b.jobset)
                    .await?;
                let build = Build::new(b, jobset)?;
                new_ids.push(build.id);
                new_builds_by_id.insert(build.id, build.clone());
                new_builds_by_path
                    .entry(build.drv_path.clone())
                    .or_insert_with(HashSet::new)
                    .insert(build.id);
            }
        }
        tracing::debug!("new_ids: {new_ids:?}");
        tracing::debug!("new_builds_by_id: {new_builds_by_id:?}");
        tracing::debug!("new_builds_by_path: {new_builds_by_path:?}");

        let early_exit =
            Box::pin(self.process_new_builds(new_ids, new_builds_by_id, new_builds_by_path))
                .await?;
        // Runs after ingestion so new builds don't wait for the recheck's
        // store lookups.
        self.recheck_known_builds(known_builds).await;
        Ok(early_exit)
    }

    #[tracing::instrument(skip(self))]
    pub fn start_queue_monitor_loop(self: Arc<Self>) -> tokio::task::AbortHandle {
        let task = tokio::task::spawn({
            async move {
                if let Err(e) = Box::pin(self.queue_monitor_loop()).await {
                    tracing::error!("Failed to spawn queue monitor loop. e={e}");
                }
            }
        });
        task.abort_handle()
    }

    async fn wait_for_queue_notification<E: std::fmt::Display>(
        listener: &mut (impl futures::Stream<Item = Result<db::Notification, E>> + Unpin),
        timeout: Option<std::time::Duration>,
    ) -> Option<String> {
        let next = listener.try_next();
        let result = if let Some(timeout) = timeout {
            tokio::select! {
                () = tokio::time::sleep(timeout) => return Some("timer_reached".into()),
                v = next => v,
            }
        } else {
            next.await
        };
        match result {
            Ok(Some(v)) => Some(v.channel().to_owned()),
            Ok(None) => None,
            Err(e) => {
                tracing::warn!("PgListener failed with e={e}");
                None
            }
        }
    }

    #[tracing::instrument(skip(self), err)]
    async fn queue_monitor_loop(self: &Arc<Self>) -> Result<(), StateError> {
        let mut listener = self
            .db
            .listener(vec![
                "builds_added",
                "builds_restarted",
                "builds_cancelled",
                "builds_deleted",
                "builds_bumped",
                "jobset_shares_changed",
            ])
            .await?;

        let mut consecutive_failures = 0u32;
        loop {
            let before_work = Instant::now();
            // no cache in daemon protocol
            let early_exit = match self.get_queued_builds().await {
                Ok(early_exit) => early_exit,
                Err(e) => {
                    // Back off instead of retrying immediately: a persistent
                    // failure would otherwise busy-loop, re-reading the whole
                    // queue at full speed.
                    consecutive_failures += 1;
                    let backoff = std::time::Duration::from_secs(
                        2u64.saturating_pow(consecutive_failures.min(6)),
                    );
                    tracing::error!(
                        "get_queued_builds failed inside queue monitor loop (retrying in {backoff:?}): {e:?}"
                    );
                    tokio::time::sleep(backoff).await;
                    continue;
                }
            };
            consecutive_failures = 0;

            #[allow(clippy::cast_possible_truncation)]
            self.metrics
                .queue_monitor_time_spent_running
                .inc_by(before_work.elapsed().as_micros() as u64);

            let before_sleep = Instant::now();
            let timeout = if early_exit {
                // Short poll: process maybe pending notifications, then re-run immediately.
                Some(std::time::Duration::from_millis(100))
            } else {
                self.config.get_queue_trigger_timer()
            };
            let Some(notification) =
                Self::wait_for_queue_notification(&mut listener, timeout).await
            else {
                continue;
            };
            self.metrics.nr_queue_wakeups.inc();
            tracing::trace!("New notification from PgListener. notification={notification:?}");

            match notification.as_ref() {
                "builds_added" => {
                    tracing::debug!("got notification: new builds added to the queue");
                }
                "builds_restarted" => tracing::debug!("got notification: builds restarted"),
                "builds_cancelled" | "builds_deleted" | "builds_bumped" => {
                    tracing::info!("got notification: builds cancelled or bumped");
                    if let Err(e) = self.process_queue_change().await {
                        tracing::error!("Failed to process queue change. e={e}");
                    }
                }
                "jobset_shares_changed" => {
                    tracing::info!("got notification: jobset shares changed");
                    match self.db.get().await {
                        Ok(mut conn) => {
                            if let Err(e) = self.jobsets.handle_change(&mut conn).await {
                                tracing::error!("Failed to handle jobset change. e={e}");
                            }
                        }
                        Err(e) => {
                            tracing::error!(
                                "Failed to get db connection for event 'jobset_shares_changed'. e={e}"
                            );
                        }
                    }
                }
                _ => (),
            }

            #[allow(clippy::cast_possible_truncation)]
            self.metrics
                .queue_monitor_time_spent_waiting
                .inc_by(before_sleep.elapsed().as_micros() as u64);
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn start_dispatch_loop(self: Arc<Self>) -> tokio::task::AbortHandle {
        let task = tokio::task::spawn({
            async move {
                loop {
                    let before_sleep = Instant::now();
                    let dispatch_trigger_timer = self.config.get_dispatch_trigger_timer();
                    if let Some(timer) = dispatch_trigger_timer {
                        tokio::select! {
                            () = self.notify_dispatch.notified() => {},
                            () = tokio::time::sleep(timer) => {},
                        };
                    } else {
                        self.notify_dispatch.notified().await;
                    }
                    tracing::debug!("starting dispatch");

                    #[allow(clippy::cast_possible_truncation)]
                    self.metrics
                        .dispatcher_time_spent_waiting
                        .inc_by(before_sleep.elapsed().as_micros() as u64);

                    self.metrics.nr_dispatcher_wakeups.inc();
                    let before_work = Instant::now();
                    self.clone().do_dispatch_once().await;

                    let elapsed = before_work.elapsed();
                    // Coalesce trigger bursts; every finished build notifies.
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

                    #[allow(clippy::cast_possible_truncation)]
                    self.metrics
                        .dispatcher_time_spent_running
                        .inc_by(elapsed.as_micros() as u64);

                    #[allow(clippy::cast_possible_truncation)]
                    self.metrics
                        .dispatch_time_ms
                        .inc_by(elapsed.as_millis() as u64);
                }
            }
        });
        task.abort_handle()
    }

    #[tracing::instrument(skip(self))]
    pub fn start_uploader_queue(self: Arc<Self>) -> tokio::task::AbortHandle {
        let task = tokio::task::spawn({
            async move {
                loop {
                    let store = self.store.clone();
                    let local_store = self.connector.clone();
                    let s3_stores: Vec<binary_cache::S3BinaryCacheClient> = {
                        let r = self.remote_stores.read();
                        r.iter()
                            .filter_map(|s| match s {
                                RemoteStoreBackend::S3(s) => Some((**s).clone()),
                                RemoteStoreBackend::NixCopy(_) => None,
                            })
                            .collect()
                    };
                    let overflow_store = self.overflow_store.read().as_deref().cloned();
                    let limit = self.config.get_concurrent_upload_limit();
                    if limit < 2 {
                        self.uploader
                            .upload_once(store, local_store, s3_stores, overflow_store)
                            .await;
                    } else {
                        self.uploader
                            .upload_many(store, local_store, s3_stores, overflow_store, limit)
                            .await;
                    }
                }
            }
        });
        task.abort_handle()
    }

    /// Process queued copies from the overflow store to the default store.
    #[tracing::instrument(skip(self))]
    pub fn start_copier_queue(self: Arc<Self>) -> tokio::task::AbortHandle {
        let task = tokio::task::spawn(async move {
            loop {
                let overflow = self.overflow_store.read().clone();
                let (Some(source), Some(dest)) = (overflow, self.first_s3_remote_store()) else {
                    tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                    continue;
                };
                match self.uploader.copy_once(&source, &dest).await {
                    Some(true) => self.metrics.nr_overflow_copies_succeeded.inc(),
                    Some(false) => self.metrics.nr_overflow_copies_failed.inc(),
                    None => {}
                }
            }
        });
        task.abort_handle()
    }

    /// Process upload completions for steps gated on
    /// [`OutputAvailability::PendingUpload`]: only once their outputs exist
    /// in the remote binary cache that builders fetch inputs from may the
    /// steps finish and their rdeps be dispatched.
    #[tracing::instrument(skip(self))]
    pub fn start_upload_completion_loop(self: Arc<Self>) -> tokio::task::AbortHandle {
        let task = tokio::task::spawn(async move {
            let Some(mut rx) = self.upload_completion_rx.lock().take() else {
                tracing::error!("upload completion loop started twice");
                return;
            };
            while let Some(drv_path) = rx.recv().await {
                self.finish_uploaded_step(&drv_path).await;
            }
        });
        task.abort_handle()
    }

    #[tracing::instrument(skip(self), fields(%drv_path))]
    async fn finish_uploaded_step(self: &Arc<Self>, drv_path: &StorePath) {
        let Some(step) = self.steps.get(drv_path) else {
            // Step is gone (e.g. the upload was re-queued from disk after a
            // restart); the queue monitor revalidates it on the next run.
            return;
        };
        if step.get_finished() {
            return;
        }
        if step.has_dynamic_rdeps() {
            // Like `succeed_step`, give dynamic rdeps steps for the
            // derivations these outputs name before waking them.
            step.set_finished(true);
            match self.get_build_output_cached(drv_path).await {
                Ok(output) => {
                    self.finish_step_rdeps(&step, drv_path, &output, &step.get_direct_builds())
                        .await;
                }
                Err(e) => {
                    tracing::error!("Could not read outputs of {drv_path} for dynamic rdeps: {e}");
                    step.make_rdeps_runnable();
                }
            }
        } else {
            complete_step(&step);
        }
        if let Some(fod_checker) = &self.fod_checker {
            fod_checker.to_traverse(drv_path);
        }
        self.finish_direct_builds(&step).await;
        self.trigger_dispatch();
    }

    /// Mark the builds whose toplevel is this finished step as cached
    /// successes and drop them from memory.
    async fn finish_direct_builds(&self, step: &Step) {
        for build in step.get_direct_builds() {
            let build_id = build.id;
            if let Err(e) = self.handle_cached_build(build).await {
                tracing::error!("failed to handle cached build {build_id}: {e}");
            }
            self.builds.remove_by_id(build_id);
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn trigger_dispatch(&self) {
        self.notify_dispatch.notify_one();
    }

    #[tracing::instrument(skip(self))]
    async fn do_dispatch_once(self: Arc<Self>) {
        // Prune old historical build step info from the jobsets.
        self.jobsets.prune();
        if self.config.get_step_sort_fn() == crate::config::StepSortFn::WithCriticalPath {
            // New steps start with cp_length 0 and sort last until the next
            // recomputation; acceptable for a priority heuristic.
            self.steps.compute_critical_paths_throttled(60);
        }
        let mut new_runnable = self.steps.drain_pending_runnable();
        new_runnable.extend(self.steps.clone_runnable_throttled(300));

        let now = jiff::Timestamp::now();
        let mut new_queues = HashMap::<System, Vec<StepInfo>>::with_capacity(10);
        for r in new_runnable {
            let Some(system) = r.get_system() else {
                continue;
            };
            if r.atomic_state.tries.load(Ordering::Relaxed) > 0 {
                continue;
            }
            // Only offer steps that are not already held in the queues.
            if !r.try_mark_queued() {
                continue;
            }
            let step_info = StepInfo::new(r.clone());

            new_queues
                .entry(system)
                .or_insert_with(|| Vec::with_capacity(100))
                .push(step_info);
        }

        for (system, jobs) in new_queues {
            self.queues
                .insert_new_jobs(
                    system,
                    jobs,
                    &now,
                    self.config.get_step_sort_fn(),
                    &self.metrics,
                )
                .await;
        }
        self.queues.remove_all_weak_pointer().await;

        let free_fn = self.config.get_machine_free_fn();
        let nr_steps_waiting_all_queues = self
            .queues
            .process(
                {
                    let state = self.clone();
                    async move |constraint: queue::JobConstraint| {
                        Box::pin(state.clone().realise_drv_on_valid_machine(constraint)).await
                    }
                },
                |system: &str| self.machines.has_capacity_for_system(system, free_fn),
                &self.metrics,
            )
            .await;
        self.metrics
            .nr_steps_waiting
            .set(nr_steps_waiting_all_queues);

        self.abort_unsupported().await;
    }

    #[tracing::instrument(skip(self, step_status), fields(%build_id, %machine_id), err)]
    pub async fn update_build_step(
        &self,
        build_id: uuid::Uuid,
        machine_id: uuid::Uuid,
        step_status: db::models::StepStatus,
    ) -> Result<(), db::Error> {
        let build_id_and_step_nr = self.machines.get_machine_by_id(machine_id).and_then(|m| {
            tracing::debug!(
                "get job from machine by build_id: build_id={build_id} m={}",
                m.id
            );
            m.get_build_id_and_step_nr_by_uuid(build_id)
        });

        let Some((build_id, step_nr)) = build_id_and_step_nr else {
            tracing::warn!(
                "Failed to find job with build_id and step_nr for build_id={build_id:?} machine_id={machine_id:?}."
            );
            return Ok(());
        };
        self.db
            .get()
            .await?
            .update_build_step(db::models::UpdateBuildStep {
                build_id,
                step_nr,
                status: step_status,
            })
            .await?;
        Ok(())
    }
}

/// Errors from looking up steps/jobs in the in-memory queues.
#[derive(Debug, thiserror::Error)]
pub enum StepLookupError {
    #[error("step is missing in queues.scheduled")]
    StepNotScheduled,

    #[error("job is missing in machine.jobs m={0}")]
    JobNotOnMachine(String),

    #[error("step is owned by a different machine (scheduled={scheduled}, reporting={reporting})")]
    StepOwnedByOtherMachine {
        scheduled: uuid::Uuid,
        reporting: uuid::Uuid,
    },
}

impl State {
    #[allow(clippy::too_many_lines)]
    #[tracing::instrument(skip(self, output), fields(%machine_id, %drv_path), err)]
    pub async fn succeed_step(
        self: &Arc<Self>,
        machine_id: uuid::Uuid,
        drv_path: &StorePath,
        output: BuildOutput,
    ) -> Result<(), StateError> {
        tracing::info!("marking job as done: drv_path={drv_path}");
        // Peek (not remove) so the step cannot be re-dispatched mid-finalize;
        // the guard reconciles the row if an early return precedes disarm.
        let (mut guard, item, mut job) = self
            .claim_owned_step(machine_id, drv_path, BuildStatus::Success)
            .await?;

        item.step_info.step.set_finished(true);

        // Verify that for outputs with statically-known paths (input-addressed
        // and fixed content-addressed), the paths reported by the builder match
        // what we compute from the derivation.  A mismatch here would mean that
        // the queue runner and builder are disagreeing on what the drv itself
        // means (regardless of what it produces) which would be an "all bets
        // are off" bug.
        if let Some(expected) = item.step_info.step.get_output_paths() {
            for (name, expected_path) in &expected {
                let Some(expected_path) = expected_path else {
                    continue; // path not statically known (Deferred/CAFloating/Impure)
                };
                if let Some(actual_path) = output.outputs.get(name)
                    && expected_path != actual_path
                {
                    return Err(StateError::from(ResolutionError::OutputPathMismatch {
                        name: name.to_string(),
                        drv: drv_path.clone(),
                        expected: self
                            .connector
                            .store_dir()
                            .display(expected_path)
                            .to_string(),
                        actual: self.connector.store_dir().display(actual_path).to_string(),
                    }));
                }
            }
        }

        job.result.step_status = BuildStatus::Success;
        job.result.set_stop_time_now();
        job.result.set_overhead(output.timings.get_overhead())?;

        let total_step_time = job.result.get_total_step_time_ms();
        item.machine
            .stats
            .track_build_success(output.timings, total_step_time);
        self.metrics.track_build_success(
            output.timings,
            total_step_time,
            item.step_info.step.get_system().as_deref(),
        );

        finish_build_step(
            &self.db,
            self.connector.store_dir(),
            job.build_id,
            job.step_nr,
            &job.result,
            Some(&item.machine.hostname),
            Some(&output.outputs),
        )
        .await?;

        // Row finalized; release ownership and disarm. The step stays finished,
        // so the dispatch loop will not re-pick it.
        item.machine.remove_job(drv_path);
        self.queues.remove_job_from_scheduled(drv_path).await;
        self.queues.remove_job(&item.step_info).await;
        guard.disarm();

        // Without presigned uploads, builders import outputs from the queue
        // runner's local store, so pin them with GC roots until consumed.
        // Best-effort: a failed root must not fail the build.
        if !self.config.use_presigned_uploads() {
            for out_path in output.outputs.values() {
                if let Err(e) = self.add_root(out_path).await {
                    tracing::warn!("failed to create GC root for {out_path}: {e}");
                }
            }
        }

        // Copy outputs to non-S3 stores via `nix copy`.
        {
            let nix_copy_uris: Vec<String> = {
                let stores = self.remote_stores.read();
                stores
                    .iter()
                    .filter_map(|s| match s {
                        RemoteStoreBackend::NixCopy(uri) => Some(uri.clone()),
                        RemoteStoreBackend::S3(_) => None,
                    })
                    .collect()
            };
            if !nix_copy_uris.is_empty() {
                let paths: Vec<String> = output
                    .outputs
                    .values()
                    .map(|p| self.connector.store_dir().display(p).to_string())
                    .collect();
                for dest_uri in &nix_copy_uris {
                    let output = tokio::process::Command::new(&self.nix)
                        .arg("--extra-experimental-features")
                        .arg("nix-command")
                        .arg("copy")
                        .arg("--from")
                        .arg(self.nix_daemon_config.to_uri())
                        .arg("--to")
                        .arg(dest_uri)
                        .args(&paths)
                        .output()
                        .await;
                    match output {
                        Ok(out) if out.status.success() => {
                            tracing::info!("Copied {} paths to {dest_uri}", paths.len());
                        }
                        Ok(out) => {
                            tracing::error!(
                                "nix copy to {dest_uri} failed: {}",
                                str::from_utf8(&out.stderr).unwrap_or("Invalid UTF-8")
                            );
                        }
                        Err(e) => {
                            tracing::error!("Failed to run nix copy to {dest_uri}: {e}");
                        }
                    }
                }
            }
        }

        let outputs_to_upload = if self.config.use_presigned_uploads() {
            Vec::new()
        } else {
            output.outputs.values().cloned().collect()
        };
        self.schedule_step_upload(&job, &item.step_info.step, outputs_to_upload)
            .await;

        // Write build trace entries for CA floating outputs to binary caches.
        // These map (resolved_drv_path, output_name) -> concrete_output_path,
        // allowing clients to look up outputs by derivation path.
        //
        // TODO: this only reaches S3 caches, so a Hydra backed by anything
        // else has no build trace entries to offer. `BuildStepOutputs` in the
        // database already records the same mapping and is what the
        // `build-trace-v2/` route serves from; what is missing there is the
        // signature, which is computed just below.
        {
            let has_ca_floating = item.step_info.step.has_ca_floating_outputs();
            if has_ca_floating {
                // Overflow-only steps write their build trace entries to the overflow store.
                let s3_stores: Vec<binary_cache::S3BinaryCacheClient> =
                    if self.step_wants_overflow(&item.step_info.step) {
                        self.overflow_store
                            .read()
                            .as_deref()
                            .cloned()
                            .into_iter()
                            .collect()
                    } else {
                        let r = self.remote_stores.read();
                        r.iter()
                            .filter_map(|s| match s {
                                RemoteStoreBackend::S3(s) => Some((**s).clone()),
                                RemoteStoreBackend::NixCopy(_) => None,
                            })
                            .collect()
                    };
                for (output_name, out_path) in &output.outputs {
                    let entry = Realisation {
                        key: DrvOutput {
                            drv_path: drv_path.clone(),
                            output_name: output_name.clone(),
                        },
                        value: UnkeyedRealisation {
                            out_path: out_path.clone(),
                            signatures: BTreeSet::default(),
                        },
                    };
                    for s3 in &s3_stores {
                        if let Err(e) = s3.write_build_trace_entry(entry.clone()).await {
                            tracing::warn!(
                                "Failed to write build trace entry for {drv_path}^{output_name}: {e}"
                            );
                        }
                    }
                }
            }
        }

        let mut direct = item.step_info.step.get_direct_builds();
        // Lock build rows in id order so concurrent completions can't deadlock.
        direct.sort_by_key(|b| b.id);
        if direct.is_empty() {
            self.steps.remove(item.step_info.step.get_drv_path());
        }

        {
            let start_time = job.result.get_start_time_as_i64();
            let stop_time = job.result.get_stop_time_as_i64();
            crate::utils::with_serialization_retry("succeed_step", || async {
                let mut db = self.db.get().await?;
                let mut tx = db.begin_transaction().await?;
                for b in &direct {
                    let is_cached = job.build_id != b.id || job.result.is_cached;
                    tx.mark_succeeded_build(
                        get_mark_build_sccuess_data(b, &output),
                        is_cached,
                        start_time,
                        stop_time,
                        self.connector.store_dir(),
                    )
                    .await?;
                }
                Ok(tx.commit().await?)
            })
            .await?;
            for _ in &direct {
                self.metrics.nr_builds_done.inc();
            }
        }

        // Remove the direct dependencies from 'builds'. This will cause them to be
        // destroyed.
        for b in &direct {
            b.set_finished_in_db(true);
            self.builds.remove_by_id(b.id);
        }

        {
            let mut db = self.db.get().await?;
            let mut tx = db.begin_transaction().await?;
            for b in &direct {
                tx.notify_build_finished(b.id, &[]).await?;
            }

            tx.commit().await?;
        }

        self.finish_step_rdeps(&item.step_info.step, drv_path, &output, &direct)
            .await;
        Ok(())
    }

    /// Wake a finished step's reverse dependencies. Dynamic rdeps are
    /// handled first so the generated derivations in `output` get steps
    /// before `make_rdeps_runnable` runs.
    ///
    /// A dynamic rdep that cannot be handled is logged and skipped, so the
    /// others, and `make_rdeps_runnable`, still run.
    async fn finish_step_rdeps(
        self: &Arc<Self>,
        step: &Arc<Step>,
        drv_path: &StorePath,
        output: &BuildOutput,
        direct: &[Arc<Build>],
    ) {
        for (dep_step, output_name, relation) in step.pop_dynamic_rdeps() {
            let Some(dependent_step) = dep_step.upgrade() else {
                continue;
            };
            self.attach_dynamic_rdep(
                step,
                drv_path,
                output,
                direct,
                &dependent_step,
                &output_name,
                relation,
            )
            .await;
        }
        step.make_rdeps_runnable();

        // always trigger dispatch, as we now might have a free machine again
        self.trigger_dispatch();
    }

    /// Wake dependents that [`Step::make_rdep`] turned away because `step`
    /// (built from `drv_path`) had already finished, so neither
    /// `finish_step_rdeps` nor `make_rdeps_runnable` will see them.
    async fn wake_late_rdeps(
        self: &Arc<Self>,
        step: &Arc<Step>,
        drv_path: &StorePath,
        late: Vec<(Arc<Step>, drv::OutputNameChain)>,
    ) {
        let output = if late.iter().any(|(_, relation)| !relation.0.is_empty()) {
            self.get_build_output_cached(drv_path)
                .await
                .inspect_err(|e| {
                    tracing::error!("Could not read outputs of {drv_path} for dynamic rdeps: {e}");
                })
                .ok()
        } else {
            None
        };
        for (dependent_step, mut relation) in late {
            if let Some(output_name) = relation.pop()
                && let Some(output) = &output
            {
                self.attach_dynamic_rdep(
                    step,
                    drv_path,
                    output,
                    &[],
                    &dependent_step,
                    &output_name,
                    relation,
                )
                .await;
            }
            // As `make_rdeps_runnable` would have, had it seen this rdep.
            dependent_step.make_runnable_if_ready();
        }
        self.trigger_dispatch();
    }

    /// Give `dependent_step` a step for the derivation that `step`'s
    /// `output_name` output (in `output`) turned out to be, which it then
    /// depends on through the rest of `relation`.
    #[allow(clippy::too_many_arguments)]
    async fn attach_dynamic_rdep(
        self: &Arc<Self>,
        step: &Arc<Step>,
        drv_path: &StorePath,
        output: &BuildOutput,
        direct: &[Arc<Build>],
        dependent_step: &Arc<Step>,
        output_name: &OutputName,
        relation: drv::OutputNameChain,
    ) {
        let Some(resolved_drv) = output.outputs.get(output_name).cloned() else {
            tracing::error!(
                "{}",
                ResolutionError::DynRdepOutputMissing {
                    output: output_name.to_string(),
                    drv: drv_path.clone(),
                }
            );
            return;
        };

        // Find a build associated with this step. For intermediate steps
        // (not top-level), `direct` is empty, so we walk the dependency
        // chain via `get_dependents` to find the owning build.
        let build = if let Some(b) = direct.first() {
            b.clone()
        } else {
            let mut dependents = HashSet::new();
            let mut visited_steps = HashSet::new();
            step.get_dependents(&mut dependents, &mut visited_steps);
            let Some(b) = dependents.into_iter().next() else {
                tracing::warn!("Finished step does not have associated build");
                return;
            };
            b
        };

        // Create the actual step for the new derivation.
        // finished_drvs is not necessary as it is only a memoization table to reduce
        // checks if a dependency is finished from the database.
        // new_steps is not necessary either as
        let new_runnable: Arc<parking_lot::RwLock<HashSet<Arc<Step>>>> = Arc::default();
        let new_step = match self
            .create_step(
                build.clone(),
                resolved_drv.clone(),
                None,
                Some((dependent_step.clone(), relation)),
                Arc::default(),
                new_runnable.clone(),
                InjectCtx::oneshot(self.read_pool.clone()),
            )
            .await
        {
            CreateStepResult::None => return,
            CreateStepResult::Valid(step) => step,
            CreateStepResult::PreviousFailure(step) => {
                if let Err(e) = self.handle_previous_failure(build.clone(), step).await {
                    tracing::error!("Failed to handle previous failure: {e}");
                }
                // TODO: figure out what to do here
                return;
            }
        };

        for r in new_runnable.read().iter() {
            r.make_runnable();
        }

        // create_step already added the rdep; add the forward dep
        // unless the new step finished in the meantime (then its
        // make_rdeps_runnable already woke the dependent and the dep
        // would linger in deps forever).
        dependent_step.add_dep_if_unfinished(new_step);
    }

    #[tracing::instrument(skip(self), fields(%machine_id, %drv_path), err)]
    pub async fn fail_step(
        &self,
        machine_id: uuid::Uuid,
        drv_path: &StorePath,
        state: BuildResultState,
        timings: BuildTimings,
        error_msg: Option<String>,
    ) -> Result<(), StateError> {
        tracing::info!("removing job from running in system queue: drv_path={drv_path}");
        // Peek (not remove) so the step cannot be re-dispatched mid-fail; the
        // guard reconciles the row if an early return precedes disarm.
        let (mut guard, item, mut job) = self
            .claim_owned_step(machine_id, drv_path, BuildStatus::Failed)
            .await?;

        job.result.step_status = BuildStatus::Failed;
        // this can override step_status to something more specific
        job.result.update_with_result_state(state);
        if let Some(error_msg) = error_msg {
            job.result.error_msg = Some(error_msg);
        }
        job.result.set_stop_time_now();
        job.result.set_overhead(timings.get_overhead())?;

        let total_step_time = job.result.get_total_step_time_ms();
        item.machine
            .stats
            .track_build_failure(timings, total_step_time);
        self.metrics.track_build_failure(
            timings,
            total_step_time,
            item.step_info.step.get_system().as_deref(),
        );

        let (max_retries, retry_interval, retry_backoff) = self.config.get_retry();

        if job.result.can_retry {
            let step = &item.step_info.step;
            step.atomic_state.tries.fetch_add(1, Ordering::Relaxed);
            let tries = step.atomic_state.tries.load(Ordering::Relaxed);
            if tries < max_retries {
                self.metrics.nr_retries.inc();
                #[allow(clippy::cast_possible_truncation, clippy::cast_precision_loss)]
                let delta = (retry_interval * retry_backoff.powf((tries - 1) as f32)) as i64;
                tracing::info!("will retry '{drv_path}' after {delta}s");
                step.set_after(jiff::Timestamp::now() + jiff::SignedDuration::from_secs(delta));
                if i64::from(tries) > self.metrics.max_nr_retries.get() {
                    self.metrics.max_nr_retries.set(i64::from(tries));
                }

                // Finalize the row while still owned; set_after above makes the
                // dispatch loop skip it until the backoff elapses.
                finish_build_step(
                    &self.db,
                    self.connector.store_dir(),
                    job.build_id,
                    job.step_nr,
                    &job.result,
                    Some(&item.machine.hostname),
                    None,
                )
                .await?;
                step.set_finished(false);
                item.machine.remove_job(drv_path);
                self.queues.remove_job_from_scheduled(drv_path).await;
                guard.disarm();
                self.trigger_dispatch();
                return Ok(());
            }
        }

        // Permanent failure: release ownership, then fail the job and its
        // dependents. inner_fail_job finalizes the row, so disarm only once it
        // succeeds; otherwise the guard reconciles the still-busy row.
        item.step_info.step.set_finished(false);
        item.machine.remove_job(drv_path);
        self.queues.remove_job_from_scheduled(drv_path).await;
        self.queues.remove_job(&item.step_info).await;

        let step = item.step_info.step.clone();
        self.schedule_step_upload(&job, &step, Vec::new()).await;
        let result = self
            .inner_fail_job(drv_path, Some(item.machine), job, step)
            .await;
        if result.is_ok() {
            guard.disarm();
        }
        result
    }
}

/// Errors from looking up machines/jobs by UUID.
#[derive(Debug, Clone, Copy, thiserror::Error)]
pub enum MachineLookupError {
    #[error("machine with machine_id not found")]
    MachineNotFound,

    #[error("job with build_id not found")]
    JobNotFound,
}

impl State {
    #[tracing::instrument(skip(self, output), fields(%machine_id, build_id=%build_id), err)]
    pub async fn succeed_step_by_uuid(
        self: &Arc<Self>,
        build_id: uuid::Uuid,
        machine_id: uuid::Uuid,
        output: BuildOutput,
    ) -> Result<(), StateError> {
        let machine = self
            .machines
            .get_machine_by_id(machine_id)
            .ok_or(StateError::from(MachineLookupError::MachineNotFound))?;
        let drv_path = machine
            .get_job_drv_for_build_id(build_id)
            .ok_or(StateError::from(MachineLookupError::JobNotFound))?;

        self.succeed_step(machine_id, &drv_path, output).await
    }

    #[tracing::instrument(skip(self), fields(%machine_id, build_id=%build_id), err)]
    pub async fn fail_step_by_uuid(
        &self,
        build_id: uuid::Uuid,
        machine_id: uuid::Uuid,
        state: BuildResultState,
        timings: BuildTimings,
        error_msg: Option<String>,
    ) -> Result<(), StateError> {
        let machine = self
            .machines
            .get_machine_by_id(machine_id)
            .ok_or(StateError::from(MachineLookupError::MachineNotFound))?;
        let drv_path = machine
            .get_job_drv_for_build_id(build_id)
            .ok_or(StateError::from(MachineLookupError::JobNotFound))?;

        self.fail_step(machine_id, &drv_path, state, timings, error_msg)
            .await
    }

    #[allow(clippy::too_many_lines)]
    #[tracing::instrument(skip(self, machine, job, step), fields(%drv_path), err)]
    async fn inner_fail_job(
        &self,
        drv_path: &StorePath,
        machine: Option<Arc<Machine>>,
        mut job: machine::Job,
        step: Arc<Step>,
    ) -> Result<(), StateError> {
        if !job.result.has_stop_time() {
            job.result.set_stop_time_now();
        }

        if job.step_nr != 0 {
            finish_build_step(
                &self.db,
                self.connector.store_dir(),
                job.build_id,
                job.step_nr,
                &job.result,
                machine.as_ref().map(|m| m.hostname.as_str()),
                None,
            )
            .await?;
        }

        let mut dependent_ids = Vec::new();
        let mut step_finished = false;
        loop {
            let mut indirect: Vec<_> = self.get_all_indirect_builds(&step).into_iter().collect();
            indirect.sort_by_key(|b| b.id);
            if indirect.is_empty() && step_finished {
                break;
            }

            // Create failed build steps for every build that depends on this, except when this
            // step is cached and is the top-level of that build (since then it's redundant with
            // the build's isCachedBuild field).
            let marked_failed = crate::utils::with_serialization_retry("fail_step", || async {
                let mut marked_failed = 0usize;
                let mut db = self.db.get().await?;
                let mut tx = db.begin_transaction().await?;
                for b in &indirect {
                    if (job.result.step_status == BuildStatus::CachedFailure
                        && &b.drv_path == step.get_drv_path())
                        || ((job.result.step_status != BuildStatus::CachedFailure
                            && job.result.step_status != BuildStatus::Unsupported)
                            && job.build_id == b.id)
                        || b.get_finished_in_db()
                    {
                        continue;
                    }

                    tx.create_build_step(
                        self.connector.store_dir(),
                        None,
                        b.id,
                        step.get_drv_path(),
                        step.get_system().as_deref(),
                        machine.as_deref().map_or("", |m| &m.hostname),
                        job.result.step_status,
                        job.result.error_msg.as_deref(),
                        if job.build_id == b.id {
                            None
                        } else {
                            Some(job.build_id)
                        },
                        step.get_output_paths().unwrap_or_default(),
                    )
                    .await?;
                }

                // Mark all builds that depend on this derivation as failed.
                for b in &indirect {
                    if b.get_finished_in_db() {
                        continue;
                    }

                    tracing::info!("marking build {} as failed", b.id);
                    let start_time = job.result.get_start_time_as_i64();
                    let stop_time = job.result.get_stop_time_as_i64();
                    tx.update_build_after_failure(
                        b.id,
                        if &b.drv_path != step.get_drv_path()
                            && job.result.step_status == BuildStatus::Failed
                        {
                            BuildStatus::DepFailed
                        } else {
                            job.result.step_status
                        },
                        start_time,
                        stop_time,
                        job.result.step_status == BuildStatus::CachedFailure,
                    )
                    .await?;
                    marked_failed += 1;
                }

                // Remember failed paths in the database so that they won't be built again.
                if job.result.step_status != BuildStatus::CachedFailure && job.result.can_cache {
                    for (_, path) in step.get_output_paths().unwrap_or_default() {
                        if let Some(path) = path {
                            tx.insert_failed_paths(self.connector.store_dir(), &path)
                                .await?;
                        }
                    }
                }

                tx.commit().await?;
                Ok(marked_failed)
            })
            .await?;
            for _ in 0..marked_failed {
                self.metrics.nr_builds_done.inc();
            }

            step_finished = true;

            // Remove the indirect dependencies from 'builds'. This will cause them to be
            // destroyed.
            for b in indirect {
                b.set_finished_in_db(true);
                self.builds.remove_by_id(b.id);
                dependent_ids.push(b.id);
            }
        }
        {
            let mut db = self.db.get().await?;
            let mut tx = db.begin_transaction().await?;
            tx.notify_build_finished(job.build_id, &dependent_ids)
                .await?;
            tx.commit().await?;
        }

        // trigger dispatch, as we now have a free mashine again
        self.trigger_dispatch();

        Ok(())
    }

    #[tracing::instrument(skip(self, step))]
    fn get_all_indirect_builds(&self, step: &Arc<Step>) -> HashSet<Arc<Build>> {
        let mut indirect = HashSet::new();
        let mut steps = HashSet::new();
        step.get_dependents(&mut indirect, &mut steps);

        // If there are no builds left, delete all referring
        // steps from ‘steps’. As for the success case, we can
        // be certain no new referrers can be added.
        if indirect.is_empty() {
            for s in steps {
                let drv = s.get_drv_path();
                tracing::debug!("finishing build step '{drv}'");
                self.steps.remove(drv);
            }
        }

        indirect
    }

    #[tracing::instrument(skip(self, build, step), err)]
    async fn handle_previous_failure(
        &self,
        build: Arc<Build>,
        step: Arc<Step>,
    ) -> Result<(), StateError> {
        // Some step previously failed, so mark the build as failed right away.
        tracing::warn!(
            "marking build {} as cached failure due to '{}'",
            build.id,
            step.get_drv_path()
        );
        if build.get_finished_in_db() {
            return Ok(());
        }

        // if !build.finished_in_db
        crate::utils::with_serialization_retry("handle_previous_failure", || async {
            let mut conn = self.db.get().await?;
            let mut tx = conn.begin_transaction().await?;

            // Find the previous build step record, first by derivation path, then by output
            // path.
            let mut propagated_from = tx
                .get_last_build_step_id(self.connector.store_dir(), step.get_drv_path())
                .await?
                .unwrap_or_default();

            if propagated_from == 0 {
                // we can access step.drv here because the value is always set if
                // PreviousFailure is returned, so this should never yield None

                let outputs = step.get_output_paths().unwrap_or_default();
                for (name, path) in &outputs {
                    let res = if let Some(path) = path {
                        tx.get_last_build_step_id_for_output_path(self.connector.store_dir(), path)
                            .await
                    } else {
                        tx.get_last_build_step_id_for_output_with_drv(
                            self.connector.store_dir(),
                            step.get_drv_path(),
                            name.as_ref(),
                        )
                        .await
                    };
                    if let Ok(Some(res)) = res {
                        propagated_from = res;
                        break;
                    }
                }
            }

            tx.create_build_step(
                self.connector.store_dir(),
                None,
                build.id,
                step.get_drv_path(),
                step.get_system().as_deref(),
                "",
                BuildStatus::CachedFailure,
                None,
                Some(propagated_from),
                step.get_output_paths().unwrap_or_default(),
            )
            .await?;
            tx.update_build_after_previous_failure(
                build.id,
                if step.get_drv_path() == &build.drv_path {
                    BuildStatus::Failed
                } else {
                    BuildStatus::DepFailed
                },
            )
            .await?;

            let _ = tx.notify_build_finished(build.id, &[]).await;
            Ok(tx.commit().await?)
        })
        .await?;

        build.set_finished_in_db(true);
        self.metrics.nr_builds_done.inc();
        Ok(())
    }

    /// Mark a build whose derivation is no longer in the store as aborted.
    async fn abort_gced_build(&self, build: &Arc<Build>) {
        tracing::error!(
            "aborting GC'ed build id={} path={}",
            build.id,
            self.connector.store_dir().display(&build.drv_path)
        );
        if !build.get_finished_in_db() {
            match self.db.get().await {
                Ok(mut conn) => {
                    if let Err(e) = conn.abort_build(build.id).await {
                        tracing::error!("Failed to abort the build={} e={}", build.id, e);
                    }
                }
                Err(e) => tracing::error!(
                    "Failed to get a database connection to abort the build={} e={}",
                    build.id,
                    e
                ),
            }
        }
        build.set_finished_in_db(true);
        self.metrics.nr_builds_done.inc();
    }

    /// Inject the builds whose top-level derivation is a step just created, so
    /// their own steps and dependencies get wired into the graph.
    async fn inject_dependency_builds(
        self: &Arc<Self>,
        new_steps: &Arc<parking_lot::RwLock<HashSet<Arc<Step>>>>,
        nr_added: &Arc<AtomicI64>,
        new_runnable: &Arc<parking_lot::RwLock<HashSet<Arc<Step>>>>,
        ctx: &Arc<InjectCtx>,
    ) -> Result<(), StateError> {
        use futures::stream::StreamExt as _;

        let builds = {
            let new_steps = new_steps.read();
            new_steps
                .iter()
                .filter_map(|r| Some(ctx.new_builds_by_path.get(r.get_drv_path())?.clone()))
                .flatten()
                .collect::<Vec<_>>()
        };
        let mut stream = futures::StreamExt::map(tokio_stream::iter(builds), |b| {
            let nr_added = nr_added.clone();
            let new_runnable = new_runnable.clone();
            let ctx = ctx.clone();
            async move {
                let Some(j) = ctx.new_builds_by_id.read().get(&b).cloned() else {
                    return Ok(());
                };
                Box::pin(self.create_build(j, nr_added, new_runnable, ctx)).await
            }
        })
        .buffered(10);
        while let Some(result) = tokio_stream::StreamExt::next(&mut stream).await {
            result?;
        }
        Ok(())
    }

    #[tracing::instrument(skip(self, build, nr_added, new_runnable, ctx), fields(build_id=build.id))]
    async fn create_build(
        self: &Arc<Self>,
        build: Arc<Build>,
        nr_added: Arc<AtomicI64>,
        new_runnable: Arc<parking_lot::RwLock<HashSet<Arc<Step>>>>,
        ctx: Arc<InjectCtx>,
    ) -> Result<(), StateError> {
        self.metrics.queue_build_loads.inc();
        tracing::debug!("loading build {} ({})", build.id, build.full_job_name());
        nr_added.fetch_add(1, Ordering::Relaxed);
        ctx.new_builds_by_id.write().remove(&build.id);

        if !ctx
            .pool
            .acquire()
            .await?
            .is_valid_path(&build.drv_path)
            .await?
        {
            self.abort_gced_build(&build).await;
            return Ok(());
        }

        // Create steps for this derivation and its dependencies.
        let new_steps = Arc::new(parking_lot::RwLock::new(HashSet::<Arc<Step>>::new()));
        let step = match self
            .create_step(
                build.clone(),
                build.drv_path.clone(),
                Some(build.clone()),
                None,
                new_steps.clone(),
                new_runnable.clone(),
                ctx.clone(),
            )
            .await
        {
            CreateStepResult::None => None,
            CreateStepResult::Valid(dep) => Some(dep),
            CreateStepResult::PreviousFailure(step) => {
                if let Err(e) = self.handle_previous_failure(build, step).await {
                    tracing::error!("Failed to handle previous failure: {e}");
                }
                return Ok(());
            }
        };

        self.inject_dependency_builds(&new_steps, &nr_added, &new_runnable, &ctx)
            .await?;

        if let Some(step) = step {
            if !build.get_finished_in_db() {
                self.builds.insert_new_build(build.clone());
            }

            build.set_toplevel_step(step.clone());
            build.propagate_priorities();

            tracing::debug!(
                "added build {} (top-level step {}, {} new steps)",
                build.id,
                step.get_drv_path(),
                new_steps.read().len()
            );
        } else {
            // If we didn't get a step, it means the step's outputs are
            // all valid. So we mark this as a finished, cached build.
            if let Err(e) = self.handle_cached_build(build).await {
                tracing::error!("failed to handle cached build: {e}");
            }
        }
        Ok(())
    }

    /// Runs `create_step` in its own task. Dropping the returned handle aborts
    /// the task. Boxing the future as `Send` here breaks the auto-trait
    /// inference cycle that the recursive async fn would otherwise hit.
    #[allow(clippy::too_many_arguments)]
    fn spawn_create_step(
        self: Arc<Self>,
        build: Arc<Build>,
        drv_path: StorePath,
        referring_build: Option<Arc<Build>>,
        referring_step: Option<(Arc<Step>, drv::OutputNameChain)>,
        new_steps: Arc<parking_lot::RwLock<HashSet<Arc<Step>>>>,
        new_runnable: Arc<parking_lot::RwLock<HashSet<Arc<Step>>>>,
        ctx: Arc<InjectCtx>,
    ) -> tokio_util::task::AbortOnDropHandle<CreateStepResult> {
        let fut: futures::future::BoxFuture<'static, _> = Box::pin(async move {
            self.create_step(
                build,
                drv_path,
                referring_build,
                referring_step,
                new_steps,
                new_runnable,
                ctx,
            )
            .await
        });
        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(fut.in_current_span()))
    }

    /// Create the step `step` waits on for its input `input_path`, reached
    /// through the dynamic outputs `relation` names.
    ///
    /// For a dynamic input the step needs not `input_path`'s outputs but the
    /// derivation they name. Normally `input_path` is still to be built, and
    /// `finish_step_rdeps` creates that derivation's step once it is. If
    /// `input_path` has already been built, though, nothing would ever do so:
    /// its step is finished and the dependent would get no dep at all, become
    /// runnable, and fail to resolve its inputs. So follow the recorded
    /// outputs here, one level per iteration, until reaching a step that is
    /// still to be built or the end of the chain.
    #[allow(clippy::too_many_arguments)]
    async fn create_input_step(
        self: Arc<Self>,
        build: Arc<Build>,
        mut input_path: StorePath,
        mut relation: drv::OutputNameChain,
        step: Arc<Step>,
        new_steps: Arc<parking_lot::RwLock<HashSet<Arc<Step>>>>,
        new_runnable: Arc<parking_lot::RwLock<HashSet<Arc<Step>>>>,
        ctx: Arc<InjectCtx>,
    ) -> CreateStepResult {
        loop {
            // Each input gets its own task. Awaiting the recursion inline
            // nests poll frames for every graph level on one worker's stack,
            // which overflowed on deep graphs (#1907).
            let result = self
                .clone()
                .spawn_create_step(
                    build.clone(),
                    input_path.clone(),
                    None,
                    Some((step.clone(), relation.clone())),
                    new_steps.clone(),
                    new_runnable.clone(),
                    ctx.clone(),
                )
                .await
                .unwrap_or_else(|e| std::panic::resume_unwind(e.into_panic()));
            let CreateStepResult::None = result else {
                return result;
            };
            let Some(output_name) = relation.pop() else {
                return result;
            };
            let next = match self.query_known_drv_outputs(&input_path).await {
                Ok(outputs) => outputs.get(&output_name).cloned(),
                Err(e) => {
                    tracing::warn!("Could not query outputs of {input_path}: {e}");
                    None
                }
            };
            let Some(next) = next else {
                tracing::error!(
                    "{input_path} is built, but no output {output_name} is recorded for it; \
                     {} will not wait for the derivation it names",
                    step.get_drv_path(),
                );
                return CreateStepResult::None;
            };
            tracing::debug!(
                "dynamic input {input_path}^{output_name} of {} is already built: {next}",
                step.get_drv_path(),
            );
            input_path = next;
        }
    }

    #[allow(clippy::too_many_lines, clippy::too_many_arguments)]
    #[tracing::instrument(skip(
        self,
        build,
        referring_build,
        referring_step,
        new_steps,
        new_runnable,
        ctx
    ), fields(build_id=build.id, %drv_path))]
    async fn create_step(
        self: &Arc<Self>,
        build: Arc<Build>,
        drv_path: StorePath,
        referring_build: Option<Arc<Build>>,
        referring_step: Option<(Arc<Step>, drv::OutputNameChain)>,
        new_steps: Arc<parking_lot::RwLock<HashSet<Arc<Step>>>>,
        new_runnable: Arc<parking_lot::RwLock<HashSet<Arc<Step>>>>,
        ctx: Arc<InjectCtx>,
    ) -> CreateStepResult {
        use futures::stream::StreamExt as _;

        {
            let finished_drvs = ctx.finished_drvs.read();
            if finished_drvs.contains(&drv_path) {
                return CreateStepResult::None;
            }
        }

        let (step, is_new) = self.steps.create(
            &drv_path,
            referring_build.as_ref(),
            referring_step
                .as_ref()
                .map(|(step, relation)| (step, relation.clone())),
        );
        if !is_new {
            return self.recheck_existing_step(step, &drv_path, &ctx).await;
        }
        self.metrics.queue_steps_created.inc();
        tracing::debug!("considering derivation '{drv_path}'");

        let Some(facts) = self.prefetch_step_facts(&build, &drv_path, &ctx.pool).await else {
            return CreateStepResult::None;
        };
        let StepFacts {
            drv,
            availability,
            previous_failure,
        } = facts;
        let input_drvs = drv::input_drvs(&drv);
        step.set_drv(&drv, self.connector.store_dir());

        // Recurse into the input derivations only when the step actually has
        // to be built; finished and previously-failed steps never get
        // forward deps.
        let mut deps = Vec::new();
        if !previous_failure && matches!(availability, OutputAvailability::Incomplete) {
            tracing::debug!("creating build step '{drv_path}");

            let mut stream = futures::StreamExt::map(
                tokio_stream::iter(input_drvs),
                |(input_path, relation)| {
                    self.clone().create_input_step(
                        build.clone(),
                        input_path,
                        relation,
                        step.clone(),
                        new_steps.clone(),
                        new_runnable.clone(),
                        ctx.clone(),
                    )
                },
            )
            .buffered(25);
            while let Some(result) = tokio_stream::StreamExt::next(&mut stream).await {
                match result {
                    CreateStepResult::None => (),
                    CreateStepResult::Valid(dep) => deps.push(dep),
                    CreateStepResult::PreviousFailure(step) => {
                        return CreateStepResult::PreviousFailure(step);
                    }
                }
            }
        }

        let outcome = {
            let mut new_runnable = new_runnable.write();
            attach_step(
                &step,
                availability,
                previous_failure,
                deps,
                &mut new_runnable,
            )
        };
        match outcome {
            AttachOutcome::PreviousFailure => CreateStepResult::PreviousFailure(step),
            AttachOutcome::Finished => {
                tracing::debug!(
                    "create_step: {drv_path} already finished (outputs in store), skipping"
                );
                if let Some(fod_checker) = &self.fod_checker {
                    fod_checker.to_traverse(&drv_path);
                }
                ctx.finished_drvs.write().insert(drv_path.clone());
                CreateStepResult::None
            }
            AttachOutcome::PendingCopy(paths) => {
                tracing::info!(
                    "create_step: {drv_path} outputs in overflow store, awaiting copy to default store"
                );
                step.try_mark_upload_scheduled();
                let build_trace_entry_keys = step
                    .get_output_paths()
                    .unwrap_or_default()
                    .into_keys()
                    .map(|output_name| {
                        let id = DrvOutput {
                            drv_path: drv_path.clone(),
                            output_name,
                        };
                        binary_cache::build_trace_entry_key(&id)
                    })
                    .collect();
                self.metrics.nr_overflow_copies_queued.inc();
                self.uploader
                    .schedule_copy(
                        paths,
                        format!("log/{drv_path}"),
                        build_trace_entry_keys,
                        Some(drv_path.clone()),
                    )
                    .await;
                new_steps.write().insert(step.clone());
                CreateStepResult::Valid(step)
            }
            AttachOutcome::PendingUpload(paths) => {
                tracing::info!(
                    "create_step: {drv_path} outputs valid locally, awaiting upload to remote store"
                );
                step.try_mark_upload_scheduled();
                let log_file = self.construct_log_file_path(&drv_path).await;
                self.uploader
                    .schedule_upload(
                        paths,
                        format!("log/{drv_path}"),
                        log_file,
                        self.step_wants_overflow(&step),
                        Some(drv_path.clone()),
                    )
                    .await;
                new_steps.write().insert(step.clone());
                CreateStepResult::Valid(step)
            }
            AttachOutcome::Attached => {
                new_steps.write().insert(step.clone());
                CreateStepResult::Valid(step)
            }
        }
    }

    /// Re-check a step that already exists in the graph. Its outputs may
    /// have appeared in the store since the step was created, for example
    /// because a concurrent step built them, a substituter provided them, or
    /// someone uploaded them. Without this check, a build whose outputs are
    /// now cached stays queued forever, because the DB says finished=0 and
    /// nothing dispatches its step.
    ///
    /// Builds that go through gRPC do not need this, because the builder
    /// pushes results to the queue runner and there is no polling race. The
    /// likely source is IFD in the evaluator, which builds on the host and
    /// races with the queue runner. Build outputs should not otherwise
    /// appear in the host store unexpectedly.
    ///
    /// TODO: remove this hack once Hydra distributes IFD builds.
    async fn recheck_existing_step(
        &self,
        step: Arc<Step>,
        drv_path: &StorePath,
        ctx: &InjectCtx,
    ) -> CreateStepResult {
        if step.get_finished() {
            return CreateStepResult::None;
        }
        let Some(output_paths) = step.get_output_paths() else {
            return CreateStepResult::Valid(step);
        };
        // The step counts as finished only if every output path is known and
        // valid in the store. CA floating outputs have no path until built.
        if !output_paths.values().all(Option::is_some) {
            return CreateStepResult::Valid(step);
        }
        let Ok(mut conn) = ctx.pool.acquire().await else {
            return CreateStepResult::Valid(step);
        };
        for path in output_paths.values().flatten() {
            if !conn.is_valid_path(path).await.unwrap_or(false) {
                return CreateStepResult::Valid(step);
            }
        }
        drop(conn);
        self.revalidate_locally_valid_step(step, drv_path, &ctx.finished_drvs)
            .await
    }

    /// The queue monitor does not re-inject builds already in memory. It
    /// only re-checks their top-level step for outputs that appeared in the
    /// store since the last pass (see [`State::recheck_existing_step`]).
    async fn recheck_known_builds(&self, builds: Vec<Arc<Build>>) {
        use futures::stream::StreamExt as _;

        // Builds of the same derivation share a toplevel step; check it once.
        let steps: HashSet<step::ByPtr> = builds
            .iter()
            .filter_map(|b| b.toplevel.load_full())
            .map(step::ByPtr)
            .collect();
        let ctx = InjectCtx::oneshot(self.read_pool.clone());
        let ctx = &*ctx;
        futures::stream::iter(steps)
            .for_each_concurrent(
                MAX_CONCURRENT_BUILD_INJECTION,
                move |step::ByPtr(step)| async move {
                    let drv_path = step.get_drv_path().clone();
                    if let CreateStepResult::None = self
                        .recheck_existing_step(step.clone(), &drv_path, ctx)
                        .await
                    {
                        self.finish_direct_builds(&step).await;
                    }
                },
            )
            .await;
    }

    /// A pre-existing step whose outputs turned out to be all valid in the
    /// local store. Decide whether it counts as finished, applying the same
    /// upload gating as [`State::prefetch_step_facts`]: with presigned
    /// uploads builders fetch inputs from the remote binary cache, so the
    /// step only finishes once its outputs were uploaded there.
    async fn revalidate_locally_valid_step(
        &self,
        step: Arc<Step>,
        drv_path: &StorePath,
        finished_drvs: &parking_lot::RwLock<HashSet<StorePath>>,
    ) -> CreateStepResult {
        let output_paths = step.get_output_paths().unwrap_or_default();
        if let Some(missing) = self.query_missing_remote_outputs(output_paths).await
            && !missing.is_empty()
        {
            let paths: Vec<StorePath> = missing.values().filter_map(Clone::clone).collect();
            let gated = self.config.use_presigned_uploads();
            if step.try_mark_upload_scheduled() {
                let log_file = self.construct_log_file_path(drv_path).await;
                self.uploader
                    .schedule_upload(
                        paths,
                        format!("log/{drv_path}"),
                        log_file,
                        self.step_wants_overflow(&step),
                        gated.then(|| drv_path.clone()),
                    )
                    .await;
            }
            if gated {
                // Builders fetch inputs from the remote cache; the step
                // stays unfinished until the upload completion event.
                return CreateStepResult::Valid(step);
            }
            // Builders import inputs from the queue runner's local
            // Local validity is enough; the upload only fills the cache.
        }
        finished_drvs.write().insert(drv_path.clone());
        complete_step(&step);
        CreateStepResult::None
    }

    /// IO phase of step creation: read the derivation, check local/remote
    /// output validity, try substitutes and look up cached failures. Must
    /// not mutate the step graph; that happens in [`attach_step`].
    #[allow(clippy::too_many_lines)]
    #[tracing::instrument(skip(self, build, pool), fields(build_id = build.id, %drv_path))]
    async fn prefetch_step_facts(
        &self,
        build: &Arc<Build>,
        drv_path: &StorePath,
        pool: &Arc<daemon_client_utils::DaemonConnPool>,
    ) -> Option<StepFacts> {
        // Bound ingestion DB load. Released before create_step recurses, so it
        // cannot deadlock. acquire() only fails on a closed semaphore.
        let _permit = self.ingest_prefetch_sem.acquire().await.ok()?;

        let Some(drv) = self.read_derivation(drv_path).await.ok() else {
            tracing::warn!("create_step: could not query derivation {drv_path}, skipping");
            return None;
        };
        if let Some(fod_checker) = &self.fod_checker {
            fod_checker.add_ca_drv_parsed(drv_path, &drv);
        }

        self.observe_input_drvs(&drv);

        let use_substitutes = self.config.get_use_substitutes();
        let known_outputs = self
            .query_known_drv_outputs(drv_path)
            .await
            .unwrap_or_else(|e| {
                tracing::warn!("Could not query known outputs, continuing: {e}");
                BTreeMap::new()
            });
        // A CA floating output has no path until built; recorded build steps are the only way to find it.
        let output_paths: BTreeMap<OutputName, Option<StorePath>> = drv
            .outputs
            .iter()
            .map(|(name, output)| {
                let path = output
                    .path(self.connector.store_dir(), &drv.name, name)
                    .ok()
                    .flatten()
                    .or_else(|| known_outputs.get(name).cloned());
                (name.clone(), path)
            })
            .collect();
        let missing_local_outputs = self
            .missing_local_outputs(build, drv_path, &output_paths, &known_outputs, pool)
            .await;

        // Handle paths that aren't in the remote store (for pushing).
        let mut pending_upload: Option<Vec<StorePath>> = None;
        let mut pending_copy: Option<Vec<StorePath>> = None;
        let missing_outputs = match self
            .query_missing_remote_outputs(output_paths.clone())
            .await
        {
            Some(mut missing) => {
                if !missing.is_empty()
                    && !missing_local_outputs.is_empty()
                    && let Some(present) = self.outputs_present_in_overflow(&missing).await
                {
                    // Only the overflow store has the outputs.
                    // Overflow jobsets use them as is.
                    // Anything else waits for a copy to the default store instead of rebuilding.
                    let overflow_jobsets = self
                        .config
                        .get_overflow_store()
                        .map(|o| o.jobsets)
                        .unwrap_or_default();
                    if !overflow_jobsets.contains(&build.jobset.full_name()) {
                        pending_copy = Some(present);
                    }
                    missing.clear();
                } else if uploads_local_outputs(
                    !missing.is_empty(),
                    !missing_local_outputs.is_empty(),
                    self.config.upload_local_outputs(),
                ) {
                    // We have all paths locally, so we can just upload them to the remote store.
                    let missing_paths: Vec<StorePath> =
                        missing.values().filter_map(Clone::clone).collect();
                    if self.config.use_presigned_uploads() {
                        // Builders fetch their inputs from the remote cache, so
                        // the step must not count as finished before the upload
                        // completed. The caller schedules the upload when
                        // attaching the step.
                        pending_upload = Some(missing_paths);
                    } else {
                        // Builders import inputs from the queue runner's local
                        // Local validity is enough; the upload only fills
                        // the cache.
                        let use_overflow = self
                            .config
                            .get_overflow_store()
                            .is_some_and(|o| o.jobsets.contains(&build.jobset.full_name()));
                        let log_file = self.construct_log_file_path(drv_path).await;
                        self.uploader
                            .schedule_upload(
                                missing_paths,
                                format!("log/{drv_path}"),
                                log_file,
                                use_overflow,
                                None,
                            )
                            .await;
                    }
                    missing.clear();
                }
                missing
            }
            None => {
                // Without a remote store, just check the local store.
                // Reuse missing_local_outputs which already includes None
                // (CA floating) paths as missing.
                missing_local_outputs.clone()
            }
        };

        // Same lookup as `check_cached_failure`, but from the prefetched
        // output paths so the step graph is not touched in this phase.
        let previous_failure = match self.db.get().await {
            Ok(mut conn) => conn
                .check_if_paths_failed(
                    self.connector.store_dir(),
                    &output_paths.values().flatten().collect::<Vec<_>>(),
                )
                .await
                .unwrap_or_default(),
            Err(_) => false,
        };
        if previous_failure {
            return Some(StepFacts {
                drv,
                availability: OutputAvailability::Incomplete,
                previous_failure: true,
            });
        }

        tracing::debug!("missing outputs: {missing_outputs:?}");
        let finished = if !missing_outputs.is_empty() && use_substitutes {
            self.substitute_missing_outputs(build, drv_path, missing_outputs)
                .await
        } else {
            // CA floating outputs have None paths — they must be built.
            missing_outputs.is_empty()
        };

        let availability = if let Some(paths) = pending_copy {
            OutputAvailability::PendingCopy(paths)
        } else if let Some(paths) = pending_upload {
            OutputAvailability::PendingUpload(paths)
        } else if finished {
            OutputAvailability::Complete
        } else {
            OutputAvailability::Incomplete
        };
        Some(StepFacts {
            drv,
            availability,
            previous_failure: false,
        })
    }

    /// Record the number of input derivations of `drv`, labelled by platform.
    fn observe_input_drvs(&self, drv: &Derivation) {
        if let Ok(system_type) = std::str::from_utf8(&drv.platform) {
            #[allow(clippy::cast_precision_loss)]
            self.metrics.observe_build_input_drvs(
                harmonia_store_derivation::derivation::DerivationInputs::from(&drv.inputs)
                    .drvs
                    .len() as f64,
                system_type,
            );
        }
    }

    /// Outputs of `drv_path` that are not valid in the local store, keyed by
    /// output name. CA floating outputs (unknown path) always count as
    /// missing. As a side effect, outputs that are valid but unknown to the
    /// database get registered as local build steps.
    async fn missing_local_outputs(
        &self,
        build: &Arc<Build>,
        drv_path: &StorePath,
        output_paths: &BTreeMap<OutputName, Option<StorePath>>,
        known_outputs: &BTreeMap<OutputName, StorePath>,
        pool: &Arc<daemon_client_utils::DaemonConnPool>,
    ) -> BTreeMap<OutputName, Option<StorePath>> {
        let mut conn = pool.acquire().await.ok();
        let mut missing = BTreeMap::new();
        for (name, path) in output_paths {
            match path {
                Some(path) => {
                    let valid = match conn.as_mut() {
                        Some(conn) => conn.is_valid_path(path).await.unwrap_or(false),
                        None => false,
                    };
                    if !valid {
                        missing.insert(name.clone(), Some(path.clone()));
                    }
                }
                None => {
                    missing.insert(name.clone(), None);
                }
            }
        }

        // Register outputs that are valid locally but not yet in the database.
        let unregistered = output_paths
            .iter()
            .filter(|(name, path)| {
                path.is_some() && !missing.contains_key(name) && !known_outputs.contains_key(name)
            })
            .map(|(name, path)| (name.clone(), path.clone()))
            .collect::<BTreeMap<_, _>>();
        if !unregistered.is_empty()
            && let Err(e) = crate::utils::make_local_step(
                &self.db,
                self.connector.store_dir(),
                build.id,
                drv_path,
                &unregistered,
            )
            .await
        {
            tracing::warn!("Failed to mark outputs as already found, continuing: {e}");
        }
        missing
    }

    /// Try to fetch the still-missing outputs from the binary cache. Returns
    /// whether every missing output was substituted.
    async fn substitute_missing_outputs(
        &self,
        build: &Arc<Build>,
        drv_path: &StorePath,
        missing_outputs: BTreeMap<OutputName, Option<StorePath>>,
    ) -> bool {
        use futures::stream::StreamExt as _;

        let remote_store = self.first_s3_remote_store();
        let mut substituted = 0;
        let missing_outputs_len = missing_outputs.len();
        let mut stream = futures::StreamExt::map(tokio_stream::iter(missing_outputs), |o| {
            self.metrics.nr_substitutes_started.inc();
            crate::utils::substitute_output(
                self.db.clone(),
                &self.store,
                self.connector.clone(),
                o,
                build.id,
                drv_path,
                remote_store.as_ref(),
            )
        })
        .buffer_unordered(10);
        while let Some(v) = tokio_stream::StreamExt::next(&mut stream).await {
            match v {
                Ok(true) => {
                    self.metrics.nr_substitutes_succeeded.inc();
                    substituted += 1;
                }
                Ok(false) => {
                    self.metrics.nr_substitutes_failed.inc();
                }
                Err(e) => {
                    self.metrics.nr_substitutes_failed.inc();
                    tracing::warn!("Failed to substitute path: {e}");
                }
            }
        }
        substituted == missing_outputs_len
    }

    /// Lock guarding build step inserts for a build, sharded by build id.
    fn build_step_lock(&self, build_id: BuildID) -> &tokio::sync::Mutex<()> {
        let idx = usize::try_from(build_id.unsigned_abs()).unwrap_or_default();
        &self.build_step_locks[idx % BUILD_STEP_LOCK_SHARDS]
    }

    /// The first configured S3 remote store, if any. Several scheduling
    /// paths only need a single S3 store to decide whether outputs already
    /// live in the binary cache.
    // TODO: check all remote stores
    fn first_s3_remote_store(&self) -> Option<binary_cache::S3BinaryCacheClient> {
        let r = self.remote_stores.read();
        r.iter().find_map(|s| match s {
            RemoteStoreBackend::S3(s) => Some((**s).clone()),
            RemoteStoreBackend::NixCopy(_) => None,
        })
    }

    /// Upload the step's build log and `store_paths` to the S3 stores.
    async fn schedule_step_upload(
        &self,
        job: &machine::Job,
        step: &Step,
        store_paths: Vec<StorePath>,
    ) {
        let has_s3_stores = self
            .remote_stores
            .read()
            .iter()
            .any(|s| matches!(s, RemoteStoreBackend::S3(_)));
        if !has_s3_stores {
            return;
        }
        self.uploader
            .schedule_upload(
                store_paths,
                format!("log/{}", job.path),
                job.result.log_file.clone(),
                self.step_wants_overflow(step),
                None,
            )
            .await;
    }

    /// Whether this step's uploads go to the overflow store.
    pub fn step_wants_overflow(&self, step: &Step) -> bool {
        let jobsets = self
            .config
            .get_overflow_store()
            .map(|o| o.jobsets)
            .unwrap_or_default();
        !jobsets.is_empty() && step.wants_overflow(&jobsets)
    }

    /// All of `missing`'s paths if the overflow store has every one of them,
    /// `None` otherwise.
    async fn outputs_present_in_overflow(
        &self,
        missing: &BTreeMap<OutputName, Option<StorePath>>,
    ) -> Option<Vec<StorePath>> {
        let overflow = self.overflow_store.read().clone()?;
        if missing.values().any(Option::is_none) {
            return None;
        }
        let paths: Vec<StorePath> = missing.values().flatten().cloned().collect();
        let still_missing = overflow.query_missing_paths(paths.clone()).await;
        still_missing.is_empty().then_some(paths)
    }

    /// Returns the subset of `output_paths` missing from the binary cache, or
    /// `None` when no S3 store is configured.
    ///
    /// A narinfo lookup is issued for every output. We deliberately do not
    /// trust the database's record of previously succeeded build steps: the
    /// cache can garbage-collect a path that Hydra built earlier, and treating
    /// such a path as present dispatches dependents whose inputs are then
    /// unfetchable, failing them with a bare `DependencyFailed`.
    async fn query_missing_remote_outputs(
        &self,
        output_paths: BTreeMap<OutputName, Option<StorePath>>,
    ) -> Option<BTreeMap<OutputName, Option<StorePath>>> {
        let remote_store = self.first_s3_remote_store()?;
        Some(
            remote_store
                .query_missing_remote_outputs(output_paths)
                .await,
        )
    }

    #[tracing::instrument(skip(self))]
    async fn query_known_drv_outputs(
        &self,
        drv_path: &StorePath,
    ) -> Result<BTreeMap<OutputName, StorePath>, db::Error> {
        let mut db = self.db.get().await?;
        db.find_build_step_outputs(self.connector.store_dir(), drv_path)
            .await
    }

    #[tracing::instrument(skip(self, step), ret, level = "debug")]
    async fn check_cached_failure(&self, step: Arc<Step>) -> bool {
        let Some(drv_outputs) = step.get_output_paths() else {
            return false;
        };

        let Ok(mut conn) = self.db.get().await else {
            return false;
        };

        conn.check_if_paths_failed(
            self.connector.store_dir(),
            &drv_outputs.values().flatten().collect::<Vec<_>>(),
        )
        .await
        .unwrap_or_default()
    }

    #[tracing::instrument(skip(self, build), fields(build_id=build.id), err)]
    async fn handle_cached_build(&self, build: Arc<Build>) -> Result<(), StateError> {
        let res = self.get_build_output_cached(&build.drv_path).await?;
        self.mark_builds_cached(std::slice::from_ref(&build), &res)
            .await
    }

    /// Finish the direct builds of `step`, whose outputs are those of the
    /// already built `drv_path`, as cached successes and drop them from
    /// memory. Returns them with that output.
    async fn finish_direct_builds_cached(
        &self,
        step: &Step,
        drv_path: &StorePath,
    ) -> Result<(Vec<Arc<Build>>, BuildOutput), StateError> {
        let output = self.get_build_output_cached(drv_path).await?;
        let mut direct = step.get_direct_builds();
        // Lock build rows in id order so concurrent completions can't deadlock.
        direct.sort_by_key(|b| b.id);
        self.mark_builds_cached(&direct, &output).await?;
        for b in &direct {
            self.builds.remove_by_id(b.id);
        }
        Ok((direct, output))
    }

    /// Record `builds` as cached successes with `output`, in one transaction.
    async fn mark_builds_cached(
        &self,
        builds: &[Arc<Build>],
        output: &BuildOutput,
    ) -> Result<(), StateError> {
        for b in builds {
            tracing::info!("marking build {} as succeeded (cached)", b.id);
        }
        let now = jiff::Timestamp::now().as_second();
        crate::utils::with_serialization_retry("mark_builds_cached", || async {
            let mut db = self.db.get().await?;
            let mut tx = db.begin_transaction().await?;
            for b in builds {
                tx.mark_succeeded_build(
                    get_mark_build_sccuess_data(b, output),
                    true,
                    now,
                    now,
                    self.connector.store_dir(),
                )
                .await?;
                tx.notify_build_finished(b.id, &[]).await?;
            }
            Ok(tx.commit().await?)
        })
        .await?;
        for b in builds {
            self.metrics.nr_builds_done.inc();
            b.set_finished_in_db(true);
        }
        Ok(())
    }

    #[tracing::instrument(skip(self), err)]
    async fn get_build_output_cached(
        &self,
        drv_path: &StorePath,
    ) -> Result<BuildOutput, StateError> {
        let drv = self.read_derivation(drv_path).await?;

        let mut output_paths: BTreeMap<OutputName, Option<StorePath>> = drv
            .outputs
            .iter()
            .map(|(name, output)| {
                let path = output
                    .path(self.connector.store_dir(), &drv.name, name)
                    .ok()
                    .flatten();
                (name.clone(), path)
            })
            .collect();
        // A CA floating output has no path until built; recorded build steps
        // are the only way to find it.
        if output_paths.values().any(Option::is_none) {
            let known_outputs = self.query_known_drv_outputs(drv_path).await?;
            for (name, path) in &mut output_paths {
                if path.is_none() {
                    *path = known_outputs.get(name).cloned();
                }
            }
        }

        // Finishing a build as cached writes these paths to buildoutputs, so a
        // gap there would record NULL rather than fail loudly.
        if let Some(name) = output_paths
            .iter()
            .find_map(|(n, p)| p.is_none().then_some(n))
        {
            return Err(ResolutionError::MissingRecordedOutput {
                drv: drv_path.clone(),
                name: name.to_string(),
            }
            .into());
        }

        {
            let mut db = self.db.get().await?;
            for out_path in output_paths.values().flatten() {
                let Some(db_build_output) = db
                    .get_build_output_for_path(self.connector.store_dir(), out_path)
                    .await?
                else {
                    continue;
                };
                let build_id = db_build_output.id;
                let mut res = BuildOutput::from(db_build_output);

                res.products = db
                    .get_build_products_for_build_id(build_id, self.connector.store_dir())
                    .await?;
                res.metrics = db
                    .get_build_metrics_for_build_id(build_id)
                    .await?
                    .into_iter()
                    .collect();
                // The row carries the previous build's products and metrics but
                // not its outputs; those are exactly the paths that made it
                // cached, so record them for this build too.
                res.outputs = output_paths
                    .iter()
                    .filter_map(|(name, path)| path.clone().map(|p| (name.clone(), p)))
                    .collect();

                return Ok(res);
            }
        }

        // BuildOutput::new reads nix-support files from the local store. For a
        // cached build the outputs may only exist in the binary cache, so read
        // them by streaming each output's NAR from the cache instead of
        // substituting the full closure into the local store (which fills the
        // disk). Fall back to the local store only when no S3 cache is
        // configured.
        let build_output = if let Some(store) = self.first_s3_remote_store() {
            let overflow = self.overflow_store.read().clone();
            let from_default = Box::pin(cached_output::build_output_from_cache(
                &store,
                self.connector.store_dir(),
                &output_paths,
            ))
            .await;
            match (from_default, overflow) {
                (Ok(v), _) => v,
                (Err(e), None) => return Err(e.into()),
                // Outputs of overflow-only builds may exist only in the
                // overflow store.
                (Err(_), Some(overflow)) => {
                    Box::pin(cached_output::build_output_from_cache(
                        &overflow,
                        self.connector.store_dir(),
                        &output_paths,
                    ))
                    .await?
                }
            }
        } else {
            let default_store: std::path::PathBuf = self.connector.store_dir().to_string().into();
            let real_dir = self.real_store_dir.as_deref().unwrap_or(&default_store);
            BuildOutput::new(&self.store, &self.connector, real_dir, output_paths).await?
        };

        if let Ok(platform) = std::str::from_utf8(&drv.platform) {
            #[allow(clippy::cast_precision_loss)]
            self.metrics
                .observe_build_closure_size(build_output.closure_size as f64, platform);
        }

        Ok(build_output)
    }

    /// Create a persistent, GC-safe root for `store_path` via the daemon's
    /// addPermRoot: it pins the path with a temp root (synchronising with a
    /// running GC over the socket), writes the symlink atomically and
    /// registers it as an indirect root, all under the daemon's GC lock.
    async fn add_root(&self, store_path: &StorePath) -> Result<(), StateError> {
        let link_path = self.config.get_roots_dir().join(store_path.to_string());
        let gc_root = bytes::Bytes::copy_from_slice(link_path.as_os_str().as_bytes());
        self.connector
            .connect()
            .await?
            .add_perm_root(store_path, &gc_root)
            .await?;
        Ok(())
    }

    async fn abort_unsupported(&self) {
        let runnable = self.steps.clone_runnable();
        let now = jiff::Timestamp::now();

        let mut aborted = HashSet::new();
        let mut count = 0;

        let max_unsupported_time = self.config.get_max_unsupported_time();
        for step in &runnable {
            let supported = self.machines.support_step(step);
            if supported {
                step.set_last_supported_now();
                continue;
            }

            count += 1;
            if (now - step.get_last_supported()).as_secs_f64() < max_unsupported_time.as_secs_f64()
            {
                continue;
            }

            let drv = step.get_drv_path();
            let system = step.get_system();
            tracing::error!("aborting unsupported build step '{drv}' (type '{system:?}')",);

            aborted.insert(step.clone());

            let mut dependents = HashSet::new();
            let mut steps = HashSet::new();
            step.get_dependents(&mut dependents, &mut steps);
            // Maybe the step got cancelled.
            if dependents.is_empty() {
                continue;
            }

            // Find the build that has this step as the top-level (if any).
            let Some(build) = dependents
                .iter()
                .find(|b| &b.drv_path == drv)
                .or_else(|| dependents.iter().next())
            else {
                // this should never happen, as we checked is_empty above and fallback is just any build
                continue;
            };

            let mut job = machine::Job::new(build.id, drv.to_owned());
            job.result.set_start_and_stop(now);
            job.result.step_status = BuildStatus::Unsupported;
            job.result.error_msg = Some(format!(
                "unsupported system type '{}'",
                system.unwrap_or(String::new())
            ));
            if let Err(e) = self.inner_fail_job(drv, None, job, step.clone()).await {
                tracing::error!("Failed to fail step drv={drv} e={e}");
            }
        }

        {
            for step in &aborted {
                self.queues.remove_job_by_path(step.get_drv_path()).await;
            }
            self.queues.remove_all_weak_pointer().await;
        }
        self.metrics.nr_unsupported_steps.set(count);
        self.metrics
            .nr_unsupported_steps_aborted
            .inc_by(aborted.len() as u64);
    }
}

/// Whether outputs missing from the remote store are uploaded from the local store.
const fn uploads_local_outputs(
    missing_remotely: bool,
    missing_locally: bool,
    upload_local_outputs: bool,
) -> bool {
    missing_remotely && !missing_locally && upload_local_outputs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_outputs_stand_in_for_remote_ones_only_when_allowed() {
        // Missing from the remote store and all valid locally
        assert!(uploads_local_outputs(true, false, true));
        assert!(!uploads_local_outputs(true, false, false));
        // An output missing locally too is built either way
        assert!(!uploads_local_outputs(true, true, true));
        // Nothing missing remotely: nothing to upload
        assert!(!uploads_local_outputs(false, false, true));
    }

    fn drv_path(name: &str) -> StorePath {
        StorePath::from_base_path(&format!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-{name}.drv")).unwrap()
    }

    /// A parent step and its dep, registered like `create_step` does it:
    /// the child carries the parent as rdep before the parent attaches.
    fn parent_and_child(steps: &Steps) -> (Arc<Step>, Arc<Step>) {
        let (parent, _) = steps.create(&drv_path("parent"), None, None);
        let (child, _) = steps.create(
            &drv_path("child"),
            None,
            Some((&parent, drv::OutputNameChain::default())),
        );
        (parent, child)
    }

    /// Regression test for a lost wakeup: the dep finishes and runs its
    /// `make_rdeps_runnable` pass between prefetch and attach. The parent
    /// must still come out runnable instead of keeping a finished dep.
    #[test]
    fn attach_skips_dep_that_finished_after_prefetch() {
        let steps = Steps::new();
        let (parent, child) = parent_and_child(&steps);

        child.set_finished(true);
        child.make_rdeps_runnable();

        let mut new_runnable = HashSet::new();
        let outcome = attach_step(
            &parent,
            OutputAvailability::Incomplete,
            false,
            vec![child],
            &mut new_runnable,
        );
        assert!(matches!(outcome, AttachOutcome::Attached));
        assert_eq!(parent.get_deps_size(), 0);
        assert!(new_runnable.contains(&parent));
    }

    #[test]
    fn dep_finishing_after_attach_wakes_parent() {
        let steps = Steps::new();
        let (parent, child) = parent_and_child(&steps);

        let mut new_runnable = HashSet::new();
        let outcome = attach_step(
            &parent,
            OutputAvailability::Incomplete,
            false,
            vec![child.clone()],
            &mut new_runnable,
        );
        assert!(matches!(outcome, AttachOutcome::Attached));
        assert!(new_runnable.is_empty());
        assert!(!parent.get_runnable());
        assert_eq!(parent.get_deps_size(), 1);

        child.set_finished(true);
        child.make_rdeps_runnable();
        assert_eq!(parent.get_deps_size(), 0);
        assert!(parent.get_runnable());
    }

    /// Regression test for premature dispatch: a dep whose outputs are
    /// valid locally but
    /// missing in the remote binary cache must keep its rdeps blocked until
    /// the upload completion event, and must not be dispatchable itself.
    #[test]
    fn pending_upload_gates_parent_until_upload_completes() {
        let steps = Steps::new();
        let (parent, child) = parent_and_child(&steps);

        let mut new_runnable = HashSet::new();
        let outcome = attach_step(
            &child,
            OutputAvailability::PendingUpload(Vec::new()),
            false,
            Vec::new(),
            &mut new_runnable,
        );
        assert!(matches!(outcome, AttachOutcome::PendingUpload(_)));
        assert!(!child.get_finished());
        assert!(new_runnable.is_empty());

        let outcome = attach_step(
            &parent,
            OutputAvailability::Incomplete,
            false,
            vec![child.clone()],
            &mut new_runnable,
        );
        assert!(matches!(outcome, AttachOutcome::Attached));
        assert!(new_runnable.is_empty());
        assert!(!parent.get_runnable());

        // Upload completion event.
        complete_step(&child);
        assert!(child.get_finished());
        assert!(parent.get_runnable());
    }

    /// A step revalidating as complete must wake rdeps that already wait on
    /// it; the old revalidation path never called `make_rdeps_runnable`.
    #[test]
    fn complete_step_wakes_existing_rdeps() {
        let steps = Steps::new();
        let (parent, child) = parent_and_child(&steps);

        let mut new_runnable = HashSet::new();
        attach_step(
            &parent,
            OutputAvailability::Incomplete,
            false,
            vec![child.clone()],
            &mut new_runnable,
        );
        assert!(!parent.get_runnable());

        let outcome = attach_step(
            &child,
            OutputAvailability::Complete,
            false,
            Vec::new(),
            &mut new_runnable,
        );
        assert!(matches!(outcome, AttachOutcome::Finished));
        assert!(parent.get_runnable());
    }
}
