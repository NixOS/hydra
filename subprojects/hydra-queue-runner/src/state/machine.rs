use harmonia_store_path::StorePath;
use std::sync::{Arc, atomic::Ordering};

use hashbrown::{HashMap, HashSet};
use smallvec::SmallVec;
use tokio::sync::mpsc;

use db::models::BuildID;

use super::{RemoteBuild, System};
use crate::config::{MachineFreeFn, MachineSortFn};
use hydra_proto::{AbortMessage, BuildMessage, JoinMessage, PresignedUploadOpts, runner_request};

#[derive(Debug, thiserror::Error)]
pub enum MachineError {
    #[error("{0}")]
    ConfigIncompat(String),

    #[error("failed to send message to machine: channel closed")]
    Channel(#[from] mpsc::error::SendError<Message>),

    #[error("failed to send message to machine: {0}")]
    TrySend(#[from] mpsc::error::TrySendError<Message>),

    #[error("machine was removed")]
    Closed,

    #[error("parsing machine UUID")]
    Uuid(#[from] uuid::Error),
}

pub use hydra_proto::Pressure;
pub(crate) use hydra_proto::PressureState;

#[derive(Debug)]
pub struct Stats {
    current_jobs: std::sync::atomic::AtomicU64,
    nr_steps_done: std::sync::atomic::AtomicU64,
    failed_builds: std::sync::atomic::AtomicU64,
    succeeded_builds: std::sync::atomic::AtomicU64,

    total_step_time_ms: std::sync::atomic::AtomicU64,
    total_step_import_time_ms: std::sync::atomic::AtomicU64,
    total_step_build_time_ms: std::sync::atomic::AtomicU64,
    total_step_upload_time_ms: std::sync::atomic::AtomicU64,
    idle_since: std::sync::atomic::AtomicI64,

    last_failure: std::sync::atomic::AtomicI64,
    disabled_until: std::sync::atomic::AtomicI64,
    consecutive_failures: std::sync::atomic::AtomicU64,
    last_ping: std::sync::atomic::AtomicI64,

    load1: atomic_float::AtomicF32,
    load5: atomic_float::AtomicF32,
    load15: atomic_float::AtomicF32,
    mem_usage: std::sync::atomic::AtomicU64,
    pub pressure: arc_swap::ArcSwapOption<PressureState>,
    build_dir_free_percent: atomic_float::AtomicF64,
    store_free_percent: atomic_float::AtomicF64,
    current_uploading_path_count: std::sync::atomic::AtomicU64,
    current_downloading_count: std::sync::atomic::AtomicU64,

    pub jobs_in_last_30s_start: std::sync::atomic::AtomicI64,
    pub jobs_in_last_30s_count: std::sync::atomic::AtomicU64,
}

impl Default for Stats {
    fn default() -> Self {
        Self::new()
    }
}

impl Stats {
    #[must_use]
    pub fn new() -> Self {
        Self {
            current_jobs: 0.into(),
            nr_steps_done: 0.into(),
            failed_builds: 0.into(),
            succeeded_builds: 0.into(),

            total_step_time_ms: 0.into(),
            total_step_import_time_ms: 0.into(),
            total_step_build_time_ms: 0.into(),
            total_step_upload_time_ms: 0.into(),
            idle_since: (jiff::Timestamp::now().as_second()).into(),
            last_failure: 0.into(),
            disabled_until: 0.into(),
            consecutive_failures: 0.into(),
            last_ping: 0.into(),

            load1: 0.0.into(),
            load5: 0.0.into(),
            load15: 0.0.into(),
            mem_usage: 0.into(),

            pressure: arc_swap::ArcSwapOption::from(None),
            build_dir_free_percent: 0.0.into(),
            store_free_percent: 0.0.into(),
            current_uploading_path_count: 0.into(),
            current_downloading_count: 0.into(),

            jobs_in_last_30s_start: 0.into(),
            jobs_in_last_30s_count: 0.into(),
        }
    }

    pub fn store_current_jobs(&self, c: u64) {
        if c == 0 && self.idle_since.load(Ordering::Relaxed) == 0 {
            self.idle_since
                .store(jiff::Timestamp::now().as_second(), Ordering::Relaxed);
        } else {
            self.idle_since.store(0, Ordering::Relaxed);
        }

        self.current_jobs.store(c, Ordering::Relaxed);
    }

    pub fn get_current_jobs(&self) -> u64 {
        self.current_jobs.load(Ordering::Relaxed)
    }

    pub fn get_nr_steps_done(&self) -> u64 {
        self.nr_steps_done.load(Ordering::Relaxed)
    }

    pub fn incr_nr_steps_done(&self) {
        self.nr_steps_done.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get_total_step_time_ms(&self) -> u64 {
        self.total_step_time_ms.load(Ordering::Relaxed)
    }

    pub fn get_total_step_import_time_ms(&self) -> u64 {
        self.total_step_import_time_ms.load(Ordering::Relaxed)
    }

    fn add_to_total_step_import_time_ms(&self, v: u128) {
        if let Ok(v) = u64::try_from(v) {
            self.total_step_import_time_ms
                .fetch_add(v, Ordering::Relaxed);
        }
    }

    pub fn get_total_step_build_time_ms(&self) -> u64 {
        self.total_step_build_time_ms.load(Ordering::Relaxed)
    }

    pub fn add_to_total_step_build_time_ms(&self, v: u128) {
        if let Ok(v) = u64::try_from(v) {
            self.total_step_build_time_ms
                .fetch_add(v, Ordering::Relaxed);
        }
    }

    pub fn get_total_step_upload_time_ms(&self) -> u64 {
        self.total_step_upload_time_ms.load(Ordering::Relaxed)
    }

    fn add_to_total_step_upload_time_ms(&self, v: u128) {
        if let Ok(v) = u64::try_from(v) {
            self.total_step_upload_time_ms
                .fetch_add(v, Ordering::Relaxed);
        }
    }

    pub fn get_idle_since(&self) -> db::Timestamp {
        self.idle_since.load(Ordering::Relaxed)
    }

    pub fn get_last_failure(&self) -> db::Timestamp {
        self.last_failure.load(Ordering::Relaxed)
    }

    pub fn get_disabled_until(&self) -> db::Timestamp {
        self.disabled_until.load(Ordering::Relaxed)
    }

    pub fn get_consecutive_failures(&self) -> u64 {
        self.consecutive_failures.load(Ordering::Relaxed)
    }

    pub fn get_failed_builds(&self) -> u64 {
        self.failed_builds.load(Ordering::Relaxed)
    }

    pub fn get_succeeded_builds(&self) -> u64 {
        self.succeeded_builds.load(Ordering::Relaxed)
    }

    pub fn track_build_success(&self, timings: super::build::BuildTimings, total_step_time: u64) {
        self.succeeded_builds.fetch_add(1, Ordering::Relaxed);
        self.add_to_total_step_import_time_ms(timings.import_elapsed.as_millis());
        self.add_to_total_step_build_time_ms(timings.build_elapsed.as_millis());
        self.add_to_total_step_upload_time_ms(timings.upload_elapsed.as_millis());
        self.total_step_time_ms
            .fetch_add(total_step_time, Ordering::Relaxed);
        self.consecutive_failures.store(0, Ordering::Relaxed);
    }

    pub fn track_build_failure(&self, timings: super::build::BuildTimings, total_step_time: u64) {
        self.failed_builds.fetch_add(1, Ordering::Relaxed);
        self.add_to_total_step_import_time_ms(timings.import_elapsed.as_millis());
        self.add_to_total_step_build_time_ms(timings.build_elapsed.as_millis());
        self.add_to_total_step_upload_time_ms(timings.upload_elapsed.as_millis());
        self.total_step_time_ms
            .fetch_add(total_step_time, Ordering::Relaxed);
        self.last_failure
            .store(jiff::Timestamp::now().as_second(), Ordering::Relaxed);
        self.consecutive_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn get_last_ping(&self) -> db::Timestamp {
        self.last_ping.load(Ordering::Relaxed)
    }

    pub fn store_ping(&self, msg: &hydra_proto::PingMessage) {
        self.last_ping
            .store(jiff::Timestamp::now().as_second(), Ordering::Relaxed);

        self.load1.store(msg.load1, Ordering::Relaxed);
        self.load5.store(msg.load5, Ordering::Relaxed);
        self.load15.store(msg.load15, Ordering::Relaxed);
        self.mem_usage.store(msg.mem_usage, Ordering::Relaxed);

        if let Some(p) = msg.pressure {
            self.pressure.store(Some(Arc::new(p)));
        }

        self.build_dir_free_percent
            .store(msg.build_dir_free_percent, Ordering::Relaxed);
        self.store_free_percent
            .store(msg.store_free_percent, Ordering::Relaxed);

        self.current_uploading_path_count
            .store(msg.current_uploading_path_count, Ordering::Relaxed);
        self.current_downloading_count
            .store(msg.current_downloading_path_count, Ordering::Relaxed);
    }

    pub fn get_load1(&self) -> f32 {
        self.load1.load(Ordering::Relaxed)
    }

    pub fn get_load5(&self) -> f32 {
        self.load5.load(Ordering::Relaxed)
    }

    pub fn get_load15(&self) -> f32 {
        self.load15.load(Ordering::Relaxed)
    }

    pub fn get_mem_usage(&self) -> u64 {
        self.mem_usage.load(Ordering::Relaxed)
    }

    pub fn get_build_dir_free_percent(&self) -> f64 {
        self.build_dir_free_percent.load(Ordering::Relaxed)
    }

    pub fn get_store_free_percent(&self) -> f64 {
        self.store_free_percent.load(Ordering::Relaxed)
    }

    pub fn get_current_uploading_path_count(&self) -> u64 {
        self.current_uploading_path_count.load(Ordering::Relaxed)
    }

    pub fn get_current_downloading_count(&self) -> u64 {
        self.current_downloading_count.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
struct MachinesInner {
    by_uuid: HashMap<uuid::Uuid, Arc<Machine>>,
    // by_system is always sorted, as we insert sorted based on cpu score
    by_system: HashMap<System, Vec<Arc<Machine>>>,
}

/// Returns the machine with the lowest `current_jobs / max_jobs`, so steps
/// spread across machines. `min_by` returns the first of equal elements.
/// `by_system` is sorted by score, so ties go to the higher scored machine.
fn least_loaded<'a>(machines: impl Iterator<Item = &'a Arc<Machine>>) -> Option<Arc<Machine>> {
    machines
        .min_by(|a, b| {
            let a_load = a.stats.get_current_jobs() * u64::from(b.max_jobs);
            let b_load = b.stats.get_current_jobs() * u64::from(a.max_jobs);
            a_load.cmp(&b_load)
        })
        .cloned()
}

impl MachinesInner {
    fn sort(&mut self, sort_fn: MachineSortFn) {
        for machines in self.by_system.values_mut() {
            machines.sort_by(|a, b| {
                let r = a.score(sort_fn).total_cmp(&b.score(sort_fn)).reverse();
                if r.is_eq() {
                    // if score is the same then we do a tiebreaker on current jobs
                    a.stats.get_current_jobs().cmp(&b.stats.get_current_jobs())
                } else {
                    r
                }
            });
        }
    }
}

#[derive(Debug)]
pub struct Machines {
    inner: parking_lot::RwLock<MachinesInner>,
    supported_features: parking_lot::RwLock<HashSet<String>>,
}

impl Default for Machines {
    fn default() -> Self {
        Self::new()
    }
}

impl Machines {
    pub fn new() -> Self {
        Self {
            inner: parking_lot::RwLock::new(MachinesInner {
                by_uuid: HashMap::with_capacity(10),
                by_system: HashMap::with_capacity(10),
            }),
            supported_features: parking_lot::RwLock::new(HashSet::new()),
        }
    }

    pub fn sort(&self, sort_fn: MachineSortFn) {
        let mut inner = self.inner.write();
        inner.sort(sort_fn);
    }

    pub fn get_supported_features(&self) -> Vec<String> {
        let supported_features = self.supported_features.read();
        supported_features.iter().cloned().collect()
    }

    fn reconstruct_supported_features(&self) {
        let all_supported_features = {
            let inner = self.inner.read();
            inner
                .by_uuid
                .values()
                .flat_map(|m| m.supported_features.clone())
                .collect::<HashSet<_>>()
        };

        {
            let mut supported_features = self.supported_features.write();
            *supported_features = all_supported_features;
        }
    }

    #[tracing::instrument(skip(self, machine, sort_fn))]
    pub fn insert_machine(&self, machine: Machine, sort_fn: MachineSortFn) -> uuid::Uuid {
        let machine_id = machine.id;
        {
            let mut inner = self.inner.write();
            let machine = Arc::new(machine);

            inner.by_uuid.insert(machine_id, machine.clone());
            {
                for system in &machine.systems {
                    let v = inner.by_system.entry(system.clone()).or_default();
                    v.push(machine.clone());
                }
            }
            inner.sort(sort_fn);
        }
        self.reconstruct_supported_features();
        machine_id
    }

    #[tracing::instrument(skip(self, machine_id))]
    pub fn remove_machine(&self, machine_id: uuid::Uuid) -> Option<Arc<Machine>> {
        let m = {
            let mut inner = self.inner.write();
            inner.by_uuid.remove(&machine_id).map_or_else(
                || None,
                |m| {
                    for system in &m.systems {
                        if let Some(v) = inner.by_system.get_mut(system) {
                            v.retain(|o| o.id != machine_id);
                        }
                    }
                    Some(m)
                },
            )
        };
        self.reconstruct_supported_features();
        m
    }

    #[tracing::instrument(skip(self, machine_id))]
    pub fn get_machine_by_id(&self, machine_id: uuid::Uuid) -> Option<Arc<Machine>> {
        let inner = self.inner.read();
        inner.by_uuid.get(&machine_id).cloned()
    }

    pub fn support_step(&self, s: &Arc<super::Step>) -> bool {
        let Some(system) = s.get_system() else {
            return false;
        };
        let info = s.drv_info();
        let required_features = info
            .as_ref()
            .map_or(&[][..], |i| i.required_features.as_slice());
        self.get_machine_for_system(&system, required_features, None)
            .is_some()
    }

    #[tracing::instrument(skip(self, system))]
    /// Whether a machine for `system` that serves a queue requiring
    /// `features` has a free slot, see [`Machine::serves_queue`]. The
    /// dispatcher uses this as a cheap saturation probe.
    pub fn has_capacity_for_queue(
        &self,
        system: &str,
        features: &[String],
        reserved: &[String],
        free_fn: MachineFreeFn,
    ) -> bool {
        let suitable =
            |m: &Arc<Machine>| m.serves_queue(features, reserved) && m.has_capacity(free_fn);
        let inner = self.inner.read();
        if system == "builtin" {
            inner.by_uuid.values().any(suitable)
        } else {
            inner
                .by_system
                .get(system)
                .is_some_and(|machines| machines.iter().any(suitable))
        }
    }

    pub fn get_machine_for_system(
        &self,
        system: &str,
        required_features: &[String],
        free_fn: Option<MachineFreeFn>,
    ) -> Option<Arc<Machine>> {
        // dup of machines.support_step
        let suitable = |m: &&Arc<Machine>| {
            free_fn.is_none_or(|free_fn| m.has_capacity(free_fn))
                && m.mandatory_features
                    .iter()
                    .all(|s| required_features.contains(s))
                && m.supports_all_features(required_features)
        };
        let inner = self.inner.read();
        if system == "builtin" {
            least_loaded(inner.by_uuid.values().filter(suitable))
        } else {
            inner
                .by_system
                .get(system)
                .and_then(|machines| least_loaded(machines.iter().filter(suitable)))
        }
    }

    #[tracing::instrument(skip(self))]
    pub fn get_all_machines(&self) -> Vec<Arc<Machine>> {
        let inner = self.inner.read();
        inner.by_uuid.values().cloned().collect()
    }

    #[tracing::instrument(skip(self))]
    pub fn get_machine_count(&self) -> usize {
        self.inner.read().by_uuid.len()
    }

    #[tracing::instrument(skip(self))]
    pub fn get_machine_count_in_use(&self) -> usize {
        self.inner
            .read()
            .by_uuid
            .iter()
            .filter(|(_, v)| v.stats.get_current_jobs() > 0)
            .count()
    }

    #[tracing::instrument(skip(self))]
    pub async fn publish_new_config(&self, cfg: ConfigUpdate) {
        let machines = {
            self.inner
                .read()
                .by_uuid
                .values()
                .cloned()
                .collect::<Vec<_>>()
        };

        for m in machines {
            let _ = m.publish_config_update(cfg).await;
        }
    }
}

#[derive(Debug, Clone)]
pub struct Job {
    pub internal_build_id: uuid::Uuid,
    pub path: StorePath,
    pub build_id: BuildID,
    pub step_nr: i32,
    pub result: RemoteBuild,
}

impl Job {
    pub fn new(build_id: BuildID, path: StorePath) -> Self {
        Self {
            internal_build_id: uuid::Uuid::new_v4(),
            path,
            build_id,
            step_nr: 0,
            result: RemoteBuild::new(),
        }
    }
}

pub(crate) use hydra_proto::ConfigUpdate;

#[derive(Debug)]
pub enum Message {
    ConfigUpdate(ConfigUpdate),
    BuildMessage {
        build_id: uuid::Uuid,
        drv: StorePath,
        max_log_size: u64,
        max_output_size: u64,
        max_silent_time: i32,
        build_timeout: i32,
        presigned_url_opts: Option<PresignedUploadOpts>,
        resolved_drv: Box<hydra_proto::nix::store::derivation::v1::Basic>,
    },
    AbortMessage {
        build_id: uuid::Uuid,
    },
}

impl Message {
    #[must_use]
    pub fn into_request(self) -> hydra_proto::RunnerRequest {
        let msg = match self {
            Self::ConfigUpdate(m) => runner_request::Message::ConfigUpdate(m),
            Self::BuildMessage {
                build_id,
                drv,
                max_log_size,
                max_output_size,
                max_silent_time,
                build_timeout,
                presigned_url_opts,
                resolved_drv,
            } => runner_request::Message::Build(BuildMessage {
                build_id: build_id.to_string(),
                drv: Some(hydra_proto::ProtoStorePath::from(drv)),
                max_log_size,
                max_output_size,
                max_silent_time,
                build_timeout,
                presigned_url_opts,
                resolved_drv: Some(*resolved_drv),
            }),
            Self::AbortMessage { build_id } => runner_request::Message::Abort(AbortMessage {
                build_id: build_id.to_string(),
            }),
        };

        hydra_proto::RunnerRequest { message: Some(msg) }
    }
}

/// A reason the scheduler treats a machine as full and gives it no new jobs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CapacityLimit {
    BuildDirSpace,
    StoreSpace,
    CpuPressure,
    MemPressure,
    IoPressure,
    Load1,
    MaxJobs,
}

impl CapacityLimit {
    pub const ALL: [Self; 7] = [
        Self::BuildDirSpace,
        Self::StoreSpace,
        Self::CpuPressure,
        Self::MemPressure,
        Self::IoPressure,
        Self::Load1,
        Self::MaxJobs,
    ];

    // Stops compiling when a variant is added, as a reminder to list it in ALL.
    const _EXHAUSTIVE: () = match Self::BuildDirSpace {
        Self::BuildDirSpace
        | Self::StoreSpace
        | Self::CpuPressure
        | Self::MemPressure
        | Self::IoPressure
        | Self::Load1
        | Self::MaxJobs => (),
    };

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BuildDirSpace => "build_dir_space",
            Self::StoreSpace => "store_space",
            Self::CpuPressure => "cpu_pressure",
            Self::MemPressure => "mem_pressure",
            Self::IoPressure => "io_pressure",
            Self::Load1 => "load1",
            Self::MaxJobs => "max_jobs",
        }
    }

    /// Human readable name, shown on the machine status page.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::BuildDirSpace => "Build dir free space",
            Self::StoreSpace => "Store free space",
            Self::CpuPressure => "Some CPU pressure",
            Self::MemPressure => "Full memory pressure",
            Self::IoPressure => "Full IO pressure",
            Self::Load1 => "Load (1m)",
            Self::MaxJobs => "Running jobs",
        }
    }

    /// Unit of value and threshold, used by the status page to format them.
    #[must_use]
    pub const fn unit(self) -> &'static str {
        match self {
            Self::BuildDirSpace
            | Self::StoreSpace
            | Self::CpuPressure
            | Self::MemPressure
            | Self::IoPressure => "percent",
            Self::Load1 => "load",
            Self::MaxJobs => "count",
        }
    }

