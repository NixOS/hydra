use std::sync::Arc;

use backon::ExponentialBuilder;
use backon::Retryable as _;
use harmonia_file_core::{FileSystemObject, FileTree};
use harmonia_store_path::StorePath;

/// Build ids under `lib/debug/.build-id/<xx>/<rest>.debug` in a NAR listing,
/// as `<xx><rest>`, matching the `debuginfo/<build-id>` object keys.
fn listing_debug_build_ids<C>(tree: &FileTree<C>) -> Vec<String> {
    fn dir<'a, C>(tree: &'a FileTree<C>, name: &str) -> Option<&'a FileTree<C>> {
        match &tree.0 {
            FileSystemObject::Directory(d) => d.entries.get(name).map(AsRef::as_ref),
            _ => None,
        }
    }
    let Some(build_id_dir) = dir(tree, "lib")
        .and_then(|t| dir(t, "debug"))
        .and_then(|t| dir(t, ".build-id"))
    else {
        return Vec::new();
    };
    let FileSystemObject::Directory(prefixes) = &build_id_dir.0 else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for (prefix, entry) in &prefixes.entries {
        let FileSystemObject::Directory(files) = &entry.as_ref().0 else {
            continue;
        };
        for name in files.entries.keys() {
            if let Some(rest) = name.strip_suffix(".debug") {
                ids.push(format!("{prefix}{rest}"));
            }
        }
    }
    ids
}

