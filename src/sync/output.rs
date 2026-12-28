//! Staged files, from their creation to their publication.

use color_eyre::eyre::{eyre, Result, WrapErr};
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::{mpsc, Arc};
use std::thread;

use crate::journal::AttemptJournal;
use crate::limits;
use crate::root::{cvt, fstatat_nofollow, open_file_at};
use crate::scan::DirEntryWithMeta as Entry;

use super::directory::{
    directory_path_identity, output_parent, path_component_cstring, restore_parent_guard,
    unlink_file_at_identity, unlinkat, verify_directory_handle_identity, verify_path_identity,
    DirectoryIdentity, FileIdentity, WritableDirGuard,
};
use super::durability::MutationDurabilityLedger;
use super::metadata::set_final_metadata;
use super::staging::{CloneOutput, StagingState};
use super::verify::{
    verify_open_file_contents_match_entry, verify_target, verify_temp_output_metadata,
    FileFingerprint,
};

const DEFAULT_OUTPUT_BATCH_FILES: usize = 256;
const DEFAULT_OUTPUT_BATCH_BYTES: u64 = 64 * 1024 * 1024;
const DEFAULT_OUTPUT_SYNC_WORKERS_MAX: usize = 64;
const MAX_OUTPUT_BATCH_FILES: usize = 512;
const MAX_OUTPUT_BATCH_BYTES: u64 = 1024 * 1024 * 1024;
pub(super) const MAX_OUTPUT_SYNC_WORKERS: usize = 64;
const ENV_OUTPUT_BATCH_FILES: &str = "DUET_SYNC_OUTPUT_BATCH_FILES";
const ENV_OUTPUT_BATCH_BYTES: &str = "DUET_SYNC_OUTPUT_BATCH_BYTES";
const ENV_OUTPUT_SYNC_WORKERS: &str = "DUET_SYNC_OUTPUT_SYNC_WORKERS";