    /// How value compares to threshold when the limit is reached.
    #[must_use]
    pub const fn op(self) -> LimitOp {
        match self {
            Self::BuildDirSpace | Self::StoreSpace => LimitOp::Lt,
            Self::MaxJobs => LimitOp::Ge,
            Self::CpuPressure | Self::MemPressure | Self::IoPressure | Self::Load1 => LimitOp::Gt,
        }
    }

    /// Whether the scheduler checks this limit. Dynamic free functions check the
    /// PSI limits if the builder reports CPU PSI, else load1.
    #[must_use]
    fn is_checked(self, free_fn: MachineFreeFn, has_cpu_psi: bool) -> bool {
        let dynamic = free_fn != MachineFreeFn::Static;
        match self {
            Self::BuildDirSpace | Self::StoreSpace => true,
            Self::CpuPressure | Self::MemPressure | Self::IoPressure => dynamic && has_cpu_psi,
            Self::Load1 => dynamic && !has_cpu_psi,
            Self::MaxJobs => free_fn != MachineFreeFn::Dynamic,
        }
    }
}

/// Serializes as [`CapacityLimit::as_str`], so JSON keys match the Prometheus
/// `limit` label.
impl serde::Serialize for CapacityLimit {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LimitOp {
    Lt,
    Gt,
    Ge,
}

impl LimitOp {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Lt => "<",
            Self::Gt => ">",
            Self::Ge => ">=",
        }
    }

    #[must_use]
    pub fn holds(self, value: f64, threshold: f64) -> bool {
        match self {
            Self::Lt => value < threshold,
            Self::Gt => value > threshold,
            Self::Ge => value >= threshold,
        }
    }
}

