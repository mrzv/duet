//! Namespace changes, and which directories have to be synced after them.

use color_eyre::eyre::{eyre, Result, WrapErr};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::sync::Arc;

use crate::actions::Action;
use crate::journal::{AttemptJournal, DirMode};
use crate::root::{cvt, fstatat_nofollow, openat_file, Stat, SyncRoot};
use crate::scan::Change;

use super::change::applied_change;
use super::directory::{
    access_descriptor_needs_readable_sync, directory_identity, open_directory_for_access,
    open_listing_of, output_parent, path_component_cstring, restore_parent_guard,
    set_retained_mode, unlinkat, verify_directory_handle_identity, verify_path_identity,
    verify_same_directory_handles, verify_stat_identity, DirectoryIdentity, WritableDirGuard,
};
use super::metadata::{
    new_hard_link_error, set_symlink_mtime_at, stat_mtime_timespec, synced_mode,
};
use super::preflight::nearest_existing_directory;

pub(crate) fn create_dir_all_durable(path: &Path) -> Result<()> {
    // The parent of a bare name is empty.
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    let mut missing = Vec::new();
    let mut current = path;
    while !current
        .try_exists()
        .wrap_err_with(|| format!("unable to check directory {}", current.display()))?
    {
        missing.push(current.to_path_buf());
        let parent = output_parent(current);
        if parent == current {
            return Err(eyre!(
                "directory {} has no existing ancestor",
                path.display()
            ));
        }
        current = parent;
    }
    fs::create_dir_all(path)
        .wrap_err_with(|| format!("unable to create directory {}", path.display()))?;
    for directory in missing.iter().rev() {
        sync_directory(output_parent(directory))?;
    }
    Ok(())
}

pub(crate) struct MutationDurabilityLedger {
    pub(super) root: SyncRoot,
    /// Records the directory modes that recovery has to restore.
    pub(super) journal: Option<AttemptJournal>,
    /// The modes that new directories get in the end.
    planned_modes: HashMap<PathBuf, u32>,
    pub(super) dirty: HashMap<PathBuf, DirectoryIdentity>,
    /// The directory of the last changes, if it is read-only. Changes usually come in a row
    /// for each directory, and every new temporary mode has to be recorded durably.
    writable: Option<WritableDirGuard>,
    #[cfg(test)]
    pub(super) sync_hook: Option<Arc<dyn Fn(&Path) -> Result<()> + Send + Sync>>,
    #[cfg(test)]
    before_retirement_hook: Option<Arc<dyn Fn(&Path) -> Result<()> + Send + Sync>>,
    #[cfg(test)]
    after_retirement_verify_hook: Option<Arc<dyn Fn(&Path) -> Result<()> + Send + Sync>>,
    #[cfg(test)]
    before_namespace_mutation_hook: Option<Arc<dyn Fn(&Path) -> Result<()> + Send + Sync>>,
    #[cfg(test)]
    pub(super) after_namespace_mutation_hook:
        Option<Arc<dyn Fn(&Path) -> Result<()> + Send + Sync>>,
}

pub(super) struct MutationDurabilityToken {
    path: PathBuf,
    mutation_path: PathBuf,
    identity: DirectoryIdentity,
    directory: fs::File,
    name: std::ffi::CString,
}

pub(super) struct DirectoryRetirementToken {
    path: PathBuf,
    pub(super) identity: DirectoryIdentity,
    directory: fs::File,
    #[cfg(target_vendor = "apple")]
    retained_path: Vec<u8>,
}

fn mutation_name(mutated_path: &Path) -> Result<std::ffi::CString> {
    path_component_cstring(
        mutated_path.file_name().ok_or_else(|| {
            eyre!(
                "mutation path {} has no final component",
                mutated_path.display()
            )
        })?,
        "mutation path component",
    )
}

