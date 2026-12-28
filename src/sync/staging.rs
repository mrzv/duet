//! The private directory that new files are prepared in.

use color_eyre::eyre::{eyre, Result, WrapErr};
use std::fs;
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::Arc;

use crate::journal::{AttemptJournal, STAGE_PREFIX};
use crate::root::{cvt, fstatat_nofollow, openat_file, SyncRoot};

use super::directory::{
    directory_identity, open_new_stage_for_access, path_component_cstring, set_retained_mode,
    unlinkat, verify_directory_at_identity, verify_directory_handle_identity, verify_path_identity,
    verify_retained_directory_at_identity, verify_stat_identity, DirectoryIdentity,
    WritableDirGuard,
};
use super::durability::{sync_retained_directory, MutationDurabilityLedger};

pub(super) static TEMP_OUTPUT_COUNTER: AtomicU64 = AtomicU64::new(0);

pub(super) struct StagingState {
    pub(super) root: SyncRoot,
    pub(super) journal: Option<AttemptJournal>,
    stage_parent_path: PathBuf,
    stage_parent_identity: DirectoryIdentity,
    pub(super) path: PathBuf,
    pub(super) name: std::ffi::CString,
    stage_parent_directory: fs::File,
    pub(super) directory: fs::File,
}

pub(super) enum CloneOutput {
    Cloned(PathBuf, std::ffi::CString, fs::File),
    Unsupported,
}

impl StagingState {
    fn verify_stage_parent_identity(&self) -> Result<()> {
        verify_path_identity(
            &self.stage_parent_path,
            &self.stage_parent_directory,
            "temporary directory parent",
        )?;
        verify_directory_handle_identity(
            &self.stage_parent_directory,
            self.stage_parent_identity,
            &self.stage_parent_path,
            "temporary directory parent",
        )
    }

    fn verify_stage_path_identity(&self) -> Result<()> {
        verify_directory_at_identity(
            &self.stage_parent_directory,
            &self.name,
            &self.directory,
            &self.path,
        )
    }

    pub(super) fn verify_identity(&self) -> Result<()> {
        self.verify_stage_parent_identity()?;
        self.verify_stage_path_identity()
    }

    pub(super) fn create_output(&self) -> Result<(PathBuf, std::ffi::CString, fs::File)> {
        self.verify_identity()?;
        for _ in 0..128 {
            let component = format!(
                "o-{:x}",
                TEMP_OUTPUT_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            );
            let name = path_component_cstring(component.as_ref(), "temporary output name")?;
            let path = self.path.join(&component);
            let file = match openat_file(
                self.directory.as_raw_fd(),
                &name,
                libc::O_RDWR | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0o600,
            ) {
                Ok(file) => file,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error).wrap_err_with(|| {
                        format!("failed to create temporary file {}", path.display())
                    });
                }
            };
            let secure_result = (|| -> Result<()> {
                file.set_permissions(fs::Permissions::from_mode(0o600))
                    .wrap_err_with(|| {
                        format!(
                            "failed to normalize temporary file permissions {}",
                            path.display()
                        )
                    })?;
                let metadata = file.metadata().wrap_err_with(|| {
                    format!("failed to inspect temporary file {}", path.display())
                })?;
                if !metadata.is_file() || metadata.mode() & 0o7777 != 0o600 {
                    return Err(eyre!(
                        "temporary file {} mode was not normalized to 0600",
                        path.display()
                    ));
                }
                Ok(())
            })();
            if let Err(error) = secure_result {
                let _ = unlinkat(self.directory.as_raw_fd(), &name, 0);
                return Err(error);
            }
            return Ok((path, name, file));
        }

        Err(eyre!(
            "failed to create a unique temporary file in {}",
            self.path.display()
        ))
    }
}

pub(super) struct StagingArea {
    pub(super) shared: Arc<StagingState>,
    finished: bool,
    cleanup_on_drop: bool,
}

impl StagingArea {
    /// Create a staging directory. If the attempt has a journal, recovery removes it
    /// together with the journal. Otherwise it disappears when this is dropped.
    pub(super) fn new(root: &SyncRoot, journal: Option<AttemptJournal>) -> Result<Self> {
        let stage_parent = root.path();
        let (stage_parent_directory, stage_parent_guard) =
            WritableDirGuard::new(root, stage_parent, journal.as_ref())?;
        let stage_parent_identity = directory_identity(
            &stage_parent_directory,
            stage_parent,
            "temporary directory parent",
        )?;
        let name = format!("{STAGE_PREFIX}{}-{:016x}", std::process::id(), temp_nonce());
        if let Some(journal) = &journal {
            journal.write(|journal| journal.record_stage_name(&name))?;
        }
        let (path, name, directory) =
            create_staging_directory(stage_parent, &stage_parent_directory, &name)?;
        let mut area = Self {
            shared: Arc::new(StagingState {
                root: root.clone(),
                journal: journal.clone(),
                stage_parent_path: stage_parent.to_path_buf(),
                stage_parent_identity,
                path,
                name,
                stage_parent_directory,
                directory,
            }),
            finished: false,
            cleanup_on_drop: true,
        };
        if let Some(guard) = stage_parent_guard {
            guard.restore()?;
        }
        if let Some(journal) = &journal {
            let identity = directory_identity(
                &area.shared.directory,
                &area.shared.path,
                "staging directory",
            )?;
            journal.write(|journal| journal.record_stage(identity))?;
            area.cleanup_on_drop = false;
        }
        Ok(area)
    }