fn has_cpu_psi(pressure: Option<&PressureState>) -> bool {
    pressure.is_some_and(|p| p.cpu_some.is_some())
}

/// Current value and threshold of some [`CapacityLimit`].
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct LimitReading {
    pub value: f64,
    pub threshold: f64,
}

impl LimitReading {
    /// True if the value is past the threshold of `limit`, whether or not the
    /// scheduler checks it.
    #[must_use]
    pub fn is_past_threshold(&self, limit: CapacityLimit) -> bool {
        limit.op().holds(self.value, self.threshold)
    }
}

/// A reading together with whether the scheduler checks its limit. Kept apart
/// from [`LimitReading`] so that readings of reached limits, which are always
/// checked, carry no `checked` flag at all.
#[derive(Debug, Clone, Copy)]
pub struct CheckedReading {
    pub reading: LimitReading,
    /// Whether the scheduler checks this limit, see [`CapacityLimit::is_checked`]
    pub checked: bool,
}

impl CheckedReading {
    /// True if the scheduler checks `limit` and the value is past its threshold.
    #[must_use]
    pub fn is_reached(&self, limit: CapacityLimit) -> bool {
        self.checked && self.reading.is_past_threshold(limit)
    }
}

#[derive(Debug, Clone)]
pub struct Machine {
    pub id: uuid::Uuid,
    pub systems: SmallVec<[System; 4]>,
    pub hostname: String,
    pub cpu_count: u32,
    pub bogomips: f32,
    pub speed_factor: f32,
    pub max_jobs: u32,
    pub build_dir_avail_threshold: f64,
    pub store_avail_threshold: f64,
    pub load1_threshold: f32,
    pub cpu_psi_threshold: f32,
    /// If None, dont consider this value (TODO no option, make this make sense)
    pub mem_psi_threshold: f32,
    /// If None, dont consider this value
    pub io_psi_threshold: Option<f32>,
    pub total_mem: u64,
    pub supported_features: SmallVec<[String; 8]>,
    pub mandatory_features: SmallVec<[String; 4]>,
    pub cgroups: bool,
    pub substituters: SmallVec<[String; 4]>,
    pub use_substitutes: bool,
    pub nix_version: String,
    pub joined_at: jiff::Timestamp,