impl MutationDurabilityLedger {
    /// Create a ledger that does not record anything in a journal.
    pub(crate) fn new(root: SyncRoot) -> Self {
        Self {
            root,
            journal: None,
            planned_modes: HashMap::new(),
            dirty: HashMap::new(),
            writable: None,
            #[cfg(test)]
            sync_hook: None,
            #[cfg(test)]
            before_retirement_hook: None,
            #[cfg(test)]
            after_retirement_verify_hook: None,
            #[cfg(test)]
            before_namespace_mutation_hook: None,
            #[cfg(test)]
            after_namespace_mutation_hook: None,
        }
    }

    pub(crate) fn with_journal(
        root: SyncRoot,
        journal: AttemptJournal,
        actions: &[Action],
    ) -> Self {
        let planned_modes = actions
            .iter()
            .filter_map(applied_change)
            .filter_map(|change| match change {
                Change::Added(new) => Some(new),
                Change::Modified(old, new) if !old.is_dir() => Some(new),
                _ => None,
            })
            .filter(|new| new.is_dir())
            .map(|new| (new.path().clone(), synced_mode(new.mode())))
            .collect();
        Self {
            journal: Some(journal),
            planned_modes,
            ..Self::new(root)
        }
    }

    pub(super) fn record_restored_mode(
        &self,
        path: &Path,
        identity: DirectoryIdentity,
    ) -> Result<()> {
        record_dir_mode_restored(self.journal.as_ref(), self.root.path(), path, identity)
    }

    /// Record the mode that a new directory gets in the end. Losing the record along
    /// with the directory in a power failure does no harm.
    fn record_new_directory(
        &self,
        path: &Path,
        identity: DirectoryIdentity,
        private_mode: u32,
    ) -> Result<()> {
        let root = self.root.path();
        let intended = path
            .strip_prefix(root)
            .ok()
            .and_then(|path| self.planned_modes.get(path));
        let Some(intended) = intended else {
            return Ok(());
        };
        let mode = DirMode {
            identity,
            temporary: private_mode,
            intended: *intended,
        };
        record_dir_mode(self.journal.as_ref(), root, path, mode, false)
    }

    /// Open a directory to change what is in it. If it is read-only, it stays writable
    /// until another directory takes its place here, or `release_writable`.
    pub(super) fn make_writable(
        &mut self,
        path: &Path,
        expected: Option<DirectoryIdentity>,
    ) -> Result<fs::File> {
        self.release_writable_unless(path)?;
        let (directory, guard) =
            WritableDirGuard::new_with_expected(&self.root, path, expected, self.journal.as_ref())?;
        if let Some(guard) = guard {
            // Somebody made the directory read-only again: that is its mode now.
            if let Some(mut previous) = self.writable.take() {
                if same_directory(&previous.directory, &guard.directory)? {
                    previous.path.clear();
                }
            }
            self.writable = Some(guard);
        }
        Ok(directory)
    }

    pub(super) fn release_writable(&mut self) -> Result<()> {
        restore_parent_guard(self.writable.take())
    }

    /// Release any directory but this one, whose own mode does not matter now.
    pub(super) fn release_writable_unless(&mut self, path: &Path) -> Result<()> {
        match &self.writable {
            Some(guard) if guard.path != path => self.release_writable(),
            _ => Ok(()),
        }
    }

    /// Prepare to add, remove, or rename `mutated_path` in its parent.
    pub(super) fn prepare_parent(
        &mut self,
        mutated_path: &Path,
    ) -> Result<MutationDurabilityToken> {
        let parent = output_parent(mutated_path);
        let directory = self.make_writable(parent, None).wrap_err_with(|| {
            format!(
                "unable to open mutation parent directory {}",
                parent.display()
            )
        })?;
        self.prepare_retained(
            parent,
            directory,
            mutation_name(mutated_path)?,
            mutated_path.to_path_buf(),
        )
    }

    /// Prepare to change only the metadata of `mutated_path`, which its parent
    /// need not be writable for.
    pub(super) fn prepare_metadata_parent(
        &mut self,
        mutated_path: &Path,
    ) -> Result<MutationDurabilityToken> {
        let parent = output_parent(mutated_path);
        let directory = self.root.open_directory(parent).wrap_err_with(|| {
            format!(
                "unable to open mutation parent directory {}",
                parent.display()
            )
        })?;
        self.prepare_retained(
            parent,
            directory,
            mutation_name(mutated_path)?,
            mutated_path.to_path_buf(),
        )
    }