#[cfg(test)]
thread_local! {
    /// Destination, mode, mtime, and whether the output was still staged.
    static PUBLICATION_SYNCS: std::cell::RefCell<Vec<(PathBuf, u32, i64, bool)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

pub(super) struct TempOutput {
    pub(super) final_path: PathBuf,
    parent_path: PathBuf,
    parent_identity: Option<DirectoryIdentity>,
    pub(super) temp_path: PathBuf,
    final_name: std::ffi::CString,
    pub(super) output_name: std::ffi::CString,
    staging: Arc<StagingState>,
    pub(super) file: Option<fs::File>,
    pub(super) identity: FileIdentity,
    cleanup_on_drop: bool,
}

impl TempOutput {
    pub(super) fn new(final_path: PathBuf, staging: Arc<StagingState>) -> Result<Self> {
        let created = staging.create_output()?;
        Self::from_created(final_path, staging, created, false)
    }

    /// Create an output whose parent directory only comes into existence when a
    /// file or symlink above it is replaced, just before publication.
    pub(super) fn new_below_replacement(
        final_path: PathBuf,
        staging: Arc<StagingState>,
    ) -> Result<Self> {
        let created = staging.create_output()?;
        Self::from_created(final_path, staging, created, true)
    }

    pub(super) fn clone_from(
        final_path: PathBuf,
        staging: Arc<StagingState>,
        source: &fs::File,
    ) -> Result<Option<Self>> {
        let created = match staging.clone_output(source).wrap_err_with(|| {
            format!(
                "failed to prepare a private clone for synchronized target {}",
                final_path.display()
            )
        })? {
            CloneOutput::Cloned(path, name, file) => (path, name, file),
            CloneOutput::Unsupported => return Ok(None),
        };
        Self::from_created(final_path, staging, created, false).map(Some)
    }

    fn from_created(
        final_path: PathBuf,
        staging: Arc<StagingState>,
        (temp_path, output_name, file): (PathBuf, std::ffi::CString, fs::File),
        below_replacement: bool,
    ) -> Result<Self> {
        let cleanup_staging = Arc::clone(&staging);
        let cleanup_name = output_name.clone();
        let mut cleanup_identity = None;
        let result = (|| {
            let metadata = file.metadata().wrap_err_with(|| {
                format!("failed to inspect temporary file {}", temp_path.display())
            })?;
            if !metadata.is_file() {
                return Err(eyre!(
                    "temporary output {} is not a regular file",
                    temp_path.display()
                ));
            }
            let identity = FileIdentity {
                dev: metadata.dev(),
                ino: metadata.ino(),
            };
            cleanup_identity = Some(identity);
            let parent = output_parent(&final_path);
            let parent_path = parent.to_path_buf();
            let parent_metadata = if below_replacement {
                Err(io::ErrorKind::NotFound.into())
            } else {
                staging.root.stat(parent)
            };
            let parent_identity = match parent_metadata {
                Ok(metadata) if metadata.is_dir() => Some(DirectoryIdentity {
                    dev: metadata.dev(),
                    ino: metadata.ino(),
                }),
                Ok(_) => {
                    return Err(eyre!(
                        "output parent {} is not a directory",
                        parent.display()
                    ));
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => None,
                Err(error) => {
                    return Err(error).wrap_err_with(|| {
                        format!(
                            "failed to inspect output parent directory {}",
                            parent.display()
                        )
                    });
                }
            };
            let final_name = path_component_cstring(
                final_path.file_name().ok_or_else(|| {
                    eyre!("output path {} has no file name", final_path.display())
                })?,
                "output file name",
            )?;
            let output = TempOutput {
                final_path,
                parent_path,
                parent_identity,
                temp_path,
                final_name,
                output_name,
                staging,
                file: Some(file),
                identity,
                cleanup_on_drop: true,
            };
            output.verify_at_identity(
                &output.staging.directory,
                &output.output_name,
                &output.temp_path,
            )?;
            Ok(output)
        })();
        if result.is_err() {
            if let Some(identity) = cleanup_identity {
                let _ = unlink_file_at_identity(
                    cleanup_staging.directory.as_raw_fd(),
                    &cleanup_name,
                    identity,
                );
            }
        }
        result
    }

    fn prepare_metadata(&mut self, entry: &Entry) -> Result<Entry> {
        self.flush()?;
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| eyre!("temporary output is closed"))?;
        let final_meta = set_final_metadata(file, &self.temp_path, entry)?;

        let mut final_entry = entry.clone();
        final_entry.set_disk_identity(&final_meta);
        // Publication advances ctime, and by the time the new one can be read,
        // someone may have edited the file and restored its mtime. Never vouch for
        // it with either: the next scan reads the contents instead.
        final_entry.forget_precise_identity();
        Ok(final_entry)
    }

    pub(super) fn verify_contents(&mut self, entry: &Entry, description: &str) -> Result<()> {
        self.flush()?;
        let identity = self.identity;
        let temp_path = &self.temp_path;
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| eyre!("temporary output is closed"))?;
        let metadata = file
            .metadata()
            .wrap_err_with(|| format!("failed to read metadata for {}", temp_path.display()))?;
        verify_temp_output_metadata(&metadata, identity, temp_path)?;
        verify_open_file_contents_match_entry(file, &metadata, temp_path, entry, description)
    }

    fn verify_at_identity(
        &self,
        directory: &fs::File,
        name: &std::ffi::CStr,
        path: &Path,
    ) -> Result<()> {
        let path_stat = fstatat_nofollow(directory.as_raw_fd(), name)
            .wrap_err_with(|| format!("failed to read temporary path {}", path.display()))?;
        if path_stat.st_mode & libc::S_IFMT != libc::S_IFREG
            || path_stat.st_dev as u64 != self.identity.dev
            || path_stat.st_ino as u64 != self.identity.ino
        {
            return Err(eyre!(
                "temporary path {} no longer refers to the open output file",
                path.display()
            ));
        }
        Ok(())
    }

    pub(super) fn reopen_prepared(&self, entry: &Entry) -> Result<(fs::File, fs::Metadata)> {
        let file = open_file_at(&self.staging.directory, &self.output_name, libc::O_RDONLY)?;
        let metadata = file.metadata().wrap_err_with(|| {
            format!(
                "failed to inspect reopened temporary file {}",
                self.temp_path.display()
            )
        })?;
        verify_temp_output_metadata(&metadata, self.identity, &self.temp_path)?;
        if metadata.size() != entry.size() {
            return Err(eyre!(
                "staged output {} size mismatch: expected {}, got {}",
                entry.path().display(),
                entry.size(),
                metadata.size()
            ));
        }
        Ok((file, metadata))
    }

    pub(super) fn verify_prepared_contents(&self, entry: &Entry) -> Result<FileFingerprint> {
        let (mut file, metadata_a) = self.reopen_prepared(entry)?;
        let fingerprint_a = FileFingerprint::from_metadata(&metadata_a);
        self.verify_at_identity(&self.staging.directory, &self.output_name, &self.temp_path)?;
        verify_open_file_contents_match_entry(
            &mut file,
            &metadata_a,
            &self.temp_path,
            entry,
            "staged output",
        )?;
        let metadata_b = file.metadata().wrap_err_with(|| {
            format!(
                "failed to reinspect reopened temporary file {}",
                self.temp_path.display()
            )
        })?;
        let fingerprint_b = FileFingerprint::from_metadata(&metadata_b);
        if fingerprint_a != fingerprint_b {
            return Err(eyre!(
                "staged output {} changed during validation",
                entry.path().display()
            ));
        }
        self.verify_at_identity(&self.staging.directory, &self.output_name, &self.temp_path)?;
        Ok(fingerprint_b)
    }

    pub(super) fn verify_prepared_fingerprint(
        &self,
        entry: &Entry,
        expected: FileFingerprint,
    ) -> Result<()> {
        let (_file, metadata) = self.reopen_prepared(entry)?;
        if FileFingerprint::from_metadata(&metadata) != expected {
            return Err(eyre!(
                "staged output {} changed after validation",
                entry.path().display()
            ));
        }
        self.verify_at_identity(&self.staging.directory, &self.output_name, &self.temp_path)
    }

    pub(super) fn prepare(
        mut self,
        entry: &Entry,
        publication: OutputPublication,
    ) -> Result<PreparedOutput> {
        let final_entry = self.prepare_metadata(entry)?;
        self.file
            .as_ref()
            .ok_or_else(|| eyre!("temporary output is closed"))?
            .set_permissions(fs::Permissions::from_mode(0o600))?;
        Ok(PreparedOutput {
            output: self,
            final_entry,
            publication,
        })
    }

    pub(super) fn publish_replacing(
        mut self,
        final_entry: Entry,
        expected: &Entry,
        validated: Option<FileFingerprint>,
        durability: &mut MutationDurabilityLedger,
        on_commit: impl FnOnce() -> Result<()>,
    ) -> Result<Entry> {
        self.reopen_and_verify_contents(&final_entry, "staged output")?;
        let final_entry = self.prepare_metadata(&final_entry)?;
        // The output was sealed with a private mode, so its final metadata still
        // has to become durable before a name can refer to it.
        self.sync_all()?;
        self.prepare_publication_parent()?;
        verify_target(
            &self.staging.root,
            &self.final_path,
            expected,
            "rename target",
            validated,
        )?;
        durability.make_writable(&self.parent_path, self.parent_identity)?;
        self.with_publication_parent(|parent_directory| {
            let token = durability.prepare_retained(
                &self.parent_path,
                parent_directory.try_clone()?,
                self.final_name.clone(),
                self.final_path.clone(),
            )?;
            self.verify_at_identity(&self.staging.directory, &self.output_name, &self.temp_path)?;
            self.staging.verify_identity()?;
            cvt(unsafe {
                libc::renameat(
                    self.staging.directory.as_raw_fd(),
                    self.output_name.as_ptr(),
                    parent_directory.as_raw_fd(),
                    self.final_name.as_ptr(),
                )
            })
            .wrap_err_with(|| {
                format!(
                    "failed to rename temporary file {} to {}",
                    self.temp_path.display(),
                    self.final_path.display()
                )
            })?;
            durability.arm(token)?;
            on_commit()?;
            verify_path_identity(
                &self.parent_path,
                parent_directory,
                "output parent directory",
            )?;
            self.verify_at_identity(parent_directory, &self.final_name, &self.final_path)?;
            Ok(final_entry)
        })
    }

    pub(super) fn publish_without_replacing(
        mut self,
        final_entry: Entry,
        description: &str,
        durability: &mut MutationDurabilityLedger,
        on_commit: impl FnOnce() -> Result<()>,
    ) -> Result<Entry> {
        self.reopen_and_verify_contents(&final_entry, "staged output")?;
        let final_entry = self.prepare_metadata(&final_entry)?;
        // The output was sealed with a private mode, so its final metadata still
        // has to become durable before a name can refer to it.
        self.sync_all()?;
        self.prepare_publication_parent()?;
        durability.make_writable(&self.parent_path, self.parent_identity)?;
        self.with_publication_parent(|parent_directory| {
            let token = durability.prepare_retained(
                &self.parent_path,
                parent_directory.try_clone()?,
                self.final_name.clone(),
                self.final_path.clone(),
            )?;
            self.verify_at_identity(&self.staging.directory, &self.output_name, &self.temp_path)?;
            self.staging.verify_identity()?;
            match cvt(unsafe {
                libc::linkat(
                    self.staging.directory.as_raw_fd(),
                    self.output_name.as_ptr(),
                    parent_directory.as_raw_fd(),
                    self.final_name.as_ptr(),
                    0,
                )
            }) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                    return Err(eyre!(
                        "{} {} already exists",
                        description,
                        self.final_path.display()
                    ));
                }
                Err(err) => {
                    return Err(err).wrap_err_with(|| {
                        format!(
                            "failed to link temporary file {} to {}",
                            self.temp_path.display(),
                            self.final_path.display()
                        )
                    });
                }
            }
            durability.arm(token)?;
            on_commit()?;
            verify_path_identity(
                &self.parent_path,
                parent_directory,
                "output parent directory",
            )?;
            self.verify_at_identity(parent_directory, &self.final_name, &self.final_path)?;
            unlinkat(self.staging.directory.as_raw_fd(), &self.output_name, 0).wrap_err_with(
                || {
                    format!(
                        "failed to remove temporary file {}",
                        self.temp_path.display()
                    )
                },
            )?;
            Ok(final_entry)
        })
    }

    #[cfg(test)]
    pub(super) fn temp_path(&self) -> &Path {
        &self.temp_path
    }

    #[cfg(test)]
    pub(super) fn stage_path(&self) -> &Path {
        &self.staging.path
    }

    fn flush(&mut self) -> Result<()> {
        self.file
            .as_mut()
            .ok_or_else(|| eyre!("temporary output is closed"))?
            .flush()
            .wrap_err_with(|| {
                format!(
                    "failed to flush temporary file {}",
                    self.temp_path.display()
                )
            })
    }

    fn close_after_sync(&mut self) -> Result<()> {
        if self.file.is_none() {
            return Err(eyre!("temporary output is closed"));
        }
        self.verify_at_identity(&self.staging.directory, &self.output_name, &self.temp_path)?;
        self.file = None;
        Ok(())
    }

    fn reopen_and_verify_contents(&mut self, entry: &Entry, description: &str) -> Result<()> {
        if self.file.is_some() {
            return self.verify_contents(entry, description);
        }
        let mut file = open_without_atime_updates(&self.staging.directory, &self.output_name)
            .wrap_err_with(|| {
                format!(
                    "failed to reopen temporary file {}",
                    self.temp_path.display()
                )
            })?;
        let metadata = file.metadata().wrap_err_with(|| {
            format!(
                "failed to inspect reopened temporary file {}",
                self.temp_path.display()
            )
        })?;
        verify_temp_output_metadata(&metadata, self.identity, &self.temp_path)?;
        self.verify_at_identity(&self.staging.directory, &self.output_name, &self.temp_path)?;
        verify_open_file_contents_match_entry(
            &mut file,
            &metadata,
            &self.temp_path,
            entry,
            description,
        )?;
        self.verify_at_identity(&self.staging.directory, &self.output_name, &self.temp_path)?;
        self.file = Some(file);
        Ok(())
    }

    pub(super) fn sync_all(&self) -> Result<()> {
        #[cfg(test)]
        PUBLICATION_SYNCS.with(|syncs| {
            let metadata = self.file.as_ref().unwrap().metadata().unwrap();
            syncs.borrow_mut().push((
                self.final_path.clone(),
                metadata.mode() & 0o7777,
                metadata.mtime(),
                self.verify_at_identity(
                    &self.staging.directory,
                    &self.output_name,
                    &self.temp_path,
                )
                .is_ok(),
            ));
        });
        self.file
            .as_ref()
            .ok_or_else(|| eyre!("temporary output is closed"))?
            .sync_all()
            .wrap_err_with(|| format!("failed to sync temporary file {}", self.temp_path.display()))
    }

    fn prepare_publication_parent(&mut self) -> Result<()> {
        if self.parent_identity.is_none() {
            self.parent_identity = Some(directory_path_identity(
                &self.staging.root,
                &self.parent_path,
                "output parent directory",
            )?);
        }
        Ok(())
    }

    fn with_publication_parent<T>(
        &self,
        operation: impl FnOnce(&fs::File) -> Result<T>,
    ) -> Result<T> {
        let parent_identity = self
            .parent_identity
            .expect("parent identity is initialized");
        let (parent_directory, parent_guard) = WritableDirGuard::new_with_expected(
            &self.staging.root,
            &self.parent_path,
            Some(parent_identity),
            self.staging.journal.as_ref(),
        )?;
        verify_directory_handle_identity(
            &parent_directory,
            parent_identity,
            &self.parent_path,
            "output parent directory",
        )?;
        let result = operation(&parent_directory);
        let restore = restore_parent_guard(parent_guard);
        match (result, restore) {
            (Ok(value), Ok(())) => Ok(value),
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
        }
    }
}