    #[cfg(test)]
    pub(super) fn path(&self) -> &Path {
        &self.shared.path
    }

    pub(super) fn shared(&self) -> Arc<StagingState> {
        Arc::clone(&self.shared)
    }

    pub(super) fn seal(&self) -> Result<()> {
        self.shared.verify_identity()?;
        self.shared.directory.sync_all().wrap_err_with(|| {
            format!(
                "failed to sync temporary directory {}",
                self.shared.path.display()
            )
        })?;
        self.shared.verify_identity()
    }

    pub(super) fn finish_staged(mut self, ledger: &mut MutationDurabilityLedger) -> Result<()> {
        self.shared.verify_stage_parent_identity()?;
        let stage_parent_guard = WritableDirGuard::from_retained(
            &self.shared.stage_parent_path,
            &self.shared.stage_parent_directory,
            self.shared.journal.as_ref(),
        )?;
        self.shared.verify_stage_path_identity()?;
        self.shared.directory.sync_all().wrap_err_with(|| {
            format!(
                "failed to sync temporary directory {}",
                self.shared.path.display()
            )
        })?;
        self.shared.verify_stage_parent_identity()?;
        self.shared.verify_stage_path_identity()?;
        unlinkat(
            self.shared.stage_parent_directory.as_raw_fd(),
            &self.shared.name,
            libc::AT_REMOVEDIR,
        )
        .wrap_err_with(|| {
            format!(
                "failed to remove temporary directory {}",
                self.shared.path.display()
            )
        })?;
        self.finished = true;
        if let Some(guard) = stage_parent_guard {
            guard.restore()?;
        }

        sync_retained_directory(
            &self.shared.stage_parent_path,
            &self.shared.stage_parent_directory,
            Some(self.shared.stage_parent_identity),
            self.shared
                .journal
                .as_ref()
                .map(|journal| (journal, self.shared.stage_parent_path.as_path())),
            "temporary directory parent",
        )?;
        ledger.mark_synced(
            &self.shared.stage_parent_path,
            self.shared.stage_parent_identity,
        );
        Ok(())
    }
}

impl Drop for StagingArea {
    fn drop(&mut self) {
        if !self.finished && self.cleanup_on_drop {
            let guard = WritableDirGuard::from_retained(
                &self.shared.stage_parent_path,
                &self.shared.stage_parent_directory,
                self.shared.journal.as_ref(),
            )
            .ok()
            .flatten();
            if self.shared.verify_identity().is_ok() {
                let _ = unlinkat(
                    self.shared.stage_parent_directory.as_raw_fd(),
                    &self.shared.name,
                    libc::AT_REMOVEDIR,
                );
            }
            if let Some(guard) = guard {
                let _ = guard.restore();
            }
        }
    }
}