    pub(super) fn prepare_retained(
        &mut self,
        path: &Path,
        directory: fs::File,
        name: std::ffi::CString,
        mutation_path: PathBuf,
    ) -> Result<MutationDurabilityToken> {
        let identity = directory_identity(&directory, path, "mutation parent directory")?;
        verify_path_identity(path, &directory, "mutation parent directory")?;
        if self
            .dirty
            .get(path)
            .is_some_and(|recorded| *recorded != identity)
        {
            return Err(eyre!(
                "mutation parent path {} no longer refers to its recorded directory",
                path.display()
            ));
        }
        self.dirty
            .try_reserve(1)
            .map_err(|error| eyre!("unable to reserve mutation durability ledger: {error}"))?;
        Ok(MutationDurabilityToken {
            path: path.to_path_buf(),
            mutation_path,
            identity,
            directory,
            name,
        })
    }

    pub(super) fn arm(&mut self, token: MutationDurabilityToken) -> Result<()> {
        verify_directory_handle_identity(
            &token.directory,
            token.identity,
            &token.path,
            "mutation parent directory",
        )?;
        verify_path_identity(&token.path, &token.directory, "mutation parent directory")?;
        self.dirty.insert(token.path, token.identity);
        Ok(())
    }

    pub(super) fn before_namespace_mutation(&self, _path: &Path) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = &self.before_namespace_mutation_hook {
            hook(_path)?;
        }
        Ok(())
    }

    pub(super) fn after_namespace_mutation(&self, _path: &Path) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = &self.after_namespace_mutation_hook {
            hook(_path)?;
        }
        Ok(())
    }

    pub(super) fn unlink_staged(
        &mut self,
        token: MutationDurabilityToken,
        flags: libc::c_int,
    ) -> Result<()> {
        self.before_namespace_mutation(&token.mutation_path)?;
        unlinkat(token.directory.as_raw_fd(), &token.name, flags)?;
        self.after_namespace_mutation(&token.mutation_path)?;
        self.arm(token)
    }

    pub(super) fn unlink_staged_unarmed(
        &self,
        token: &MutationDurabilityToken,
        flags: libc::c_int,
    ) -> Result<()> {
        self.before_namespace_mutation(&token.mutation_path)?;
        unlinkat(token.directory.as_raw_fd(), &token.name, flags)?;
        self.after_namespace_mutation(&token.mutation_path)
    }

    pub(super) fn symlink_staged(
        &mut self,
        token: MutationDurabilityToken,
        target: &Path,
    ) -> Result<()> {
        let target = std::ffi::CString::new(target.as_os_str().as_bytes())
            .map_err(|_| eyre!("symlink target contains an interior NUL byte"))?;
        self.before_namespace_mutation(&token.mutation_path)?;
        cvt(unsafe {
            libc::symlinkat(
                target.as_ptr(),
                token.directory.as_raw_fd(),
                token.name.as_ptr(),
            )
        })?;
        self.after_namespace_mutation(&token.mutation_path)?;
        self.arm(token)
    }

    pub(super) fn symlink_times_staged(
        &mut self,
        token: MutationDurabilityToken,
        requested_mtime: i64,
    ) -> Result<libc::stat> {
        verify_directory_handle_identity(
            &token.directory,
            token.identity,
            &token.path,
            "symlink metadata parent directory",
        )?;
        verify_path_identity(
            &token.path,
            &token.directory,
            "symlink metadata parent directory",
        )?;
        let before =
            fstatat_nofollow(token.directory.as_raw_fd(), &token.name).wrap_err_with(|| {
                format!(
                    "failed to read metadata for {}",
                    token.mutation_path.display()
                )
            })?;
        if before.st_mode & libc::S_IFMT != libc::S_IFLNK {
            return Err(eyre!(
                "metadata target {} is not a symlink",
                token.mutation_path.display()
            ));
        }
        if before.st_nlink > 1 {
            return Err(new_hard_link_error(&token.mutation_path));
        }
        self.before_namespace_mutation(&token.mutation_path)?;
        // A concurrent final-component replacement may receive this update, but
        // the exact post-stat below rejects it before the ledger can be armed.
        let update = set_symlink_mtime_at(
            token.directory.as_raw_fd(),
            &token.name,
            requested_mtime,
            &token.mutation_path,
        );
        let restore = self.after_namespace_mutation(&token.mutation_path);
        update?;
        restore?;
        verify_directory_handle_identity(
            &token.directory,
            token.identity,
            &token.path,
            "symlink metadata parent directory",
        )?;
        verify_path_identity(
            &token.path,
            &token.directory,
            "symlink metadata parent directory",
        )?;
        let after =
            fstatat_nofollow(token.directory.as_raw_fd(), &token.name).wrap_err_with(|| {
                format!(
                    "failed to verify metadata for {}",
                    token.mutation_path.display()
                )
            })?;
        let after_mtime = stat_mtime_timespec(&after);
        if after.st_mode & libc::S_IFMT != libc::S_IFLNK
            || after.st_mode & libc::S_IFMT != before.st_mode & libc::S_IFMT
            || after.st_dev != before.st_dev
            || after.st_ino != before.st_ino
            || i64::from(after_mtime.tv_sec) != requested_mtime
            || after_mtime.tv_nsec != 0
        {
            return Err(eyre!(
                "symlink metadata target {} changed identity or did not keep the requested mtime",
                token.mutation_path.display()
            ));
        }
        self.arm(token)?;
        Ok(after)
    }

    fn mkdir_private_staged(&mut self, token: MutationDurabilityToken) -> Result<fs::File> {
        self.mkdir_private_staged_with_creation_mode(token, 0o700)
    }

    fn mkdir_private_staged_with_creation_mode(
        &mut self,
        token: MutationDurabilityToken,
        creation_mode: u32,
    ) -> Result<fs::File> {
        self.before_namespace_mutation(&token.mutation_path)?;
        cvt(unsafe {
            libc::mkdirat(
                token.directory.as_raw_fd(),
                token.name.as_ptr(),
                creation_mode as libc::mode_t,
            )
        })?;
        let created =
            fstatat_nofollow(token.directory.as_raw_fd(), &token.name).wrap_err_with(|| {
                format!(
                    "failed to inspect newly created directory {}",
                    token.mutation_path.display()
                )
            })?;
        if created.st_mode & libc::S_IFMT != libc::S_IFDIR {
            return Err(eyre!(
                "new directory path {} is not a directory",
                token.mutation_path.display()
            ));
        }
        let parent = token.directory.try_clone().wrap_err_with(|| {
            format!(
                "failed to retain parent of newly created directory {}",
                token.mutation_path.display()
            )
        })?;
        let name = token.name.clone();
        let path = token.mutation_path.clone();
        let private_mode = 0o700u32 | (created.st_mode as u32 & 0o2000);
        self.after_namespace_mutation(&path)?;
        self.arm(token)?;
        cvt(unsafe {
            libc::fchmodat(
                parent.as_raw_fd(),
                name.as_ptr(),
                private_mode as libc::mode_t,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })
        .wrap_err_with(|| {
            format!(
                "failed to normalize directory permissions {}",
                path.display()
            )
        })?;
        let normalized = fstatat_nofollow(parent.as_raw_fd(), &name).wrap_err_with(|| {
            format!(
                "failed to verify new directory permissions {}",
                path.display()
            )
        })?;
        verify_stat_identity(&created, &normalized, libc::S_IFDIR, &path, "new directory")?;
        self.record_new_directory(
            &path,
            DirectoryIdentity {
                dev: created.st_dev as u64,
                ino: created.st_ino as u64,
            },
            normalized.st_mode as u32 & 0o7777,
        )?;
        // Some filesystems clear an inherited setgid bit when the caller is
        // not a member of the inherited group. The private permission bits
        // must still be exact; either setgid state is safe.
        if normalized.st_mode as u32 & 0o5777 != 0o700 {
            return Err(eyre!(
                "new directory {} has mode {:o}, expected private mode 0700 with optional setgid",
                path.display(),
                normalized.st_mode as u32 & 0o7777
            ));
        }
        let directory = openat_file(
            parent.as_raw_fd(),
            &name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
        .wrap_err_with(|| format!("failed to open new directory {}", path.display()))?;
        let opened = directory
            .metadata()
            .wrap_err_with(|| format!("failed to inspect new directory {}", path.display()))?;
        if opened.dev() != created.st_dev as u64 || opened.ino() != created.st_ino as u64 {
            return Err(eyre!(
                "new directory {} changed identity before it could be retained",
                path.display()
            ));
        }
        Ok(directory)
    }

    pub(super) fn rename_staged_same_parent(
        &self,
        token: &MutationDurabilityToken,
        destination: &std::ffi::CStr,
    ) -> Result<()> {
        self.before_namespace_mutation(&token.mutation_path)?;
        cvt(unsafe {
            libc::renameat(
                token.directory.as_raw_fd(),
                token.name.as_ptr(),
                token.directory.as_raw_fd(),
                destination.as_ptr(),
            )
        })?;
        self.after_namespace_mutation(&token.mutation_path)
    }

    pub(super) fn mark_synced(&mut self, path: &Path, identity: DirectoryIdentity) {
        if self.dirty.get(path) == Some(&identity) {
            self.dirty.remove(path);
        }
    }

    pub(super) fn prepare_retirement(&self, path: &Path) -> Result<DirectoryRetirementToken> {
        let directory = self
            .root
            .open_directory(path)
            .wrap_err_with(|| format!("unable to open retiring directory {}", path.display()))?;
        let identity = directory_identity(&directory, path, "retiring directory")?;
        verify_path_identity(path, &directory, "retiring directory")?;
        if self
            .dirty
            .get(path)
            .is_some_and(|recorded| *recorded != identity)
        {
            return Err(eyre!(
                "retiring directory path {} does not match its dirty durability identity",
                path.display()
            ));
        }
        Ok(DirectoryRetirementToken {
            path: path.to_path_buf(),
            identity,
            #[cfg(target_vendor = "apple")]
            retained_path: retained_directory_path(&directory, path)?,
            directory,
        })
    }

    pub(super) fn before_retirement(&self, _path: &Path) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = &self.before_retirement_hook {
            hook(_path)?;
        }
        Ok(())
    }

    pub(super) fn after_retirement_verify(&self, _path: &Path) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = &self.after_retirement_verify_hook {
            hook(_path)?;
        }
        Ok(())
    }

    fn retire_matching(&mut self, path: &Path, identity: DirectoryIdentity) -> Result<()> {
        match self.dirty.get(path) {
            Some(recorded) if *recorded != identity => Err(eyre!(
                "retiring directory path {} does not match its dirty durability identity",
                path.display()
            )),
            Some(_) => {
                self.dirty.remove(path);
                Ok(())
            }
            None => Ok(()),
        }
    }

    pub(crate) fn sync_remaining(&mut self) -> Result<()> {
        self.release_writable()?;
        let mut dirty = Vec::new();
        dirty
            .try_reserve(self.dirty.len())
            .map_err(|error| eyre!("unable to reserve directory durability barriers: {error}"))?;
        dirty.extend(
            self.dirty
                .iter()
                .map(|(path, identity)| (path.clone(), *identity)),
        );
        dirty.sort_by(|(left, _), (right, _)| {
            right
                .components()
                .count()
                .cmp(&left.components().count())
                .then_with(|| left.cmp(right))
        });
        for (path, identity) in dirty {
            #[cfg(test)]
            if let Some(hook) = &self.sync_hook {
                hook(&path)?;
            }
            self.sync_directory(&path, identity)?;
            self.mark_synced(&path, identity);
        }
        Ok(())
    }

    fn sync_directory(&self, path: &Path, expected: DirectoryIdentity) -> Result<()> {
        let access = self.root.open_directory(path).wrap_err_with(|| {
            format!(
                "unable to reopen published destination parent {}",
                path.display()
            )
        })?;
        sync_retained_directory(
            path,
            &access,
            Some(expected),
            self.journal
                .as_ref()
                .map(|journal| (journal, self.root.path())),
            "published destination parent",
        )
    }
}