/// Open a file so that hashing it does not modify its inode, which would then have to
/// be written once more when it is synced.
fn open_without_atime_updates(directory: &fs::File, name: &std::ffi::CStr) -> io::Result<fs::File> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    match open_file_at(directory, name, libc::O_RDONLY | libc::O_NOATIME) {
        // Some filesystems report a different owner, or do not support the flag.
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EPERM | libc::EACCES | libc::EINVAL | libc::EOPNOTSUPP)
            ) => {}
        result => return result,
    }
    open_file_at(directory, name, libc::O_RDONLY)
}

pub(super) enum OutputPublication {
    Replace { expected: Entry },
    NoReplace { description: String },
}

pub(super) struct PreparedOutput {
    pub(super) output: TempOutput,
    pub(super) final_entry: Entry,
    pub(super) publication: OutputPublication,
}

pub(super) struct PendingOutput {
    action_index: usize,
    pub(super) prepared: PreparedOutput,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OutputBatchConfig {
    pub(super) max_files: usize,
    pub(super) max_bytes: u64,
    pub(super) workers: usize,
}

impl OutputBatchConfig {
    fn default_for_host() -> Self {
        let parallelism = thread::available_parallelism()
            .map(|parallelism| parallelism.get())
            .unwrap_or(1);
        Self {
            max_files: DEFAULT_OUTPUT_BATCH_FILES,
            max_bytes: DEFAULT_OUTPUT_BATCH_BYTES,
            workers: parallelism.min(DEFAULT_OUTPUT_SYNC_WORKERS_MAX),
        }
    }