/// Whether a file in a staging directory has a name that Duet chose.
pub(crate) fn is_staged_output_name(name: &str) -> bool {
    name.strip_prefix("o-").map_or(false, |number| {
        !number.is_empty()
            && number
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

fn create_staging_directory(
    stage_parent: &Path,
    stage_parent_directory: &fs::File,
    name: &str,
) -> Result<(PathBuf, std::ffi::CString, fs::File)> {
    let stage_name = path_component_cstring(name.as_ref(), "stage directory name")?;
    let stage_dir = stage_parent.join(name);
    cvt(unsafe {
        libc::mkdirat(
            stage_parent_directory.as_raw_fd(),
            stage_name.as_ptr(),
            0o700,
        )
    })
    .wrap_err_with(|| {
        format!(
            "failed to create temporary directory {}",
            stage_dir.display()
        )
    })?;
    let created_stat = match fstatat_nofollow(stage_parent_directory.as_raw_fd(), &stage_name) {
        Ok(stat) => stat,
        Err(error) => {
            if let Ok(directory) = openat_file(
                stage_parent_directory.as_raw_fd(),
                &stage_name,
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
                0,
            ) {
                cleanup_stage_at(stage_parent_directory, &stage_name, &directory);
            }
            return Err(error).wrap_err_with(|| {
                format!(
                    "failed to inspect new temporary directory {}",
                    stage_dir.display()
                )
            });
        }
    };
    if created_stat.st_mode & libc::S_IFMT != libc::S_IFDIR
        || created_stat.st_uid != unsafe { libc::geteuid() }
    {
        cleanup_unopened_stage_at(stage_parent_directory, &stage_name, &created_stat);
        return Err(eyre!(
            "new temporary directory path {} was replaced before it could be opened",
            stage_dir.display()
        ));
    }
    let access_directory = match open_new_stage_for_access(
        stage_parent_directory,
        &stage_name,
        &created_stat,
        &stage_dir,
    ) {
        Ok(directory) => directory,
        Err(error) => {
            cleanup_unopened_stage_at(stage_parent_directory, &stage_name, &created_stat);
            return Err(error).wrap_err_with(|| {
                format!(
                    "failed to retain temporary directory {}",
                    stage_dir.display()
                )
            });
        }
    };
    if let Err(error) = verify_retained_directory_at_identity(
        stage_parent_directory,
        &stage_name,
        &access_directory,
        &created_stat,
        &stage_dir,
        "new temporary directory",
    ) {
        cleanup_stage_at(stage_parent_directory, &stage_name, &access_directory);
        return Err(error);
    }
    if let Err(error) = normalize_stage_directory_mode(
        stage_parent_directory,
        &stage_name,
        &access_directory,
        &created_stat,
        &stage_dir,
    ) {
        cleanup_stage_at(stage_parent_directory, &stage_name, &access_directory);
        return Err(error);
    }
    let directory = match openat_file(
        stage_parent_directory.as_raw_fd(),
        &stage_name,
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    ) {
        Ok(directory) => directory,
        Err(e) => {
            cleanup_unopened_stage_at(stage_parent_directory, &stage_name, &created_stat);
            return Err(e).wrap_err_with(|| {
                format!("failed to open temporary directory {}", stage_dir.display())
            });
        }
    };
    let secure_result = (|| -> Result<()> {
        verify_directory_at_identity(stage_parent_directory, &stage_name, &directory, &stage_dir)?;
        let opened_meta = directory.metadata().wrap_err_with(|| {
            format!(
                "failed to inspect temporary directory {}",
                stage_dir.display()
            )
        })?;
        if created_stat.st_dev as u64 != opened_meta.dev()
            || created_stat.st_ino as u64 != opened_meta.ino()
        {
            return Err(eyre!(
                "new temporary directory path {} was replaced before it could be opened",
                stage_dir.display()
            ));
        }
        if opened_meta.mode() & 0o7777 != 0o700 {
            return Err(eyre!(
                "temporary directory {} mode was not normalized to 0700",
                stage_dir.display()
            ));
        }
        Ok(())
    })();
    if let Err(error) = secure_result {
        cleanup_stage_at(stage_parent_directory, &stage_name, &directory);
        return Err(error);
    }
    Ok((stage_dir, stage_name, directory))
}

fn normalize_stage_directory_mode(
    parent: &fs::File,
    name: &std::ffi::CStr,
    retained: &fs::File,
    created: &libc::stat,
    path: &Path,
) -> Result<()> {
    verify_retained_directory_at_identity(
        parent,
        name,
        retained,
        created,
        path,
        "new temporary directory",
    )?;
    set_retained_mode(retained, 0o700, path)
        .wrap_err_with(|| format!("failed to secure temporary directory {}", path.display()))?;
    let retained_after = retained.metadata().wrap_err_with(|| {
        format!(
            "failed to verify retained temporary directory {}",
            path.display()
        )
    })?;
    let after = fstatat_nofollow(parent.as_raw_fd(), name)
        .wrap_err_with(|| format!("failed to verify temporary directory {}", path.display()))?;
    verify_stat_identity(
        created,
        &after,
        libc::S_IFDIR,
        path,
        "new temporary directory",
    )?;
    if retained_after.dev() != created.st_dev as u64
        || retained_after.ino() != created.st_ino as u64
        || !retained_after.is_dir()
        || retained_after.mode() & 0o7777 != 0o700
        || after.st_mode & 0o7777 != 0o700
    {
        return Err(eyre!(
            "temporary directory {} mode was not normalized to 0700",
            path.display()
        ));
    }
    Ok(())
}

fn cleanup_stage_at(parent: &fs::File, stage_name: &std::ffi::CStr, directory: &fs::File) {
    if directory
        .metadata()
        .map(|meta| meta.uid() != unsafe { libc::geteuid() })
        .unwrap_or(true)
    {
        return;
    }
    if verify_directory_at_identity(parent, stage_name, directory, Path::new("stage directory"))
        .is_err()
    {
        return;
    }
    let _ = unlinkat(parent.as_raw_fd(), stage_name, libc::AT_REMOVEDIR);
}

fn cleanup_unopened_stage_at(
    parent: &fs::File,
    stage_name: &std::ffi::CStr,
    created_stat: &libc::stat,
) {
    let Ok(current_stat) = fstatat_nofollow(parent.as_raw_fd(), stage_name) else {
        return;
    };
    if current_stat.st_mode & libc::S_IFMT == libc::S_IFDIR
        && current_stat.st_dev == created_stat.st_dev
        && current_stat.st_ino == created_stat.st_ino
    {
        let _ = unlinkat(parent.as_raw_fd(), stage_name, libc::AT_REMOVEDIR);
    }
}

pub(crate) fn temp_nonce() -> u64 {
    let mut bytes = [0u8; 8];
    if fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok()
    {
        return u64::from_ne_bytes(bytes);
    }

    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    nanos ^ TEMP_OUTPUT_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
}

#[cfg(test)]
mod tests;
