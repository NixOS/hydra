use std::sync::Arc;

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("missing option: {0}")]
    MissingOption(&'static str),

    #[error("invalid option: {0}")]
    InvalidOption(&'static str),

    #[error("environment variable `{0}` is missing")]
    MissingEnvVar(&'static str),

    #[error("parsing Nix remote: {0}")]
    ParseNixStore(String),

    #[error(transparent)]
    MissingProgram(#[from] hydra_programs::Missing),

    #[error("reading configuration file")]
    Io(#[from] std::io::Error),

    #[error("reading token file")]
    TokenFile(#[source] std::io::Error),

    #[error("token file `{0}` is empty")]
    EmptyTokenFile(std::path::PathBuf),

    #[error("{context}")]
    Toml {
        context: String,
        #[source]
        source: toml::de::Error,
    },

    #[error("preparing configuration")]
    Prepare(#[source] Box<ConfigError>),
}

/// mTLS material the gRPC server needs. The binary builds this from its
/// CLI arguments; keeping it clap-free is what lets the library compile
/// without depending on argument parsing.
#[derive(Debug, Clone, Default)]
pub struct MtlsConfig {
    pub server_cert_path: Option<std::path::PathBuf>,
    pub server_key_path: Option<std::path::PathBuf>,
    pub client_ca_cert_path: Option<std::path::PathBuf>,
}

impl MtlsConfig {
    #[must_use]
    pub const fn enabled(&self) -> bool {
        self.server_cert_path.is_some()
            && self.server_key_path.is_some()
            && self.client_ca_cert_path.is_some()
    }

    #[must_use]
    pub const fn configured_correctly(&self) -> bool {
        self.enabled()
            || (self.server_cert_path.is_none()
                && self.server_key_path.is_none()
                && self.client_ca_cert_path.is_none())
    }

    #[tracing::instrument(skip(self), err)]
    pub async fn get(
        &self,
    ) -> Result<(tonic::transport::Certificate, tonic::transport::Identity), ConfigError> {
        let server_cert_path = self
            .server_cert_path
            .as_deref()
            .ok_or(ConfigError::MissingOption("server_cert_path"))?;
        let server_key_path = self
            .server_key_path
            .as_deref()
            .ok_or(ConfigError::MissingOption("server_key_path"))?;

        let client_ca_cert_path = self
            .client_ca_cert_path
            .as_deref()
            .ok_or(ConfigError::MissingOption("client_ca_cert_path"))?;
        let client_ca_cert = fs_err::tokio::read_to_string(client_ca_cert_path).await?;
        let client_ca_cert = tonic::transport::Certificate::from_pem(client_ca_cert);

        let server_cert = fs_err::tokio::read_to_string(server_cert_path).await?;
        let server_key = fs_err::tokio::read_to_string(server_key_path).await?;
        let server_identity = tonic::transport::Identity::from_pem(server_cert, server_key);
        Ok((client_ca_cert, server_identity))
    }
}

fn default_data_dir() -> std::path::PathBuf {
    "/tmp/hydra".into()
}

fn default_pg_socket_url() -> secrecy::SecretString {
    db::DEFAULT_LOCAL_URL.into()
}

const fn default_max_db_connections() -> u32 {
    128
}

const fn default_dispatch_trigger_timer_in_s() -> i64 {
    120
}

const fn default_queue_trigger_timer_in_s() -> i64 {
    -1
}

const fn default_max_tries() -> u32 {
    5
}

const fn default_retry_interval() -> u32 {
    60
}

const fn default_retry_backoff() -> f32 {
    3.0
}

const fn default_max_unsupported_time_in_s() -> i64 {
    120
}

const fn default_stop_queue_run_after_in_s() -> i64 {
    60
}

const fn default_max_concurrent_downloads() -> u32 {
    5
}

const fn default_concurrent_upload_limit() -> usize {
    5
}

const fn default_enable_fod_checker() -> bool {
    false
}

const fn default_upload_local_outputs() -> bool {
    true
}

const fn default_max_silent_time() -> i32 {
    3600
}

const fn default_build_timeout() -> i32 {
    36000
}

const fn default_max_log_size() -> u64 {
    64 << 20 // 64 MiB
}

const fn default_presence_cache_ttl_in_s() -> u64 {
    // Long TTL, okay for cache.nixos.org but probably not in general
    60 * 24 * 60 * 60 // 60 days
}

#[derive(Debug, Default, serde::Deserialize, Copy, Clone, PartialEq, Eq)]
pub enum MachineSortFn {
    SpeedFactorOnly,
    CpuCoreCountWithSpeedFactor,
    #[default]
    BogomipsWithSpeedFactor,
}

#[derive(Debug, Default, serde::Deserialize, Copy, Clone, PartialEq, Eq)]
pub enum MachineFreeFn {
    Dynamic,
    DynamicWithMaxJobLimit,
    #[default]
    Static,
}

#[derive(Debug, Default, serde::Deserialize, Copy, Clone, PartialEq, Eq)]
pub enum StepSortFn {
    Legacy,
    #[default]
    WithRdeps,
    WithCriticalPath,
}

/// Overflow S3 store.
/// Steps referenced only by the listed jobsets,
/// upload there instead of the default store.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
pub struct OverflowStore {
    pub store: String,
    pub jobsets: Vec<String>,
}

impl OverflowStore {
    fn validate(&self) -> Result<(), ConfigError> {
        if !self.store.starts_with("s3://") {
            return Err(ConfigError::InvalidOption(
                "overflowStore.store must be an s3:// store URI",
            ));
        }
        Ok(())
    }
}

/// Main configuration of the application
#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::struct_excessive_bools)]
struct AppConfig {
    #[serde(default = "default_data_dir")]
    hydra_data_dir: std::path::PathBuf,

    #[serde(default = "default_pg_socket_url")]
    db_url: secrecy::SecretString,

    #[serde(default = "default_max_db_connections")]
    max_db_connections: u32,

    #[serde(default)]
    machine_sort_fn: MachineSortFn,

    #[serde(default)]
    machine_free_fn: MachineFreeFn,

    #[serde(default)]
    step_sort_fn: StepSortFn,

    // setting this to -1, will disable the timer
    #[serde(default = "default_dispatch_trigger_timer_in_s")]
    dispatch_trigger_timer_in_s: i64,

    // setting this to -1, will disable the timer
    #[serde(default = "default_queue_trigger_timer_in_s")]
    queue_trigger_timer_in_s: i64,

    #[serde(default)]
    remote_store_addr: Vec<String>,

    #[serde(default)]
    use_substitutes: bool,

    roots_dir: Option<std::path::PathBuf>,

    #[serde(default = "default_max_tries")]
    max_retries: u32,

    #[serde(default = "default_retry_interval")]
    retry_interval: u32,

    #[serde(default = "default_retry_backoff")]
    retry_backoff: f32,

    #[serde(default = "default_max_unsupported_time_in_s")]
    max_unsupported_time_in_s: i64,

    #[serde(default = "default_stop_queue_run_after_in_s")]
    stop_queue_run_after_in_s: i64,

    #[serde(default = "default_max_concurrent_downloads")]
    max_concurrent_downloads: u32,

    #[serde(default = "default_concurrent_upload_limit")]
    concurrent_upload_limit: usize,

    token_paths: Option<Vec<std::path::PathBuf>>,

    #[serde(default = "default_enable_fod_checker")]
    enable_fod_checker: bool,

    #[serde(default)]
    use_presigned_uploads: bool,

    // Whether outputs missing from the remote store, but valid in the local one, are
    // uploaded from there instead of built.
    #[serde(default = "default_upload_local_outputs")]
    upload_local_outputs: bool,

    // Per-output NAR size limit in bytes; builds whose output exceeds it fail
    // with NarSizeLimitExceeded. 0 (default) disables the check.
    #[serde(default)]
    max_output_size: u64,

    // Default maximum silent time in seconds for builds without
    // meta.maxSilent. Also used as a floor for dependency-only steps.
    #[serde(default = "default_max_silent_time")]
    max_silent_time: i32,

    // Default build timeout in seconds for builds without meta.timeout.
    // Also used as a floor for dependency-only steps.
    #[serde(default = "default_build_timeout")]
    build_timeout: i32,

    // Maximum build log size in bytes before a build fails with
    // LogLimitExceeded.
    #[serde(default = "default_max_log_size")]
    max_log_size: u64,

    #[serde(default)]
    forced_substituters: Vec<String>,

    overflow_store: Option<OverflowStore>,

    // How long a narinfo seen in a remote store is trusted without another HEAD.
    // The queue runner won't upload a path again within this window, even if the store deleted it.
    #[serde(default = "default_presence_cache_ttl_in_s")]
    presence_cache_ttl_in_s: u64,

    #[serde(default)]
    ofborg: Option<OfborgConfig>,
}

/// Builds of this jobset are scheduled through the ofborg queue.
#[derive(Debug, serde::Deserialize, Clone, Copy)]
#[serde(deny_unknown_fields)]
#[serde(rename_all = "camelCase")]
pub struct OfborgConfig {
    pub jobset_id: i32,
}

/// A token entry with optional feature restrictions.
/// If `allowed_supported_features` or `allowed_mandatory_features` is `None`,
/// the token is unrestricted for that category (full access).
/// If `Some(vec![])`, no features of that category are allowed.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
pub struct TokenEntry {
    pub token: String,
    #[serde(default)]
    pub allowed_supported_features: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_mandatory_features: Option<Vec<String>>,
    #[serde(default)]
    pub allow_build_injection: bool,
}

/// Prepared configuration of the application
#[derive(Debug)]
#[allow(clippy::struct_excessive_bools)]
pub struct PreparedApp {
    #[allow(dead_code)]
    hydra_data_dir: std::path::PathBuf,
    hydra_log_dir: std::path::PathBuf,
    lockfile: std::path::PathBuf,
    pub db_url: secrecy::SecretString,
    max_db_connections: u32,
    pub machine_sort_fn: MachineSortFn,
    machine_free_fn: MachineFreeFn,
    pub step_sort_fn: StepSortFn,
    dispatch_trigger_timer: Option<tokio::time::Duration>,
    queue_trigger_timer: Option<tokio::time::Duration>,
    pub remote_store_addr: Vec<String>,
    use_substitutes: bool,
    roots_dir: std::path::PathBuf,
    max_retries: u32,
    retry_interval: f32,
    retry_backoff: f32,
    max_unsupported_time: jiff::SignedDuration,
    stop_queue_run_after: Option<jiff::SignedDuration>,
    pub max_concurrent_downloads: u32,
    concurrent_upload_limit: usize,
    token_list: Option<Vec<TokenEntry>>,
    pub enable_fod_checker: bool,
    pub use_presigned_uploads: bool,
    pub upload_local_outputs: bool,
    pub max_output_size: u64,
    pub max_silent_time: i32,
    pub build_timeout: i32,
    pub max_log_size: u64,
    pub forced_substituters: Vec<String>,
    pub overflow_store: Option<OverflowStore>,
    pub presence_cache_ttl: std::time::Duration,
    ofborg: Option<OfborgConfig>,
}

impl TryFrom<AppConfig> for PreparedApp {
    type Error = ConfigError;

    fn try_from(val: AppConfig) -> Result<Self, Self::Error> {
        let remote_store_addr = val
            .remote_store_addr
            .into_iter()
            .filter(|v| {
                v.starts_with("file://")
                    || v.starts_with("https://")
                    || v.starts_with("s3://")
                    || v.starts_with("ssh://")
                    || v.starts_with('/')
            })
            .collect();

        let logname =
            std::env::var("LOGNAME").map_err(|_| ConfigError::MissingEnvVar("LOGNAME"))?;
        let nix_remote =
            daemon_client_utils::parse_nix_remote().map_err(ConfigError::ParseNixStore)?;
        let roots_dir = val
            .roots_dir
            .unwrap_or_else(|| nix_remote.default_roots_dir(&logname));
        fs_err::create_dir_all(&roots_dir)?;

        let hydra_log_dir = val.hydra_data_dir.join("build-logs");
        let lockfile = val.hydra_data_dir.join("queue-runner/lock");

        if let Some(overflow) = &val.overflow_store {
            overflow.validate()?;
        }

        let token_list = load_token_list(val.token_paths.as_deref())?;

        Ok(Self {
            hydra_data_dir: val.hydra_data_dir,
            hydra_log_dir,
            lockfile,
            db_url: std::env::var(db::URL_ENV_VAR)
                .map(secrecy::SecretString::from)
                .unwrap_or(val.db_url),
            max_db_connections: val.max_db_connections,
            machine_sort_fn: val.machine_sort_fn,
            machine_free_fn: val.machine_free_fn,
            step_sort_fn: val.step_sort_fn,
            dispatch_trigger_timer: u64::try_from(val.dispatch_trigger_timer_in_s)
                .ok()
                .and_then(|v| {
                    if v == 0 {
                        None
                    } else {
                        Some(tokio::time::Duration::from_secs(v))
                    }
                }),
            queue_trigger_timer: u64::try_from(val.queue_trigger_timer_in_s)
                .ok()
                .and_then(|v| {
                    if v == 0 {
                        None
                    } else {
                        Some(tokio::time::Duration::from_secs(v))
                    }
                }),
            remote_store_addr,
            use_substitutes: val.use_substitutes,
            roots_dir,
            max_retries: val.max_retries,
            #[allow(clippy::cast_precision_loss)]
            retry_interval: val.retry_interval as f32,
            retry_backoff: val.retry_backoff,
            max_unsupported_time: jiff::SignedDuration::from_secs(val.max_unsupported_time_in_s),
            stop_queue_run_after: if val.stop_queue_run_after_in_s <= 0 {
                None
            } else {
                Some(jiff::SignedDuration::from_secs(
                    val.stop_queue_run_after_in_s,
                ))
            },
            max_concurrent_downloads: val.max_concurrent_downloads,
            concurrent_upload_limit: val.concurrent_upload_limit,
            token_list,
            enable_fod_checker: val.enable_fod_checker,
            use_presigned_uploads: val.use_presigned_uploads,
            upload_local_outputs: val.upload_local_outputs,
            max_output_size: val.max_output_size,
            max_silent_time: val.max_silent_time,
            build_timeout: val.build_timeout,
            max_log_size: val.max_log_size,
            forced_substituters: val.forced_substituters,
            overflow_store: val.overflow_store,
            presence_cache_ttl: std::time::Duration::from_secs(val.presence_cache_ttl_in_s),
            ofborg: val.ofborg,
        })
    }
}

/// Reads the configured gRPC auth tokens.
///
/// A token file is either a TOML [`TokenEntry`] or a plain-text token.
///
/// Fails closed: if token paths are configured, every file must be readable
/// and non-empty. A broken token file must never silently disable authentication.
fn load_token_list(
    paths: Option<&[std::path::PathBuf]>,
) -> Result<Option<Vec<TokenEntry>>, ConfigError> {
    let Some(paths) = paths else {
        return Ok(None);
    };
    paths
        .iter()
        .map(|p| {
            let content = fs_err::read_to_string(p).map_err(ConfigError::TokenFile)?;
            let entry = toml::from_str::<TokenEntry>(&content).unwrap_or_else(|_| TokenEntry {
                token: content.trim().to_owned(),
                allowed_supported_features: None,
                allowed_mandatory_features: None,
                allow_build_injection: false,
            });
            if entry.token.trim().is_empty() {
                return Err(ConfigError::EmptyTokenFile(p.clone()));
            }
            Ok(entry)
        })
        .collect::<Result<_, _>>()
        .map(Some)
}

fn error_chain(e: &dyn std::error::Error) -> String {
    std::iter::successors(Some(e), |e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// Loads the config from specified path
#[tracing::instrument(err)]
fn load_config(filepath: &str) -> Result<PreparedApp, ConfigError> {
    tracing::info!("Trying to loading file: {filepath}");
    let toml: AppConfig = if let Ok(content) = fs_err::read_to_string(filepath) {
        toml::from_str(&content).map_err(|source| ConfigError::Toml {
            context: format!("loading config from '{filepath}'"),
            source,
        })?
    } else {
        tracing::warn!("no config file found! Using default config");
        toml::from_str("").map_err(|source| ConfigError::Toml {
            context: "parsing empty string as config".to_owned(),
            source,
        })?
    };
    tracing::info!("Loaded config: {toml:?}");

    toml.try_into()
        .map_err(|e| ConfigError::Prepare(Box::new(e)))
}

#[derive(Debug, Clone)]
pub struct App {
    inner: Arc<arc_swap::ArcSwap<PreparedApp>>,
}

impl App {
    #[tracing::instrument(err)]
    pub fn init(filepath: &str) -> Result<Self, ConfigError> {
        Ok(Self {
            inner: Arc::new(arc_swap::ArcSwap::from(Arc::new(load_config(filepath)?))),
        })
    }

    fn swap_inner(&self, new_val: PreparedApp) {
        self.inner.store(Arc::new(new_val));
    }

    #[must_use]
    pub fn get_hydra_data_dir(&self) -> std::path::PathBuf {
        let inner = self.inner.load();
        inner.hydra_data_dir.clone()
    }

    #[must_use]
    pub fn get_hydra_log_dir(&self) -> std::path::PathBuf {
        let inner = self.inner.load();
        inner.hydra_log_dir.clone()
    }

    #[must_use]
    pub fn get_lockfile(&self) -> std::path::PathBuf {
        let inner = self.inner.load();
        inner.lockfile.clone()
    }

    #[must_use]
    pub fn get_db_url(&self) -> secrecy::SecretString {
        let inner = self.inner.load();
        inner.db_url.clone()
    }

    #[must_use]
    pub fn get_max_db_connections(&self) -> u32 {
        let inner = self.inner.load();
        inner.max_db_connections
    }

    #[must_use]
    pub fn get_machine_sort_fn(&self) -> MachineSortFn {
        let inner = self.inner.load();
        inner.machine_sort_fn
    }

    #[must_use]
    pub fn get_machine_free_fn(&self) -> MachineFreeFn {
        let inner = self.inner.load();
        inner.machine_free_fn
    }

    #[must_use]
    pub fn get_step_sort_fn(&self) -> StepSortFn {
        let inner = self.inner.load();
        inner.step_sort_fn
    }

    #[must_use]
    pub fn use_presigned_uploads(&self) -> bool {
        let inner = self.inner.load();
        inner.use_presigned_uploads
    }

    #[must_use]
    pub fn upload_local_outputs(&self) -> bool {
        let inner = self.inner.load();
        inner.upload_local_outputs
    }

    #[must_use]
    pub fn max_output_size(&self) -> u64 {
        let inner = self.inner.load();
        inner.max_output_size
    }

    #[must_use]
    pub fn max_silent_time(&self) -> i32 {
        let inner = self.inner.load();
        inner.max_silent_time
    }

    #[must_use]
    pub fn build_timeout(&self) -> i32 {
        let inner = self.inner.load();
        inner.build_timeout
    }

    #[must_use]
    pub fn max_log_size(&self) -> u64 {
        let inner = self.inner.load();
        inner.max_log_size
    }

    #[must_use]
    pub fn get_dispatch_trigger_timer(&self) -> Option<tokio::time::Duration> {
        let inner = self.inner.load();
        inner.dispatch_trigger_timer
    }

    #[must_use]
    pub fn get_queue_trigger_timer(&self) -> Option<tokio::time::Duration> {
        let inner = self.inner.load();
        inner.queue_trigger_timer
    }

    #[must_use]
    pub fn get_remote_store_addrs(&self) -> Vec<String> {
        let inner = self.inner.load();
        inner.remote_store_addr.clone()
    }

    #[must_use]
    pub fn get_presence_cache_ttl(&self) -> std::time::Duration {
        let inner = self.inner.load();
        inner.presence_cache_ttl
    }

    #[must_use]
    pub fn get_use_substitutes(&self) -> bool {
        let inner = self.inner.load();
        inner.use_substitutes
    }

    #[must_use]
    pub fn get_roots_dir(&self) -> std::path::PathBuf {
        let inner = self.inner.load();
        inner.roots_dir.clone()
    }

    #[must_use]
    pub fn get_retry(&self) -> (u32, f32, f32) {
        let inner = self.inner.load();
        (inner.max_retries, inner.retry_interval, inner.retry_backoff)
    }

    #[must_use]
    pub fn get_max_unsupported_time(&self) -> jiff::SignedDuration {
        let inner = self.inner.load();
        inner.max_unsupported_time
    }

    #[must_use]
    pub fn get_stop_queue_run_after(&self) -> Option<jiff::SignedDuration> {
        let inner = self.inner.load();
        inner.stop_queue_run_after
    }

    #[must_use]
    pub fn get_max_concurrent_downloads(&self) -> u32 {
        let inner = self.inner.load();
        inner.max_concurrent_downloads
    }

    #[must_use]
    pub fn get_concurrent_upload_limit(&self) -> usize {
        let inner = self.inner.load();
        inner.concurrent_upload_limit
    }

    #[must_use]
    pub fn has_token_list(&self) -> bool {
        let inner = self.inner.load();
        inner.token_list.is_some()
    }

    #[must_use]
    pub fn find_token_entry(&self, token: &str) -> Option<TokenEntry> {
        let inner = self.inner.load();
        inner
            .token_list
            .as_ref()
            .and_then(|l| l.iter().find(|t| t.token == token).cloned())
    }

    #[must_use]
    pub fn check_if_contains_token(&self, token: &str) -> bool {
        self.find_token_entry(token).is_some()
    }

    #[must_use]
    pub fn get_enable_fod_checker(&self) -> bool {
        let inner = self.inner.load();
        inner.enable_fod_checker
    }

    #[must_use]
    pub fn get_ofborg_config(&self) -> Option<OfborgConfig> {
        self.inner.load().ofborg
    }

    #[must_use]
    pub fn is_ofborg_jobset(&self, jobset_id: i32) -> bool {
        self.get_ofborg_config()
            .is_some_and(|c| c.jobset_id == jobset_id)
    }

    /// Queues in use: ofborg only when it is configured.
    pub fn queue_types(&self) -> impl Iterator<Item = crate::state::QueueType> {
        let ofborg = self.get_ofborg_config().is_some();
        crate::state::QueueType::ALL
            .into_iter()
            .filter(move |t| ofborg || *t == crate::state::QueueType::Main)
    }

    #[must_use]
    pub fn get_forced_substituters(&self) -> Vec<String> {
        let inner = self.inner.load();
        inner.forced_substituters.clone()
    }

    #[must_use]
    pub fn get_overflow_store(&self) -> Option<OverflowStore> {
        let inner = self.inner.load();
        inner.overflow_store.clone()
    }
}

pub async fn reload(current_config: &App, filepath: &str, state: &Arc<crate::state::State>) {
    let new_config = match load_config(filepath) {
        Ok(c) => c,
        Err(e) => {
            tracing::warn!("Failed to load new config: {}", error_chain(&e));
            let _notify = sd_notify::notify(&[
                sd_notify::NotifyState::Status("Reload failed"),
                sd_notify::NotifyState::Errno(1),
            ]);

            return;
        }
    };

    if let Err(e) = state.reload_config_callback(&new_config).await {
        tracing::error!("Config reload failed with {e}");
        let _notify = sd_notify::notify(&[
            sd_notify::NotifyState::Status("Configuration reloaded failed - Running"),
            sd_notify::NotifyState::Errno(1),
        ]);
        return;
    }

    current_config.swap_inner(new_config);
    let _notify = sd_notify::notify(&[
        sd_notify::NotifyState::Status("Configuration reloaded - Running"),
        sd_notify::NotifyState::Ready,
    ]);
}

#[cfg(test)]
mod tests {
    use super::{ConfigError, error_chain, load_token_list};

    fn write_token(dir: &tempfile::TempDir, name: &str, content: &str) -> std::path::PathBuf {
        let path = dir.path().join(name);
        fs_err::write(&path, content).unwrap();
        path
    }

    #[test]
    fn no_token_paths_disables_auth() {
        assert!(load_token_list(None).unwrap().is_none());
    }

    #[test]
    fn empty_token_paths_rejects_everything() {
        assert_eq!(load_token_list(Some(&[])).unwrap(), Some(vec![]));
    }

    #[test]
    fn reads_and_trims_all_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [
            write_token(&dir, "a", "token-a\n"),
            write_token(&dir, "b", "  token-b  "),
        ];
        let tokens: Vec<_> = load_token_list(Some(&paths))
            .unwrap()
            .unwrap()
            .into_iter()
            .map(|e| e.token)
            .collect();
        assert_eq!(tokens, ["token-a", "token-b"]);
    }

    #[test]
    fn reads_toml_token_entries() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [write_token(
            &dir,
            "a",
            "token = \"token-a\"\nallowed_supported_features = [\"kvm\"]\n",
        )];
        assert_eq!(
            load_token_list(Some(&paths)).unwrap(),
            Some(vec![super::TokenEntry {
                token: "token-a".to_owned(),
                allowed_supported_features: Some(vec!["kvm".to_owned()]),
                allowed_mandatory_features: None,
                allow_build_injection: false,
            }])
        );
    }

    #[test]
    fn missing_token_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let paths = [
            write_token(&dir, "a", "token-a"),
            dir.path().join("does-not-exist"),
            write_token(&dir, "c", "token-c"),
        ];
        assert!(matches!(
            load_token_list(Some(&paths)),
            Err(ConfigError::TokenFile(_))
        ));
    }

    #[test]
    fn error_chain_names_the_token_file() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let err = ConfigError::Prepare(Box::new(
            load_token_list(Some(std::slice::from_ref(&missing))).unwrap_err(),
        ));
        let msg = error_chain(&err);
        assert!(
            msg.starts_with("preparing configuration: reading token file: "),
            "{msg}"
        );
        assert!(msg.contains(&missing.display().to_string()), "{msg}");
    }

    #[test]
    fn local_outputs_are_uploaded_unless_turned_off() {
        let on: super::AppConfig = toml::from_str("").unwrap();
        assert!(on.upload_local_outputs);
        let off: super::AppConfig = toml::from_str("uploadLocalOutputs = false").unwrap();
        assert!(!off.upload_local_outputs);
    }

    #[test]
    fn presence_cache_ttl_is_configurable() {
        let set: super::AppConfig = toml::from_str("presenceCacheTtlInS = 3600").unwrap();
        assert_eq!(set.presence_cache_ttl_in_s, 3600);
    }

    #[test]
    fn empty_token_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let empty = write_token(&dir, "empty", " \n\t\n");
        let paths = [write_token(&dir, "a", "token-a"), empty.clone()];
        assert!(matches!(
            load_token_list(Some(&paths)),
            Err(ConfigError::EmptyTokenFile(p)) if p == empty
        ));
    }
}