    msg_queue: mpsc::Sender<Message>,
    pub stats: Arc<Stats>,
    pub jobs: Arc<parking_lot::RwLock<Jobs>>,
}

/// A machine's jobs. `closed` shares the list's lock, so `insert_job` and
/// `Machine::close` can't interleave.
#[derive(Debug, Default)]
pub struct Jobs {
    list: Vec<Job>,
    closed: bool,
}

impl std::ops::Deref for Jobs {
    type Target = [Job];

    fn deref(&self) -> &[Job] {
        &self.list
    }
}

impl std::fmt::Display for Machine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Machine: [systems={:?} hostname={} cpu_count={} bogomips={:.2} speed_factor={:.2} max_jobs={} total_mem={:.2} supported_features={:?} cgroups={} joined_at={}]",
            self.systems,
            self.hostname,
            self.cpu_count,
            self.bogomips,
            self.speed_factor,
            self.max_jobs,
            byte_unit::Byte::from_u64(self.total_mem).get_adjusted_unit(byte_unit::Unit::GB),
            self.supported_features,
            self.cgroups,
            self.joined_at,
        )
    }
}

impl Machine {
    #[tracing::instrument(skip(tx), err)]
    pub fn new(
        msg: JoinMessage,
        tx: mpsc::Sender<Message>,
        use_presigned_uploads: bool,
        forced_substituters: &[String],
    ) -> Result<Self, MachineError> {
        if use_presigned_uploads && !forced_substituters.is_empty() {
            if !msg.use_substitutes {
                return Err(MachineError::ConfigIncompat(
                    "Forced_substituters is configured but builder doesnt use substituters. This is an issue because presigned uploads are enabled".into(),
                ));
            }

            for forced_sub in forced_substituters {
                if !msg.substituters.contains(forced_sub) {
                    return Err(MachineError::ConfigIncompat(format!(
                        "Builder missing required substituter '{}'. Available: {:?}",
                        forced_sub, msg.substituters
                    )));
                }
            }
        }

        Ok(Self {
            id: msg.machine_id.parse()?,
            systems: msg.systems.into(),
            hostname: msg.hostname,
            cpu_count: msg.cpu_count,
            bogomips: msg.bogomips,
            speed_factor: msg.speed_factor,
            max_jobs: msg.max_jobs,
            build_dir_avail_threshold: msg.build_dir_avail_threshold.into(),
            store_avail_threshold: msg.store_avail_threshold.into(),
            load1_threshold: msg.load1_threshold,
            cpu_psi_threshold: msg.cpu_psi_threshold,
            mem_psi_threshold: msg.mem_psi_threshold,
            io_psi_threshold: msg.io_psi_threshold,
            total_mem: msg.total_mem,
            supported_features: msg.supported_features.into(),
            mandatory_features: msg.mandatory_features.into(),
            cgroups: msg.cgroups,
            substituters: msg.substituters.into(),
            use_substitutes: msg.use_substitutes,
            nix_version: msg.nix_version,

            msg_queue: tx,
            joined_at: jiff::Timestamp::now(),
            stats: Arc::new(Stats::new()),
            jobs: Arc::new(parking_lot::RwLock::new(Jobs::default())),
        })
    }