/// Record a directory mode in the journal, if there is one.
pub(super) fn record_dir_mode(
    journal: Option<&AttemptJournal>,
    root: &Path,
    path: &Path,
    mode: DirMode,
    durable: bool,
) -> Result<()> {
    let Some(journal) = journal else {
        return Ok(());
    };
    let path = path
        .strip_prefix(root)
        .wrap_err_with(|| format!("{} is not inside of the sync root", path.display()))?;
    journal.write(|journal| journal.record_dir_mode(path, mode, durable))
}

fn same_directory(left: &fs::File, right: &fs::File) -> Result<bool> {
    let (left, right) = (left.metadata()?, right.metadata()?);
    Ok((left.dev(), left.ino()) == (right.dev(), right.ino()))
}

/// Forget about a recorded mode if the directory does not have the temporary one, because
/// setting it failed or someone has set another. Recovery must not mistake that mode for
/// Duet's if someone chooses it later. In doubt, the record stays.
pub(crate) fn retire_dir_mode(
    journal: Option<&AttemptJournal>,
    root: &Path,
    path: &Path,
    mode: DirMode,
) {
    let retired = fs::symlink_metadata(path).is_ok_and(|metadata| {
        metadata.is_dir()
            && (metadata.dev(), metadata.ino()) == (mode.identity.dev, mode.identity.ino)
            && !mode.is_temporary(metadata.mode())
    });
    if retired && record_dir_mode_restored(journal, root, path, mode.identity).is_ok() {
        let directory = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path);
        // This is not possible for all modes, and changing them again is what just failed.
        if let Ok(directory) = directory {
            let _ = directory.sync_all();
        }
    }
}