    fn from_env() -> Self {
        Self::default_for_host().with_env_overrides_from(|name| std::env::var(name).ok())
    }

    fn with_env_overrides_from(mut self, mut get: impl FnMut(&str) -> Option<String>) -> Self {
        if let Some(value) = get(ENV_OUTPUT_BATCH_FILES).and_then(|value| value.parse().ok()) {
            self.max_files = value;
        }
        if let Some(value) = get(ENV_OUTPUT_BATCH_BYTES).and_then(|value| value.parse().ok()) {
            self.max_bytes = value;
        }
        if let Some(value) = get(ENV_OUTPUT_SYNC_WORKERS).and_then(|value| value.parse().ok()) {
            self.workers = value;
        }
        self.normalized()
    }

    fn normalized(self) -> Self {
        self.normalized_with_file_limit(output_batch_file_limit())
    }

    fn normalized_with_file_limit(self, file_limit: usize) -> Self {
        Self {
            max_files: self
                .max_files
                .clamp(1, MAX_OUTPUT_BATCH_FILES.min(file_limit.max(1))),
            max_bytes: self.max_bytes.clamp(1, MAX_OUTPUT_BATCH_BYTES),
            workers: self.workers.clamp(1, MAX_OUTPUT_SYNC_WORKERS),
        }
    }
}

/// Every file in a batch stays open.
fn output_batch_file_limit() -> usize {
    limits::workers(MAX_OUTPUT_BATCH_FILES, 1)
}

pub(super) trait OutputSyncWorker: Send + Sync {
    fn sync(&self, batch_index: usize, output: &TempOutput) -> io::Result<()>;
}

struct FileOutputSyncWorker;

impl OutputSyncWorker for FileOutputSyncWorker {
    fn sync(&self, _batch_index: usize, output: &TempOutput) -> io::Result<()> {
        output
            .file
            .as_ref()
            .ok_or_else(|| io::Error::new(io::ErrorKind::Other, "temporary output is closed"))?
            .sync_all()
    }
}

pub(super) struct FilePublicationBatch {
    pub(super) config: OutputBatchConfig,
    sync_worker: Arc<dyn OutputSyncWorker>,
    pub(super) pending: Vec<PendingOutput>,
    pending_bytes: u64,
    #[cfg(test)]
    pub(super) post_commit_hook: Option<Arc<dyn Fn(usize) -> Result<()> + Send + Sync>>,
}

impl FilePublicationBatch {
    pub(super) fn new() -> Self {
        Self::with_worker(
            OutputBatchConfig::from_env(),
            Arc::new(FileOutputSyncWorker),
        )
    }