/// Open a build log as plain text. If hydra-notify's `CompressLog` plugin
/// already replaced it with a `.bz2` or `.zst` file, decompress that instead.
/// Returns `None` if no log file exists.
async fn open_build_log(
    path: &std::path::Path,
) -> std::io::Result<Option<Box<dyn tokio::io::AsyncBufRead + Unpin + Send>>> {
    use binary_cache::Compression;
    use tokio::io::BufReader;

    // Try the plain file first. `bzip2` and `zstd --rm` delete it only after
    // the compressed file is complete.
    for (ext, compression) in [
        ("", Compression::None),
        ("bz2", Compression::Bzip2),
        ("zst", Compression::Zstd),
    ] {
        match fs_err::tokio::File::open(path.with_added_extension(ext)).await {
            Ok(f) => {
                let decoded = compression.get_decompression_fn()(BufReader::new(f));
                return Ok(Some(Box::new(BufReader::new(decoded))));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    Ok(None)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum UploaderError {
    #[error("uploader state I/O")]
    Io(#[from] std::io::Error),
    #[error("(de)serializing uploader state")]
    Json(#[from] serde_json::Error),
    #[error(transparent)]
    Cache(#[from] binary_cache::CacheError),
}

#[allow(clippy::unnecessary_wraps)]
fn deserialize_with_new_v4<'de, D>(_: D) -> Result<uuid::Uuid, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(uuid::Uuid::new_v4())
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct Message {
    #[serde(skip_serializing, deserialize_with = "deserialize_with_new_v4")]
    id: uuid::Uuid,
    store_paths: Arc<Vec<StorePath>>,
    log_remote_path: Arc<String>,
    log_local_path: Arc<std::path::PathBuf>,
    /// Upload to the overflow store instead of the default stores.
    #[serde(default)]
    use_overflow: bool,
    /// Drv path to report on the completion channel once the upload was
    /// attempted. Set for steps whose finished flag is gated on the upload.
    #[serde(default)]
    notify_drv: Option<StorePath>,
}

/// Copy of a closure from the overflow store into the default store.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct CopyMessage {
    store_paths: Vec<StorePath>,
    log_remote_path: String,
    /// Build trace entry keys to copy alongside, best effort.
    build_trace_entry_keys: Vec<String>,
    /// Drv path to report on the completion channel once the copy was
    /// attempted. Set for steps whose finished flag is gated on the copy.
    notify_drv: Option<StorePath>,
}

#[derive(Debug)]
pub struct Uploader {
    queue: super::InspectableChannel<Message>,
    current_tasks: parking_lot::RwLock<Vec<Message>>,
    copy_queue: super::InspectableChannel<CopyMessage>,
    completion_tx: tokio::sync::mpsc::UnboundedSender<StorePath>,

    state_file_path: std::path::PathBuf,
    copy_state_file_path: std::path::PathBuf,
}

impl Uploader {
    pub async fn new(
        state_file_path: std::path::PathBuf,
        completion_tx: tokio::sync::mpsc::UnboundedSender<StorePath>,
    ) -> Self {
        let copy_state_file_path = state_file_path.with_file_name("copier_state.json");
        let uploader = Self {
            queue: super::InspectableChannel::with_capacity(1000),
            current_tasks: parking_lot::RwLock::new(Vec::with_capacity(10)),
            copy_queue: super::InspectableChannel::with_capacity(1000),
            completion_tx,
            state_file_path,
            copy_state_file_path,
        };

        if let Err(e) = uploader.load_state().await {
            tracing::warn!(
                "Failed to load uploader state from {}: {}",
                uploader.state_file_path.display(),
                e
            );
        }
        if let Err(e) = uploader.load_copy_state().await {
            tracing::warn!(
                "Failed to load copier state from {}: {}",
                uploader.copy_state_file_path.display(),
                e
            );
        }

        uploader
    }

    async fn save_state(&self) -> Result<(), UploaderError> {
        let mut queue = self.queue.inspect();
        queue.extend(self.current_tasks.read().iter().cloned());
        let json = serde_json::to_string(&queue)?;
        fs_err::tokio::write(&self.state_file_path, json).await?;
        tracing::debug!("Saved uploader state to {}", self.state_file_path.display());
        Ok(())
    }

    async fn load_state(&self) -> Result<(), UploaderError> {
        if !self.state_file_path.exists() {
            tracing::info!(
                "Uploader state file {} does not exist, starting with empty queue",
                self.state_file_path.display()
            );
            return Ok(());
        }

        let content = fs_err::tokio::read_to_string(&self.state_file_path).await?;
        self.queue.load_vec_into(serde_json::from_str(&content)?);
        tracing::info!(
            "Loaded uploader state from {} with {} items",
            self.state_file_path.display(),
            self.queue.len()
        );
        Ok(())
    }

    async fn save_copy_state(&self) -> Result<(), UploaderError> {
        let json = serde_json::to_string(&self.copy_queue.inspect())?;
        fs_err::tokio::write(&self.copy_state_file_path, json).await?;
        Ok(())
    }

    async fn load_copy_state(&self) -> Result<(), UploaderError> {
        if !self.copy_state_file_path.exists() {
            return Ok(());
        }
        let content = fs_err::tokio::read_to_string(&self.copy_state_file_path).await?;
        self.copy_queue
            .load_vec_into(serde_json::from_str(&content)?);
        tracing::info!(
            "Loaded {} pending copies from {}",
            self.copy_queue.len(),
            self.copy_state_file_path.display()
        );
        Ok(())
    }

    #[tracing::instrument(
        skip(self, store_paths, build_trace_entry_keys, notify_drv),
        fields(paths=store_paths.len(), notify_drv=notify_drv.as_ref().map(tracing::field::display))
    )]
    pub async fn schedule_copy(
        &self,
        store_paths: Vec<StorePath>,
        log_remote_path: String,
        build_trace_entry_keys: Vec<String>,
        notify_drv: Option<StorePath>,
    ) {
        tracing::info!("Scheduling copy from overflow store: {store_paths:?}");
        self.copy_queue.send(CopyMessage {
            store_paths,
            log_remote_path,
            build_trace_entry_keys,
            notify_drv,
        });
        let _ = self.save_copy_state().await;
    }

    /// Process one queued overflow→default copy: the closure of its store
    /// paths, the build log and any build trace entries. Returns `None` when the
    /// queue is empty, otherwise whether all objects were copied.
    pub async fn copy_once(
        &self,
        source: &binary_cache::S3BinaryCacheClient,
        dest: &binary_cache::S3BinaryCacheClient,
    ) -> Option<bool> {
        let msg = self.copy_queue.recv().await?;
        let mut ok = true;
        let mut queue: Vec<StorePath> = msg.store_paths.clone();
        let mut seen: hashbrown::HashSet<StorePath> = queue.iter().cloned().collect();

        while let Some(path) = queue.pop() {
            match self.copy_store_path(source, dest, &path).await {
                Ok(Some(references)) => {
                    for r in references {
                        if seen.insert(r.clone()) {
                            queue.push(r);
                        }
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::error!("failed to copy {path} from overflow store: {e:#}");
                    ok = false;
                }
            }
        }

        for key in std::iter::once(&msg.log_remote_path)
            .chain(msg.build_trace_entry_keys.iter())
            .map(String::as_str)
        {
            if let Err(e) = dest.copy_object_from(source, key).await {
                tracing::error!("failed to copy {key} from overflow store: {e:#}");
                ok = false;
            }
        }

        if let Some(drv) = &msg.notify_drv {
            // Reported even on failure: the gated step then finishes anyway
            // and dependents fall back to substituting or rebuilding.
            let _ = self.completion_tx.send(drv.clone());
        }
        let _ = self.save_copy_state().await;
        Some(ok)
    }

    /// Copy one store path's objects (NAR, listing, debug-info links, narinfo
    /// last). Returns its references for closure traversal, or `None` when the
    /// destination already has it or the source does not.
    async fn copy_store_path(
        &self,
        source: &binary_cache::S3BinaryCacheClient,
        dest: &binary_cache::S3BinaryCacheClient,
        path: &StorePath,
    ) -> Result<Option<Vec<StorePath>>, UploaderError> {
        if dest.download_narinfo(path).await?.is_some() {
            return Ok(None);
        }
        let Some(narinfo) = source.download_narinfo(path).await? else {
            tracing::warn!("{path} is missing from the overflow store, skipping copy");
            return Ok(None);
        };

        if let Some(nar_url) = &narinfo.info.url {
            dest.copy_object_from(source, nar_url).await?;
        }
        dest.copy_object_from(source, &binary_cache::get_ls_path(&narinfo))
            .await?;
        if dest.cfg.write_debug_info
            && let Some(listing) = source.download_listing(path).await?
        {
            for build_id in listing_debug_build_ids(&listing) {
                dest.copy_object_from(source, &format!("debuginfo/{build_id}"))
                    .await?;
            }
        }
        dest.copy_object_from(source, &format!("{}.narinfo", path.hash()))
            .await?;

        Ok(Some(narinfo.info.info.references.iter().cloned().collect()))
    }

    #[tracing::instrument(
        skip(self, store_paths, notify_drv),
        fields(paths=store_paths.len(), notify_drv=notify_drv.as_ref().map(tracing::field::display))
    )]
    pub async fn schedule_upload(
        &self,
        store_paths: Vec<StorePath>,
        log_remote_path: String,
        log_local_path: std::path::PathBuf,
        use_overflow: bool,
        notify_drv: Option<StorePath>,
    ) {
        tracing::info!("Scheduling new path upload: {:?}", store_paths);
        self.queue.send(Message {
            id: uuid::Uuid::new_v4(),
            store_paths: Arc::new(store_paths),
            log_remote_path: Arc::new(log_remote_path),
            log_local_path: Arc::new(log_local_path),
            use_overflow,
            notify_drv,
        });
        let _ = self.save_state().await;
    }

    #[tracing::instrument(
        skip(self, store, local_store, remote_stores, overflow_store, msg),
        fields(id=%msg.id, paths=msg.store_paths.len(), notify_drv=msg.notify_drv.as_ref().map(tracing::field::display))
    )]
    async fn upload_msg(
        &self,
        store: daemon_client_utils::DaemonStoreReader,
        local_store: daemon_client_utils::DaemonConnector,
        remote_stores: Vec<binary_cache::S3BinaryCacheClient>,
        overflow_store: Option<binary_cache::S3BinaryCacheClient>,
        msg: Message,
    ) {
        self.upload_msg_inner(store, local_store, remote_stores, overflow_store, &msg)
            .await;
        if let Some(drv) = &msg.notify_drv {
            // Reported even when the upload failed: the gated step then
            // finishes anyway and dependents fall back to substituting the
            // inputs themselves, instead of hanging forever.
            let _ = self.completion_tx.send(drv.clone());
        }
    }

    #[tracing::instrument(skip_all)]
    async fn upload_msg_inner(
        &self,
        store: daemon_client_utils::DaemonStoreReader,
        local_store: daemon_client_utils::DaemonConnector,
        remote_stores: Vec<binary_cache::S3BinaryCacheClient>,
        overflow_store: Option<binary_cache::S3BinaryCacheClient>,
        msg: &Message,
    ) {
        tracing::info!("Start uploading {} paths", msg.store_paths.len());

        // Overflow-only steps upload to the overflow store.
        let remote_stores = match overflow_store {
            Some(overflow) if msg.use_overflow => vec![overflow],
            _ => remote_stores,
        };

        let closure = if msg.store_paths.is_empty() {
            Vec::new()
        } else {
            match store.query_closure_infos(msg.store_paths.to_vec()).await {
                Ok(c) => c,
                Err(e) => {
                    tracing::error!("Failed to query requisites: {e}");
                    return;
                }
            }
        };
        tracing::info!(
            "{} paths results in {} paths_to_copy",
            msg.store_paths.len(),
            closure.len()
        );

        let store_dir = local_store.store_dir().clone();
        for remote_store in remote_stores {
            if let Err(e) = Self::upload_to_store(&remote_store, &store_dir, msg, &closure).await {
                // Non-fatal: per-store failure shouldn't block other
                // stores. Outputs remain in the local store.
                tracing::error!(
                    "Failed to upload to {}: {e:#}",
                    remote_store.cfg.client_config.bucket,
                );
            }
        }

        tracing::info!(
            "Finished attempting to upload {} paths to remotes stores",
            msg.store_paths.len()
        );
    }

    /// Upload log + NARs to a single remote store. Returns `Err` if
    /// anything goes wrong (after retries).
    async fn upload_to_store(
        remote_store: &binary_cache::S3BinaryCacheClient,
        store_dir: &harmonia_store_path::StoreDir,
        msg: &Message,
        closure: &[harmonia_store_path_info::ValidPathInfo],
    ) -> Result<(), UploaderError> {
        // Steps that did not run here (substituted paths, builds finished
        // before a restart) have no log file. A missing log must not block
        // the NAR upload.
        let uploaded = (|| async {
            let Some(reader) = open_build_log(&msg.log_local_path).await? else {
                return Ok(false);
            };
            remote_store
                .upsert_file_stream(&msg.log_remote_path, reader, "text/plain; charset=utf-8")
                .await?;
            Ok::<bool, UploaderError>(true)
        })
        .retry(
            ExponentialBuilder::default()
                .with_max_delay(std::time::Duration::from_secs(30))
                .with_max_times(3),
        )
        .await?;
        if !uploaded {
            tracing::warn!(
                "no build log at {}, skipping log upload",
                msg.log_local_path.display()
            );
        }

        // Copy NARs
        let missing_paths: hashbrown::HashSet<StorePath> = remote_store
            .query_missing_paths(closure.iter().map(|vpi| vpi.path.clone()).collect())
            .await
            .into_iter()
            .collect();
        let paths_to_copy: Vec<_> = closure
            .iter()
            .filter(|vpi| missing_paths.contains(&vpi.path))
            .cloned()
            .collect();
        tracing::info!(
            "{} paths missing in remote store that will be copied",
            paths_to_copy.len()
        );

        (|| async {
            remote_store
                .copy_paths(store_dir, paths_to_copy.clone(), false)
                .await?;
            Ok::<(), UploaderError>(())
        })
        .retry(
            ExponentialBuilder::default()
                .with_max_delay(std::time::Duration::from_mins(1))
                .with_max_times(5),
        )
        .await?;

        tracing::debug!(
            "Successfully uploaded {} paths to bucket {}",
            msg.store_paths.len(),
            remote_store.cfg.client_config.bucket,
        );
        Ok(())
    }

    #[tracing::instrument(skip(self, store, local_store, remote_stores, overflow_store))]
    pub async fn upload_once(
        &self,
        store: daemon_client_utils::DaemonStoreReader,
        local_store: daemon_client_utils::DaemonConnector,
        remote_stores: Vec<binary_cache::S3BinaryCacheClient>,
        overflow_store: Option<binary_cache::S3BinaryCacheClient>,
    ) {
        let Some(msg) = self.queue.recv().await else {
            return;
        };
        let msg_id = msg.id;
        {
            let mut current_tasks = self.current_tasks.write();
            current_tasks.push(msg.clone());
        }

        self.upload_msg(store, local_store, remote_stores, overflow_store, msg)
            .await;

        {
            let mut current_tasks = self.current_tasks.write();
            current_tasks.retain(|v| v.id != msg_id);
        }
        let _ = self.save_state().await;
    }

    #[tracing::instrument(skip(self, store, local_store, remote_stores, overflow_store))]
    pub async fn upload_many(
        self: &Arc<Self>,
        store: daemon_client_utils::DaemonStoreReader,
        local_store: daemon_client_utils::DaemonConnector,
        remote_stores: Vec<binary_cache::S3BinaryCacheClient>,
        overflow_store: Option<binary_cache::S3BinaryCacheClient>,
        limit: usize,
    ) {
        let messages = self.queue.recv_many(limit).await;
        if messages.is_empty() {
            tokio::task::yield_now().await;
            return;
        }
        let message_ids = messages
            .iter()
            .map(|m| m.id)
            .collect::<hashbrown::HashSet<_>>();
        {
            let mut current_tasks = self.current_tasks.write();
            current_tasks.extend(messages.iter().cloned());
        }

        // Spawn a task per upload so NAR compression runs on multiple worker
        // threads instead of interleaving on one.
        let mut jobs = tokio::task::JoinSet::new();
        for msg in messages {
            let this = self.clone();
            let store = store.clone();
            let local_store = local_store.clone();
            let remote_stores = remote_stores.clone();
            let overflow_store = overflow_store.clone();
            jobs.spawn(async move {
                this.upload_msg(store, local_store, remote_stores, overflow_store, msg)
                    .await;
            });
        }
        while let Some(res) = jobs.join_next().await {
            if let Err(e) = res {
                tracing::error!("Upload task panicked: {e}");
            }
        }

        {
            let mut current_tasks = self.current_tasks.write();
            current_tasks.retain(|v| !message_ids.contains(&v.id));
        }
        let _ = self.save_state().await;
    }

    pub fn len_of_queue(&self) -> usize {
        self.queue.len()
    }

    pub fn paths_in_queue(&self) -> Vec<StorePath> {
        self.queue
            .inspect()
            .into_iter()
            .flat_map(|m| m.store_paths.iter().cloned().collect::<Vec<_>>())
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use binary_cache::Compression;
    use tokio::io::AsyncReadExt as _;

    use super::open_build_log;

    const LOG: &[u8] = b"building trivial\n";

    async fn read_all(mut reader: impl tokio::io::AsyncRead + Unpin) -> Vec<u8> {
        let mut buf = Vec::new();
        reader.read_to_end(&mut buf).await.unwrap();
        buf
    }

    #[tokio::test]
    async fn open_build_log_decompresses_compressed_logs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.drv");
        assert!(open_build_log(&path).await.unwrap().is_none());

        for (ext, compression) in [
            ("", Compression::None),
            ("bz2", Compression::Bzip2),
            ("zst", Compression::Zstd),
        ] {
            let file = path.with_added_extension(ext);
            let encoded =
                compression.get_compression_fn(async_compression::Level::Default, false)(LOG);
            fs_err::write(&file, read_all(encoded).await).unwrap();
            let log = open_build_log(&path).await.unwrap().unwrap();
            assert_eq!(read_all(log).await, LOG, "{compression:?}");
            fs_err::remove_file(&file).unwrap();
        }
    }
}