/// Note that a directory has its intended mode again.
pub(super) fn record_dir_mode_restored(
    journal: Option<&AttemptJournal>,
    root: &Path,
    path: &Path,
    identity: DirectoryIdentity,
) -> Result<()> {
    let Some(journal) = journal else {
        return Ok(());
    };
    let path = path
        .strip_prefix(root)
        .wrap_err_with(|| format!("{} is not inside of the sync root", path.display()))?;
    journal.write(|journal| journal.record_dir_mode_restored(path, identity))
}

impl DirectoryRetirementToken {
    pub(super) fn verify_source(&self) -> Result<()> {
        verify_directory_handle_identity(
            &self.directory,
            self.identity,
            &self.path,
            "retiring directory",
        )?;
        verify_path_identity(&self.path, &self.directory, "retiring directory")
    }

    pub(super) fn finish_removed(self, ledger: &mut MutationDurabilityLedger) -> Result<()> {
        verify_directory_handle_identity(
            &self.directory,
            self.identity,
            &self.path,
            "removed directory",
        )?;
        #[cfg(not(target_vendor = "apple"))]
        verify_retained_directory_unlinked(&self.directory, &self.path)?;
        #[cfg(target_vendor = "apple")]
        verify_retained_directory_unlinked(&self.directory, &self.path, &self.retained_path)?;
        verify_retired_source_absent(&ledger.root, &self.path)?;
        // This is the final proof available without locking an externally mutable
        // namespace; a hostile process can still relink after this check.
        ledger.retire_matching(&self.path, self.identity)
    }