    #[tracing::instrument(
        skip(self, job, effective_drv, presigned_url_opts, resolved_drv),
        fields(build_id=job.build_id, step_nr=job.step_nr, drv=%effective_drv),
        err,
    )]
    #[expect(
        clippy::too_many_arguments,
        reason = "params mirror the fields dispatched in `Message::BuildMessage`"
    )]
    pub fn build_drv(
        &self,
        job: Job,
        effective_drv: StorePath,
        max_log_size: u64,
        max_output_size: u64,
        max_silent_time: i32,
        build_timeout: i32,
        presigned_url_opts: Option<PresignedUploadOpts>,
        resolved_drv: hydra_proto::nix::store::derivation::v1::Basic,
    ) -> Result<(), MachineError> {
        let drv = effective_drv;
        // Attach the job before sending, so a builder report always finds it.
        let path = job.path.clone();
        let build_id = job.internal_build_id;
        self.insert_job(job)?;
        // Use `try_send`, so a builder that stops reading can't stall the serial
        // dispatch loop. If the send fails, `detach_unsent_job` removes the job
        // and the caller cleans up. Otherwise a builder report or
        // `remove_machine` finalizes it.
        if let Err(e) = self.msg_queue.try_send(Message::BuildMessage {
            build_id,
            drv,
            max_log_size,
            max_output_size,
            max_silent_time,
            build_timeout,
            presigned_url_opts,
            resolved_drv: Box::new(resolved_drv),
        }) && self.detach_unsent_job(&path)
        {
            return Err(e.into());
        }

        if self.stats.jobs_in_last_30s_count.load(Ordering::Relaxed) == 0 {
            self.stats
                .jobs_in_last_30s_start
                .store(jiff::Timestamp::now().as_second(), Ordering::Relaxed);
        }

        self.stats
            .jobs_in_last_30s_count
            .fetch_add(1, Ordering::Relaxed);

        Ok(())
    }

    #[tracing::instrument(skip(self), fields(build_id=%build_id), err)]
    pub async fn abort_build(&self, build_id: uuid::Uuid) -> Result<(), MachineError> {
        self.msg_queue
            .send(Message::AbortMessage { build_id })
            .await?;

        // dont remove job from machine now, we will do that when the job is set to failed/cancelled
        Ok(())
    }

    #[tracing::instrument(skip(self), err)]
    pub async fn publish_config_update(&self, change: ConfigUpdate) -> Result<(), MachineError> {
        self.msg_queue.send(Message::ConfigUpdate(change)).await?;
        Ok(())
    }

    /// Readings of all limits, including ones `free_fn` doesn't check. Skips
    /// limits without data or threshold.
    pub fn limit_readings(
        &self,
        free_fn: MachineFreeFn,
    ) -> impl Iterator<Item = (CapacityLimit, CheckedReading)> {
        let pressure = self.stats.pressure.load();
        let has_cpu_psi = has_cpu_psi(pressure.as_deref());
        CapacityLimit::ALL.into_iter().filter_map(move |limit| {
            let (value, threshold) = self.limit_value(limit, pressure.as_deref())?;
            Some((
                limit,
                CheckedReading {
                    reading: LimitReading { value, threshold },
                    checked: limit.is_checked(free_fn, has_cpu_psi),
                },
            ))
        })
    }

    /// Limits that currently block new jobs under `free_fn`.
    pub fn reached_limits(
        &self,
        free_fn: MachineFreeFn,
    ) -> impl Iterator<Item = (CapacityLimit, LimitReading)> {
        self.limit_readings(free_fn)
            .filter(|(limit, r)| r.is_reached(*limit))
            .map(|(limit, r)| (limit, r.reading))
    }

    /// Same answer as `reached_limits` being empty, but cheaper: the scheduler
    /// calls this for every machine, so it skips unchecked limits and stops at
    /// the first hit. Also false if the message queue is closed or full, which
    /// is not a capacity limit.
    #[must_use]
    pub fn has_capacity(&self, free_fn: MachineFreeFn) -> bool {
        // The gRPC task closes the queue on disconnect, before `remove_machine`.
        // A full queue means the builder stopped reading, so `build_drv` would fail.
        if self.msg_queue.is_closed() || self.msg_queue.capacity() == 0 {
            return false;
        }

        let pressure = self.stats.pressure.load();
        let has_cpu_psi = has_cpu_psi(pressure.as_deref());
        !CapacityLimit::ALL.into_iter().any(|limit| {
            limit.is_checked(free_fn, has_cpu_psi)
                && self
                    .limit_value(limit, pressure.as_deref())
                    .is_some_and(|(value, threshold)| limit.op().holds(value, threshold))
        })
    }

    /// Current value and threshold of `limit`.
    fn limit_value(
        &self,
        limit: CapacityLimit,
        pressure: Option<&PressureState>,
    ) -> Option<(f64, f64)> {
        Some(match limit {
            CapacityLimit::BuildDirSpace => (
                self.stats.get_build_dir_free_percent(),
                self.build_dir_avail_threshold,
            ),
            CapacityLimit::StoreSpace => (
                self.stats.get_store_free_percent(),
                self.store_avail_threshold,
            ),
            CapacityLimit::CpuPressure => (
                pressure?.cpu_some?.avg10.into(),
                self.cpu_psi_threshold.into(),
            ),
            CapacityLimit::MemPressure => (
                pressure?.mem_full?.avg10.into(),
                self.mem_psi_threshold.into(),
            ),
            CapacityLimit::IoPressure => (
                pressure?.io_full?.avg10.into(),
                self.io_psi_threshold?.into(),
            ),
            CapacityLimit::Load1 => (self.stats.get_load1().into(), self.load1_threshold.into()),
            #[allow(clippy::cast_precision_loss)]
            CapacityLimit::MaxJobs => (self.stats.get_current_jobs() as f64, self.max_jobs.into()),
        })
    }

    /// Whether this machine can take steps of a queue requiring `features`.
    /// A mandatory feature not in `features` rules the machine out only if it
    /// is in `reserved`, i.e. belongs to an extra queue. Individual steps may
    /// still require any other mandatory feature.
    #[must_use]
    pub fn serves_queue(&self, features: &[String], reserved: &[String]) -> bool {
        self.supports_all_features(features)
            && self
                .mandatory_features
                .iter()
                .all(|f| features.contains(f) || !reserved.contains(f))
    }

    #[must_use]
    pub fn supports_all_features(&self, features: &[String]) -> bool {
        // TODO: mandetory features
        features.iter().all(|f| self.supported_features.contains(f))
    }

    #[must_use]
    pub fn score(&self, sort_fn: MachineSortFn) -> f32 {
        match sort_fn {
            MachineSortFn::SpeedFactorOnly => self.speed_factor,
            MachineSortFn::CpuCoreCountWithSpeedFactor =>
            {
                #[allow(clippy::cast_precision_loss)]
                (self.speed_factor * (self.cpu_count as f32))
            }
            MachineSortFn::BogomipsWithSpeedFactor => {
                let bogomips = if self.bogomips > 1. {
                    self.bogomips
                } else {
                    1.0
                };
                #[allow(clippy::cast_precision_loss)]
                (self.speed_factor * bogomips * (self.cpu_count as f32))
            }
        }
    }

    #[tracing::instrument(skip(self), fields(%drv))]
    pub fn get_build_id_and_step_nr(&self, drv: &StorePath) -> Option<(i32, i32)> {
        let jobs = self.jobs.read();
        jobs.iter()
            .find(|j| &j.path == drv)
            .map(|j| (j.build_id, j.step_nr))
    }

    #[tracing::instrument(skip(self), fields(%build_id))]
    pub fn get_build_id_and_step_nr_by_uuid(&self, build_id: uuid::Uuid) -> Option<(i32, i32)> {
        let jobs = self.jobs.read();
        jobs.iter()
            .find(|j| j.internal_build_id == build_id)
            .map(|j| (j.build_id, j.step_nr))
    }

    #[tracing::instrument(skip(self), fields(%build_id))]
    pub fn get_job_drv_for_build_id(&self, build_id: uuid::Uuid) -> Option<StorePath> {
        let jobs = self.jobs.read();
        jobs.iter()
            .find(|j| j.internal_build_id == build_id)
            .map(|v| v.path.clone())
    }

    #[tracing::instrument(skip(self), fields(%drv))]
    pub fn get_internal_build_id_for_drv(&self, drv: &StorePath) -> Option<uuid::Uuid> {
        let jobs = self.jobs.read();
        jobs.iter()
            .find(|j| &j.path == drv)
            .map(|v| v.internal_build_id)
    }

    #[tracing::instrument(skip(self), fields(%drv))]
    pub fn get_job(&self, drv: &StorePath) -> Option<Job> {
        self.jobs.read().iter().find(|j| &j.path == drv).cloned()
    }

    #[tracing::instrument(skip(self, job))]
    fn insert_job(&self, job: Job) -> Result<(), MachineError> {
        let mut jobs = self.jobs.write();
        if jobs.closed {
            return Err(MachineError::Closed);
        }
        jobs.list.push(job);
        self.stats.store_current_jobs(jobs.len() as u64);
        Ok(())
    }

    /// Removes a job the builder never received. If `close` already returned
    /// the job, keeps it for `remove_machine` to finalize and returns false.
    /// Removes only the newest job for `drv`, so `reconcile_stale_reporter`
    /// still finds an older stale one.
    fn detach_unsent_job(&self, drv: &StorePath) -> bool {
        let mut jobs = self.jobs.write();
        if jobs.closed {
            return false;
        }
        if let Some(i) = jobs.list.iter().rposition(|j| &j.path == drv) {
            jobs.list.remove(i);
        }
        self.stats.store_current_jobs(jobs.len() as u64);
        true
    }

    /// Mark the machine as removed and return its jobs. `insert_job` fails
    /// from now on.
    #[must_use]
    pub fn close(&self) -> Vec<Job> {
        let mut jobs = self.jobs.write();
        jobs.closed = true;
        jobs.list.clone()
    }

    #[tracing::instrument(skip(self), fields(%drv))]
    pub fn remove_job(&self, drv: &StorePath) -> Option<Job> {
        let job = {
            let mut jobs = self.jobs.write();
            let job = jobs.iter().find(|j| &j.path == drv).cloned();
            jobs.list.retain(|j| &j.path != drv);
            self.stats.incr_nr_steps_done();
            self.stats.store_current_jobs(jobs.len() as u64);
            job
        };

        {
            // if build finished fast we can subtract 1 here
            let now = jiff::Timestamp::now().as_second();
            let jobs_in_last_30s_start = self.stats.jobs_in_last_30s_start.load(Ordering::Relaxed);

            if now <= (jobs_in_last_30s_start + 30) {
                self.stats
                    .jobs_in_last_30s_count
                    .fetch_sub(1, Ordering::Relaxed);
            }
        }

        job
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(hostname: &str, max_jobs: u32, current_jobs: u64) -> Arc<Machine> {
        let (tx, _rx) = mpsc::channel(1);
        machine_with_tx(hostname, max_jobs, current_jobs, tx)
    }

    fn machine_with_tx(
        hostname: &str,
        max_jobs: u32,
        current_jobs: u64,
        tx: mpsc::Sender<Message>,
    ) -> Arc<Machine> {
        let stats = Stats::new();
        stats.store_current_jobs(current_jobs);
        Arc::new(Machine {
            id: uuid::Uuid::new_v4(),
            systems: SmallVec::new(),
            hostname: hostname.to_owned(),
            cpu_count: 1,
            bogomips: 1.0,
            speed_factor: 1.0,
            max_jobs,
            build_dir_avail_threshold: 0.0,
            store_avail_threshold: 0.0,
            load1_threshold: 0.0,
            cpu_psi_threshold: 0.0,
            mem_psi_threshold: 0.0,
            io_psi_threshold: None,
            total_mem: 0,
            supported_features: SmallVec::new(),
            mandatory_features: SmallVec::new(),
            cgroups: false,
            substituters: SmallVec::new(),
            use_substitutes: false,
            nix_version: String::new(),
            joined_at: jiff::Timestamp::now(),
            msg_queue: tx,
            stats: Arc::new(stats),
            jobs: Arc::new(parking_lot::RwLock::new(Jobs::default())),
        })
    }

    fn pick(machines: &[Arc<Machine>]) -> String {
        least_loaded(machines.iter())
            .map(|m| m.hostname.clone())
            .unwrap_or_default()
    }

    #[test]
    fn test_least_loaded_prefers_idle_machine() {
        let machines = [machine("busy", 8, 6), machine("idle", 8, 0)];
        assert_eq!(pick(&machines), "idle");
    }

    #[test]
    fn test_least_loaded_relative_to_max_jobs() {
        // small runs 2 of 4 jobs (50%), big runs 3 of 8 (37.5%)
        let machines = [machine("small", 4, 2), machine("big", 8, 3)];
        assert_eq!(pick(&machines), "big");
    }

    fn drv(name: &str) -> StorePath {
        StorePath::from_base_path(&format!("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa-{name}.drv")).unwrap()
    }

    fn dispatch(m: &Machine, drv: StorePath) -> Result<(), MachineError> {
        m.build_drv(
            Job::new(1, drv.clone()),
            drv,
            0,
            0,
            0,
            0,
            None,
            hydra_proto::nix::store::derivation::v1::Basic::default(),
        )
    }

    /// Regression test for #1815.
    #[test]
    fn test_build_drv_refused_after_close() {
        let m = machine("m", 8, 0);
        let _ = m.close();
        assert!(matches!(
            dispatch(&m, drv("test")),
            Err(MachineError::Closed)
        ));
        assert!(m.jobs.read().is_empty());
    }

    #[test]
    fn test_full_queue_has_no_capacity_and_detaches_job() {
        let (tx, _rx) = mpsc::channel(1);
        let m = machine_with_tx("m", 8, 0, tx);
        dispatch(&m, drv("first")).unwrap();
        assert!(!m.has_capacity(MachineFreeFn::Static));

        assert!(matches!(
            dispatch(&m, drv("second")),
            Err(MachineError::TrySend(mpsc::error::TrySendError::Full(_)))
        ));
        let paths: Vec<_> = m.jobs.read().iter().map(|j| j.path.clone()).collect();
        assert_eq!(paths, [drv("first")]);
    }

    /// `close` runs between `insert_job` and the failed send. The job stays,
    /// because `remove_machine` finalizes the list `close` returned.
    #[test]
    fn test_detach_after_close_keeps_job() {
        let m = machine("m", 8, 0);
        m.insert_job(Job::new(1, drv("test"))).unwrap();
        let closed = m.close();
        assert!(!m.detach_unsent_job(&drv("test")));
        assert_eq!(m.jobs.read().len(), 1);
        assert_eq!(closed.len(), 1);
    }

    #[test]
    fn test_detach_keeps_stale_job_for_same_drv() {
        let m = machine("m", 8, 0);
        let mut stale = Job::new(1, drv("test"));
        stale.step_nr = 1;
        m.insert_job(stale).unwrap();
        m.insert_job(Job::new(1, drv("test"))).unwrap();
        assert!(m.detach_unsent_job(&drv("test")));
        let step_nrs: Vec<_> = m.jobs.read().iter().map(|j| j.step_nr).collect();
        assert_eq!(step_nrs, [1]);
    }

    #[test]
    fn test_build_drv_send_failure_detaches_job() {
        // The helper drops the receiver, so the send fails.
        let m = machine("m", 8, 0);
        assert!(matches!(
            dispatch(&m, drv("test")),
            Err(MachineError::TrySend(mpsc::error::TrySendError::Closed(_)))
        ));
        assert!(m.jobs.read().is_empty());
    }

    fn reached(m: &Machine, free_fn: MachineFreeFn) -> Vec<CapacityLimit> {
        m.reached_limits(free_fn).map(|(limit, _)| limit).collect()
    }

    #[test]
    fn test_max_jobs_not_checked_for_dynamic() {
        let m = machine("full", 2, 2);
        assert_eq!(reached(&m, MachineFreeFn::Static), [CapacityLimit::MaxJobs]);
        assert_eq!(
            reached(&m, MachineFreeFn::DynamicWithMaxJobLimit),
            [CapacityLimit::MaxJobs]
        );
        assert!(reached(&m, MachineFreeFn::Dynamic).is_empty());
    }

    #[test]
    fn test_load1_is_fallback_when_no_psi() {
        let m = machine("loaded", 8, 0);
        m.stats.load1.store(5.0, Ordering::Relaxed);
        assert_eq!(reached(&m, MachineFreeFn::Dynamic), [CapacityLimit::Load1]);

        m.stats.pressure.store(Some(Arc::new(PressureState {
            cpu_some: Some(Pressure::default()),
            ..Default::default()
        })));
        assert!(reached(&m, MachineFreeFn::Dynamic).is_empty());
    }

    #[test]
    fn test_space_limit_reached_only_below_threshold() {
        let m = Machine {
            build_dir_avail_threshold: 10.0,
            ..Arc::unwrap_or_clone(machine("disk", 8, 0))
        };
        m.stats
            .build_dir_free_percent
            .store(10.0, Ordering::Relaxed);
        assert!(reached(&m, MachineFreeFn::Static).is_empty());

        m.stats.build_dir_free_percent.store(9.9, Ordering::Relaxed);
        assert_eq!(
            reached(&m, MachineFreeFn::Static),
            [CapacityLimit::BuildDirSpace]
        );
    }

    #[test]
    fn test_mem_and_io_pressure_need_cpu_psi() {
        let m = Machine {
            io_psi_threshold: Some(0.0),
            ..Arc::unwrap_or_clone(machine("psi", 8, 0))
        };
        let high = Some(Pressure {
            avg10: 1.0,
            ..Default::default()
        });
        let psi = |cpu_some| {
            Some(Arc::new(PressureState {
                cpu_some,
                mem_full: high,
                io_full: high,
                ..Default::default()
            }))
        };

        m.stats.pressure.store(psi(None));
        assert!(reached(&m, MachineFreeFn::Dynamic).is_empty());

        m.stats.pressure.store(psi(Some(Pressure::default())));
        assert_eq!(
            reached(&m, MachineFreeFn::Dynamic),
            [CapacityLimit::MemPressure, CapacityLimit::IoPressure]
        );
    }

    #[test]
    fn test_unchecked_limits_have_readings_but_never_block() {
        let m = machine("busy", 2, 2);
        m.stats.load1.store(5.0, Ordering::Relaxed);
        let readings: Vec<_> = m.limit_readings(MachineFreeFn::Dynamic).collect();
        let (_, max_jobs) = readings
            .iter()
            .find(|(limit, _)| *limit == CapacityLimit::MaxJobs)
            .unwrap();
        assert!(!max_jobs.checked);
        assert_eq!(reached(&m, MachineFreeFn::Dynamic), [CapacityLimit::Load1]);
    }

    #[test]
    fn test_serves_queue_only_excludes_reserved_mandatory_features() {
        let with = |features: &str| {
            let mut m = Arc::try_unwrap(machine(features, 1, 0)).unwrap();
            m.supported_features = smallvec::smallvec![features.to_owned()];
            m.mandatory_features = smallvec::smallvec![features.to_owned()];
            m
        };
        let reserved = ["ofborg".to_owned()];
        let untrusted = with("ofborg");
        assert!(untrusted.serves_queue(&reserved, &reserved));
        assert!(!untrusted.serves_queue(&[], &reserved));
        // Main steps may still require an unreserved mandatory feature.
        let benchmark = with("benchmark");
        assert!(benchmark.serves_queue(&[], &reserved));
        assert!(!benchmark.serves_queue(&reserved, &reserved));
    }

    #[test]
    fn test_least_loaded_tie_keeps_score_order() {
        let machines = [machine("first", 8, 1), machine("second", 8, 1)];
        assert_eq!(pick(&machines), "first");
    }
}