    pub(super) fn with_worker(
        config: OutputBatchConfig,
        sync_worker: Arc<dyn OutputSyncWorker>,
    ) -> Self {
        Self {
            config: config.normalized(),
            sync_worker,
            pending: Vec::new(),
            pending_bytes: 0,
            #[cfg(test)]
            post_commit_hook: None,
        }
    }

    pub(super) fn should_flush_before(&self, bytes: u64) -> bool {
        !self.pending.is_empty()
            && (self.pending.len() >= self.config.max_files
                || self.pending_bytes.saturating_add(bytes) > self.config.max_bytes)
    }

    pub(super) fn push(&mut self, action_index: usize, prepared: PreparedOutput) -> bool {
        self.pending_bytes = self
            .pending_bytes
            .saturating_add(prepared.final_entry.size());
        self.pending.push(PendingOutput {
            action_index,
            prepared,
        });
        self.pending.len() >= self.config.max_files || self.pending_bytes >= self.config.max_bytes
    }

    pub(super) fn seal_into(
        &mut self,
        prepared_outputs: &mut [Option<PreparedOutput>],
        journal: Option<&AttemptJournal>,
    ) -> Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut self.pending);
        self.pending_bytes = 0;
        let next = AtomicUsize::new(0);
        let (sender, receiver) = mpsc::channel();
        let worker_count = self.config.workers.min(pending.len()).max(1);
        thread::scope(|scope| -> io::Result<()> {
            for _ in 0..worker_count {
                let sender = sender.clone();
                let pending = &pending;
                let sync_worker = Arc::clone(&self.sync_worker);
                let next = &next;
                thread::Builder::new().spawn_scoped(scope, move || loop {
                    let index = next.fetch_add(1, AtomicOrdering::Relaxed);
                    if index >= pending.len() {
                        break;
                    }
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        sync_worker.sync(index, &pending[index].prepared.output)
                    }))
                    .unwrap_or_else(|panic| {
                        let message = panic
                            .downcast_ref::<&str>()
                            .copied()
                            .or_else(|| panic.downcast_ref::<String>().map(String::as_str))
                            .unwrap_or("unknown panic");
                        Err(io::Error::new(
                            io::ErrorKind::Other,
                            format!("sync worker panicked: {}", message),
                        ))
                    });
                    if sender.send((index, result)).is_err() {
                        break;
                    }
                })?;
            }
            Ok(())
        })
        .wrap_err("failed to start temporary file sync worker")?;
        drop(sender);
        let mut results: Vec<Option<io::Result<()>>> = (0..pending.len()).map(|_| None).collect();
        for (index, result) in receiver {
            results[index] = Some(result);
        }
        for (index, result) in results.into_iter().enumerate() {
            match result {
                Some(Ok(())) => {}
                Some(Err(error)) => {
                    return Err(error).wrap_err_with(|| {
                        format!(
                            "failed to sync output for {} at batch item {}",
                            pending[index].prepared.final_entry.path().display(),
                            index
                        )
                    });
                }
                None => {
                    return Err(eyre!(
                        "temporary file sync worker stopped before syncing batch item {}",
                        index
                    ));
                }
            }
        }
        if let Some(journal) = journal {
            journal.write(|journal| journal.sync())?;
        }
        for mut item in pending {
            if journal.is_some() {
                item.prepared.output.cleanup_on_drop = false;
            }
            item.prepared.output.close_after_sync()?;
            if prepared_outputs[item.action_index]
                .replace(item.prepared)
                .is_some()
            {
                return Err(eyre!(
                    "duplicate prepared output for action {}",
                    item.action_index
                ));
            }
        }
        Ok(())
    }
}

impl Drop for TempOutput {
    fn drop(&mut self) {
        if self.cleanup_on_drop
            && self
                .verify_at_identity(&self.staging.directory, &self.output_name, &self.temp_path)
                .is_ok()
        {
            let _ = unlinkat(self.staging.directory.as_raw_fd(), &self.output_name, 0);
        }
    }
}

#[cfg(test)]
mod tests;