    pub(super) fn finish_renamed(
        self,
        destination: &Path,
        ledger: &mut MutationDurabilityLedger,
    ) -> Result<()> {
        verify_directory_handle_identity(
            &self.directory,
            self.identity,
            destination,
            "quarantined directory",
        )?;
        verify_path_identity(destination, &self.directory, "quarantined directory")?;
        verify_retired_source_absent(&ledger.root, &self.path)?;
        ledger.retire_matching(&self.path, self.identity)
    }
}

// Unix keeps an open descriptor valid after rmdir. Platforms that clear nlink
// can distinguish that inode from a renamed original directly. macOS retains
// the old directory nlink, so F_GETPATH must instead report no live pathname.
#[cfg(not(target_vendor = "apple"))]
fn verify_retained_directory_unlinked(directory: &fs::File, path: &Path) -> Result<()> {
    let metadata = directory
        .metadata()
        .wrap_err_with(|| format!("unable to inspect removed directory {}", path.display()))?;
    if metadata.nlink() != 0 {
        return Err(eyre!(
            "removed directory inode for {} is still linked (link count {})",
            path.display(),
            metadata.nlink()
        ));
    }
    Ok(())
}

#[cfg(target_vendor = "apple")]
fn retained_directory_path(directory: &fs::File, path: &Path) -> Result<Vec<u8>> {
    let mut retained_path = [0_u8; libc::PATH_MAX as usize];
    let result = unsafe {
        libc::fcntl(
            directory.as_raw_fd(),
            libc::F_GETPATH,
            retained_path.as_mut_ptr(),
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error()).wrap_err_with(|| {
            format!(
                "unable to capture retiring directory pathname for {}",
                path.display()
            )
        });
    }
    let end = retained_path
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(retained_path.len());
    Ok(retained_path[..end].to_vec())
}

#[cfg(target_vendor = "apple")]
fn verify_retained_directory_unlinked(
    directory: &fs::File,
    path: &Path,
    expected_retained_path: &[u8],
) -> Result<()> {
    let mut retained_path = [0_u8; libc::PATH_MAX as usize];
    let result = unsafe {
        libc::fcntl(
            directory.as_raw_fd(),
            libc::F_GETPATH,
            retained_path.as_mut_ptr(),
        )
    };
    if result == 0 {
        let end = retained_path
            .iter()
            .position(|byte| *byte == 0)
            .unwrap_or(retained_path.len());
        if retained_path[..end] == *expected_retained_path {
            return Ok(());
        }
        return Err(eyre!(
            "removed directory inode for {} is still linked at {}",
            path.display(),
            String::from_utf8_lossy(&retained_path[..end])
        ));
    }
    let error = io::Error::last_os_error();
    if error.kind() == io::ErrorKind::NotFound {
        Ok(())
    } else {
        Err(error).wrap_err_with(|| {
            format!(
                "unable to verify removed directory inode for {}",
                path.display()
            )
        })
    }
}

fn verify_retired_source_absent(root: &SyncRoot, path: &Path) -> Result<()> {
    match root.stat(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error)
            .wrap_err_with(|| format!("unable to verify retired directory {}", path.display())),
        Ok(_) => Err(eyre!(
            "retired directory source path {} was replaced during mutation",
            path.display()
        )),
    }
}

pub(crate) fn sync_directory(path: &Path) -> Result<()> {
    let access = open_directory_for_access(path)
        .wrap_err_with(|| format!("unable to open directory for syncing {}", path.display()))?;
    sync_retained_directory(path, &access, None, None, "directory being synced")
}

/// Sync a directory that may not be readable, which needs a temporary mode. That is
/// recorded in the given journal, together with its sync root.
pub(crate) fn sync_retained_directory(
    path: &Path,
    access: &fs::File,
    expected: Option<DirectoryIdentity>,
    journal: Option<(&AttemptJournal, &Path)>,
    description: &str,
) -> Result<()> {
    verify_path_identity(path, access, description)?;
    if let Some(expected) = expected {
        verify_directory_handle_identity(access, expected, path, description)?;
    }
    match access.sync_all() {
        Ok(()) => {
            verify_path_identity(path, access, description)?;
            return Ok(());
        }
        Err(error) if access_descriptor_needs_readable_sync(&error) => {}
        Err(error) => {
            return Err(error)
                .wrap_err_with(|| format!("unable to sync directory {}", path.display()));
        }
    }

    let (journal, root) = journal.unzip();
    verify_path_identity(path, access, description)?;
    let readable = reopen_readable(journal, root.unwrap_or(path), path, access)?;
    verify_same_directory_handles(&access, &readable, path, "directory being synced")?;
    if let Some(expected) = expected {
        verify_directory_handle_identity(&readable, expected, path, description)?;
    }
    verify_path_identity(path, &readable, description)?;
    readable
        .sync_all()
        .wrap_err_with(|| format!("unable to sync directory {}", path.display()))?;
    verify_path_identity(path, &readable, description)
}

/// Open a directory for reading. If its mode does not allow that, it gets another one for
/// a moment.
pub(super) fn reopen_readable(
    journal: Option<&AttemptJournal>,
    root: &Path,
    path: &Path,
    access: &fs::File,
) -> Result<fs::File> {
    let context = || format!("unable to reopen directory {}", path.display());
    let error = match open_listing_of(access) {
        Ok(readable) => return Ok(readable),
        Err(error) => error,
    };
    let metadata = Stat::of(access).wrap_err_with(context)?;
    let original_mode = metadata.mode() & 0o7777;
    let mode = DirMode {
        identity: DirectoryIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
        },
        temporary: original_mode | 0o500,
        intended: original_mode,
    };
    if error.kind() != io::ErrorKind::PermissionDenied || mode.temporary == mode.intended {
        return Err(error).wrap_err_with(context);
    }

    record_dir_mode(journal, root, path, mode, true)?;
    let set_mode = |step: ReopenStep, mode| {
        step.check()?;
        set_retained_mode(access, mode, path)
    };
    let readable = set_mode(ReopenStep::Widen, mode.temporary).and_then(|()| {
        ReopenStep::Open.check()?;
        Ok(open_listing_of(access)?)
    });
    let restored = set_mode(ReopenStep::Restore, mode.intended)
        .or_else(|error| set_mode(ReopenStep::RestoreAgain, mode.intended).map_err(|_| error));
    let readable = readable.and_then(|readable| restored.map(|()| readable));
    if readable.is_err() {
        retire_dir_mode(journal, root, path, mode);
    }
    let readable = readable.wrap_err_with(context)?;
    record_dir_mode_restored(journal, root, path, mode.identity)?;
    readable.sync_all().wrap_err_with(context)?;
    Ok(readable)
}

/// Where tests can make `reopen_readable` fail.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReopenStep {
    Widen,
    Open,
    Restore,
    RestoreAgain,
}

impl ReopenStep {
    fn check(self) -> Result<()> {
        #[cfg(test)]
        if tests::FAILING_REOPEN_STEPS.with(|steps| steps.get().contains(&self)) {
            return Err(eyre!("injected failure"));
        }
        Ok(())
    }
}

pub(super) fn ensure_parent_directory_staged(
    path: &Path,
    ledger: &mut MutationDurabilityLedger,
) -> Result<()> {
    let parent = output_parent(path);
    let existing = nearest_existing_directory(&ledger.root, parent)
        .wrap_err_with(|| format!("destination parent directory of {}", path.display()))?;
    let missing = parent
        .ancestors()
        .take_while(|directory| *directory != existing)
        .collect::<Vec<_>>();
    for directory in missing.into_iter().rev() {
        create_private_directory_staged(directory, ledger)?;
    }
    Ok(())
}

pub(super) fn create_private_directory_staged(
    path: &Path,
    ledger: &mut MutationDurabilityLedger,
) -> Result<()> {
    let token = ledger.prepare_parent(path)?;
    let directory = ledger
        .mkdir_private_staged(token)
        .wrap_err_with(|| format!("failed to create directory {}", path.display()))?;
    normalize_private_directory_file(&directory, path)
}

fn normalize_private_directory_file(directory: &fs::File, path: &Path) -> Result<()> {
    let meta = directory
        .metadata()
        .wrap_err_with(|| format!("failed to inspect new directory {}", path.display()))?;
    if !meta.is_dir() {
        return Err(eyre!(
            "new directory path {} is not a directory",
            path.display()
        ));
    }
    let private_mode = 0o700 | (meta.mode() & 0o2000);
    directory
        .set_permissions(fs::Permissions::from_mode(private_mode))
        .wrap_err_with(|| {
            format!(
                "failed to normalize directory permissions {}",
                path.display()
            )
        })
}

#[cfg(test)]
mod tests;
