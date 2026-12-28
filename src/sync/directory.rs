//! Directory handles: their identity, their modes, and access to them.

use color_eyre::eyre::{eyre, Result, WrapErr};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Path, PathBuf};

use crate::journal::{AttemptJournal, DirMode};
use crate::root::{
    cvt, directory_access_flag, fstatat_nofollow, open_directory_at, openat_file, Stat, SyncRoot,
    DOT,
};

use super::durability::{record_dir_mode, record_dir_mode_restored, retire_dir_mode};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DirectoryIdentity {
    pub dev: u64,
    pub ino: u64,
}

pub(super) fn directory_identity(
    directory: &fs::File,
    path: &Path,
    description: &str,
) -> Result<DirectoryIdentity> {
    let metadata = directory
        .metadata()
        .wrap_err_with(|| format!("failed to inspect {} {}", description, path.display()))?;
    if !metadata.is_dir() {
        return Err(eyre!(
            "{} {} is not a directory",
            description,
            path.display()
        ));
    }
    Ok(DirectoryIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

pub(crate) fn directory_path_identity(
    root: &SyncRoot,
    path: &Path,
    description: &str,
) -> Result<DirectoryIdentity> {
    let metadata = root
        .stat(path)
        .wrap_err_with(|| format!("failed to inspect {} {}", description, path.display()))?;
    if !metadata.is_dir() {
        return Err(eyre!(
            "{} {} is not a directory",
            description,
            path.display()
        ));
    }
    Ok(DirectoryIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

pub(super) fn verify_directory_handle_identity(
    directory: &fs::File,
    expected: DirectoryIdentity,
    path: &Path,
    description: &str,
) -> Result<()> {
    let actual = directory_identity(directory, path, description)?;
    if actual != expected {
        return Err(eyre!(
            "{} path {} no longer refers to the recorded directory",
            description,
            path.display()
        ));
    }
    Ok(())
}

pub(super) fn owner_writable(mode: u32) -> bool {
    mode & 0o200 != 0
}

fn owner_write_execute(mode: u32) -> bool {
    mode & 0o300 == 0o300
}

pub(super) fn is_owned(metadata: &Stat) -> bool {
    metadata.uid() == unsafe { libc::geteuid() }
}

/// Whether entries can be changed in a directory without changing its mode first. `open`
/// provides a handle to the inspected directory.
pub(super) fn directory_is_writable<E>(
    metadata: &Stat,
    open: impl FnOnce() -> std::result::Result<fs::File, E>,
) -> bool {
    if is_owned(metadata) {
        return owner_write_execute(metadata.mode());
    }
    // Groups, ACLs, and privileges decide about the directories of other users.
    open().is_ok_and(|directory| {
        let access = libc::W_OK | libc::X_OK;
        unsafe { libc::faccessat(directory.as_raw_fd(), DOT.as_ptr(), access, 0) == 0 }
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FileIdentity {
    pub dev: u64,
    pub ino: u64,
}

pub(crate) fn output_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

pub(crate) fn restore_parent_guard(parent_guard: Option<WritableDirGuard>) -> Result<()> {
    if let Some(guard) = parent_guard {
        guard.restore()?;
    }
    Ok(())
}

pub(crate) fn path_component_cstring(
    component: &std::ffi::OsStr,
    description: &str,
) -> Result<std::ffi::CString> {
    if component.is_empty()
        || component == "."
        || component == ".."
        || component.as_bytes().contains(&b'/')
    {
        return Err(eyre!("{} is not an exact path component", description));
    }
    std::ffi::CString::new(component.as_bytes())
        .map_err(|_| eyre!("{} contains an interior NUL byte", description))
}

pub(super) fn unlink_file_at_identity(
    directory: RawFd,
    name: &std::ffi::CStr,
    identity: FileIdentity,
) -> io::Result<bool> {
    let current = match fstatat_nofollow(directory, name) {
        Ok(current) => current,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    if current.st_mode & libc::S_IFMT != libc::S_IFREG
        || current.st_dev as u64 != identity.dev
        || current.st_ino as u64 != identity.ino
    {
        return Ok(false);
    }
    unlinkat(directory, name, 0)?;
    Ok(true)
}

pub(super) fn verify_stat_identity(
    expected: &libc::stat,
    actual: &libc::stat,
    expected_type: libc::mode_t,
    path: &Path,
    description: &str,
) -> Result<()> {
    if actual.st_mode & libc::S_IFMT != expected_type
        || actual.st_dev != expected.st_dev
        || actual.st_ino != expected.st_ino
    {
        return Err(eyre!(
            "{} path {} no longer refers to the retained object",
            description,
            path.display()
        ));
    }
    Ok(())
}

pub(super) fn verify_retained_directory_at_identity(
    parent: &fs::File,
    name: &std::ffi::CStr,
    retained: &fs::File,
    created: &libc::stat,
    path: &Path,
    description: &str,
) -> Result<()> {
    let retained_meta = retained.metadata().wrap_err_with(|| {
        format!(
            "failed to inspect retained {} {}",
            description,
            path.display()
        )
    })?;
    if !retained_meta.is_dir()
        || retained_meta.dev() != created.st_dev as u64
        || retained_meta.ino() != created.st_ino as u64
    {
        return Err(eyre!(
            "{} handle {} does not refer to the newly created directory",
            description,
            path.display()
        ));
    }
    let current = fstatat_nofollow(parent.as_raw_fd(), name)
        .wrap_err_with(|| format!("failed to inspect {} path {}", description, path.display()))?;
    verify_stat_identity(created, &current, libc::S_IFDIR, path, description)
}

pub(crate) fn unlinkat(
    directory: RawFd,
    name: &std::ffi::CStr,
    flags: libc::c_int,
) -> io::Result<()> {
    cvt(unsafe { libc::unlinkat(directory, name.as_ptr(), flags) })
}

pub(super) fn verify_directory_at_identity(
    parent: &fs::File,
    name: &std::ffi::CStr,
    directory: &fs::File,
    path: &Path,
) -> Result<()> {
    let expected = directory
        .metadata()
        .wrap_err_with(|| format!("failed to inspect temporary directory {}", path.display()))?;
    let actual = fstatat_nofollow(parent.as_raw_fd(), name).wrap_err_with(|| {
        format!(
            "failed to inspect temporary directory path {}",
            path.display()
        )
    })?;
    if actual.st_mode & libc::S_IFMT != libc::S_IFDIR
        || actual.st_dev as u64 != expected.dev()
        || actual.st_ino as u64 != expected.ino()
    {
        return Err(eyre!(
            "temporary directory path {} no longer refers to the retained directory",
            path.display()
        ));
    }
    Ok(())
}

/// Fail if `path` no longer leads to the directory that `retained` refers to. This looks
/// up the whole path again, unlike everything that reads or changes the directory: only
/// that notices if something above it was moved, even the sync root itself.
pub(crate) fn verify_path_identity(
    path: &Path,
    retained: &fs::File,
    description: &str,
) -> Result<()> {
    verify_path_identity_and_get(path, retained, description).map(|_| ())
}

fn verify_path_identity_and_get(
    path: &Path,
    retained: &fs::File,
    description: &str,
) -> Result<DirectoryIdentity> {
    let expected = retained.metadata().wrap_err_with(|| {
        format!(
            "failed to inspect retained {} {}",
            description,
            path.display()
        )
    })?;
    let actual = fs::symlink_metadata(path)
        .wrap_err_with(|| format!("failed to inspect {} path {}", description, path.display()))?;
    if !actual.is_dir() || actual.dev() != expected.dev() || actual.ino() != expected.ino() {
        return Err(eyre!(
            "{} path {} no longer refers to the retained directory",
            description,
            path.display()
        ));
    }
    Ok(DirectoryIdentity {
        dev: expected.dev(),
        ino: expected.ino(),
    })
}

pub(super) fn verify_same_directory_handles(
    expected: &fs::File,
    actual: &fs::File,
    path: &Path,
    description: &str,
) -> Result<()> {
    let expected = expected.metadata().wrap_err_with(|| {
        format!(
            "failed to inspect retained {} {}",
            description,
            path.display()
        )
    })?;
    let actual = actual.metadata().wrap_err_with(|| {
        format!(
            "failed to inspect reopened {} {}",
            description,
            path.display()
        )
    })?;
    if !actual.is_dir() || actual.dev() != expected.dev() || actual.ino() != expected.ino() {
        return Err(eyre!(
            "{} path {} no longer refers to the retained directory",
            description,
            path.display()
        ));
    }
    Ok(())
}

pub(crate) struct WritableDirGuard {
    pub(super) path: PathBuf,
    pub(super) directory: fs::File,
    original_mode: u32,
    /// Remembers the original mode in case of a crash, together with the sync root.
    journal: Option<(AttemptJournal, PathBuf)>,
}

impl WritableDirGuard {
    pub(super) fn new(
        root: &SyncRoot,
        path: &Path,
        journal: Option<&AttemptJournal>,
    ) -> Result<(fs::File, Option<Self>)> {
        Self::new_with_expected(root, path, None, journal)
    }

    pub(super) fn new_with_expected(
        root: &SyncRoot,
        path: &Path,
        expected: Option<DirectoryIdentity>,
        journal: Option<&AttemptJournal>,
    ) -> Result<(fs::File, Option<Self>)> {
        let path_meta = root.stat(path).wrap_err_with(|| {
            format!("failed to read directory metadata for {}", path.display())
        })?;
        if !path_meta.is_dir() {
            return Err(eyre!("output parent {} is not a directory", path.display()));
        }
        if let Some(expected) = expected {
            if path_meta.dev() != expected.dev || path_meta.ino() != expected.ino {
                return Err(eyre!(
                    "output parent directory path {} no longer refers to the recorded directory",
                    path.display()
                ));
            }
        }
        let original_mode = path_meta.mode();
        if directory_is_writable(&path_meta, || root.open_directory(path)) {
            let directory = root.open_directory(path).wrap_err_with(|| {
                format!("failed to retain access to directory {}", path.display())
            })?;
            verify_path_identity(path, &directory, "output parent directory")?;
            if let Some(expected) = expected {
                verify_directory_handle_identity(
                    &directory,
                    expected,
                    path,
                    "output parent directory",
                )?;
            }
            return Ok((directory, None));
        }
        let mode = DirMode {
            identity: DirectoryIdentity {
                dev: path_meta.dev(),
                ino: path_meta.ino(),
            },
            temporary: (original_mode | 0o700) & 0o7777,
            intended: original_mode & 0o7777,
        };
        record_dir_mode(journal, root.path(), path, mode, true)?;
        let widened = Self::widen_recorded(root, path, &path_meta, expected, journal);
        if widened.is_err() {
            retire_dir_mode(journal, root.path(), path, mode);
        }
        let (directory, guard) = widened?;
        Ok((directory, Some(guard)))
    }

    fn widen_recorded(
        root: &SyncRoot,
        path: &Path,
        path_meta: &Stat,
        expected: Option<DirectoryIdentity>,
        journal: Option<&AttemptJournal>,
    ) -> Result<(fs::File, Self)> {
        let original_mode = path_meta.mode();
        let directory = match root.open_directory(path) {
            Ok(directory) => directory,
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {
                open_directory_after_bootstrap_widening(
                    root,
                    path,
                    path_meta,
                    expected,
                    original_mode,
                )?
            }
            Err(error) => {
                return Err(error).wrap_err_with(|| {
                    format!("failed to retain access to directory {}", path.display())
                })
            }
        };
        if let Err(error) = verify_path_identity(path, &directory, "output parent directory") {
            let _ = set_retained_mode(&directory, original_mode, path);
            return Err(error);
        }
        if let Some(expected) = expected {
            if let Err(error) = verify_directory_handle_identity(
                &directory,
                expected,
                path,
                "output parent directory",
            ) {
                let _ = set_retained_mode(&directory, original_mode, path);
                return Err(error);
            }
        }
        if let Err(error) = set_retained_mode(&directory, original_mode | 0o700, path) {
            let _ = set_retained_mode(&directory, original_mode, path);
            return Err(error).wrap_err_with(|| {
                format!(
                    "failed to make directory writable for sync {}",
                    path.display()
                )
            });
        }
        if let Err(error) = verify_path_identity(path, &directory, "output parent directory") {
            let _ = set_retained_mode(&directory, original_mode, path);
            return Err(error);
        }
        let guard_directory = match directory.try_clone() {
            Ok(directory) => directory,
            Err(error) => {
                let _ = set_retained_mode(&directory, original_mode, path);
                return Err(error).wrap_err_with(|| {
                    format!("failed to retain directory handle for {}", path.display())
                });
            }
        };
        Ok((
            directory,
            Self {
                path: path.to_path_buf(),
                directory: guard_directory,
                original_mode,
                journal: journal.map(|journal| (journal.clone(), root.path().to_path_buf())),
            },
        ))
    }

    /// Make the sync root itself writable.
    pub(crate) fn from_retained(
        path: &Path,
        directory: &fs::File,
        journal: Option<&AttemptJournal>,
    ) -> Result<Option<Self>> {
        verify_path_identity(path, directory, "temporary directory parent")?;
        let metadata = Stat::of(directory).wrap_err_with(|| {
            format!(
                "failed to inspect directory permissions for {}",
                path.display()
            )
        })?;
        let original_mode = metadata.mode() & 0o7777;
        if directory_is_writable(&metadata, || directory.try_clone()) {
            return Ok(None);
        }
        let guard_directory = directory.try_clone().wrap_err_with(|| {
            format!("failed to retain directory handle for {}", path.display())
        })?;
        let mode = DirMode {
            identity: DirectoryIdentity {
                dev: metadata.dev(),
                ino: metadata.ino(),
            },
            temporary: original_mode | 0o700,
            intended: original_mode,
        };
        record_dir_mode(journal, path, path, mode, true)?;
        let widened = set_retained_mode(directory, original_mode | 0o700, path)
            .wrap_err_with(|| {
                format!(
                    "failed to make directory writable for sync {}",
                    path.display()
                )
            })
            .and_then(|()| verify_path_identity(path, directory, "temporary directory parent"));
        if let Err(error) = widened {
            let _ = set_retained_mode(directory, original_mode, path);
            retire_dir_mode(journal, path, path, mode);
            return Err(error);
        }
        Ok(Some(Self {
            path: path.to_path_buf(),
            directory: guard_directory,
            original_mode,
            journal: journal.map(|journal| (journal.clone(), path.to_path_buf())),
        }))
    }

    pub(super) fn restore(mut self) -> Result<()> {
        self.restore_mode()?;
        verify_path_identity(&self.path, &self.directory, "output parent directory")?;
        self.path.clear();
        Ok(())
    }

    fn restore_mode(&self) -> Result<()> {
        // The original mode may not allow this.
        let readable = self
            .journal
            .as_ref()
            .map(|_| open_listing_of(&self.directory));
        let metadata = Stat::of(&self.directory)
            .wrap_err_with(|| format!("failed to inspect directory {}", self.path.display()))?;
        let mode = DirMode {
            identity: DirectoryIdentity {
                dev: metadata.dev(),
                ino: metadata.ino(),
            },
            temporary: (self.original_mode | 0o700) & 0o7777,
            intended: self.original_mode & 0o7777,
        };
        if !mode.is_temporary(metadata.mode()) {
            // Someone has set another mode in the meantime, which is the one to keep.
            if let Some((journal, root)) = &self.journal {
                retire_dir_mode(Some(journal), root, &self.path, mode);
            }
            return Ok(());
        }
        set_retained_mode(&self.directory, self.original_mode, &self.path).wrap_err_with(|| {
            format!(
                "failed to restore directory permissions after sync {}",
                self.path.display()
            )
        })?;
        if let (Some((journal, root)), Some(readable)) = (&self.journal, readable) {
            let directory = readable
                .wrap_err_with(|| format!("failed to reopen directory {}", self.path.display()))?;
            record_dir_mode_restored(Some(journal), root, &self.path, mode.identity)?;
            directory
                .sync_all()
                .wrap_err_with(|| format!("failed to sync directory {}", self.path.display()))?;
        }
        Ok(())
    }
}

fn open_directory_after_bootstrap_widening(
    root: &SyncRoot,
    path: &Path,
    initial: &Stat,
    expected: Option<DirectoryIdentity>,
    original_mode: u32,
) -> Result<fs::File> {
    let (parent, name) = root
        .open_parent(path)
        .wrap_err_with(|| format!("failed to open the parent of {}", path.display()))?;
    let expected = expected.unwrap_or(DirectoryIdentity {
        dev: initial.dev(),
        ino: initial.ino(),
    });
    let retained =
        open_permission_independent_directory_at(&parent, &name).wrap_err_with(|| {
            format!(
                "failed to retain mode-independent access to output parent {}",
                path.display()
            )
        })?;
    verify_directory_handle_identity(&retained, expected, path, "output parent directory")?;
    verify_path_identity(path, &retained, "output parent directory")?;
    if let Err(error) = set_retained_mode(&retained, original_mode | 0o700, path) {
        let restore = set_retained_mode(&retained, original_mode, path);
        return match restore {
            Ok(()) => Err(error).wrap_err_with(|| {
                format!(
                    "failed to bootstrap publication access to output parent {}",
                    path.display()
                )
            }),
            Err(restore) => Err(eyre!(
                "failed to bootstrap publication access to output parent {}: {}; additionally failed to restore mode {:04o}: {}",
                path.display(),
                error,
                original_mode,
                restore
            )),
        };
    }

    let directory = match open_directory_at(&parent, &name) {
        Ok(directory) => directory,
        Err(error) => {
            let restore = set_retained_mode(&retained, original_mode, path);
            return match restore {
                Ok(()) => Err(error).wrap_err_with(|| {
                    format!("failed to open widened output parent {}", path.display())
                }),
                Err(restore) => Err(eyre!(
                    "failed to open widened output parent {}: {}; additionally failed to restore mode {:04o}: {}",
                    path.display(),
                    error,
                    original_mode,
                    restore
                )),
            };
        }
    };
    let verify =
        verify_directory_handle_identity(&directory, expected, path, "output parent directory")
            .and_then(|()| {
                verify_same_directory_handles(
                    &retained,
                    &directory,
                    path,
                    "output parent directory",
                )
            })
            .and_then(|()| verify_path_identity(path, &directory, "output parent directory"));
    if let Err(error) = verify {
        let restore = set_retained_mode(&retained, original_mode, path);
        return match restore {
            Ok(()) => Err(error),
            Err(restore) => Err(eyre!(
                "{}; additionally failed to restore output parent {} mode {:04o}: {}",
                error,
                path.display(),
                original_mode,
                restore
            )),
        };
    }
    Ok(directory)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_permission_independent_directory_at(
    parent: &fs::File,
    name: &std::ffi::CStr,
) -> io::Result<fs::File> {
    openat_file(
        parent.as_raw_fd(),
        name,
        libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )
}

#[cfg(target_vendor = "apple")]
fn open_permission_independent_directory_at(
    _parent: &fs::File,
    _name: &std::ffi::CStr,
) -> io::Result<fs::File> {
    // O_EVTONLY still requests FREAD unless the process has Apple's private
    // disallow-rw-for-o-evtonly entitlement. Normal processes therefore
    // cannot use it to retain a mode-000 directory safely.
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "safe mode-independent directory descriptors require a private O_EVTONLY entitlement on Apple platforms",
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn open_permission_independent_directory_at(
    _parent: &fs::File,
    _name: &std::ffi::CStr,
) -> io::Result<fs::File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "safe mode-independent directory descriptors are unsupported on this platform",
    ))
}

pub(crate) fn open_directory_for_access(path: &Path) -> Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(
            directory_access_flag() | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
        .open(path)
        .wrap_err_with(|| format!("failed to retain access to directory {}", path.display()))
}

/// List a directory that is already open for access. Its mode must allow that.
pub(super) fn open_listing_of(directory: &fs::File) -> io::Result<fs::File> {
    openat_file(
        directory.as_raw_fd(),
        std::ffi::CStr::from_bytes_with_nul(b".\0").expect("dot is a C string"),
        libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn open_new_stage_for_access(
    parent: &fs::File,
    name: &std::ffi::CStr,
    _created: &libc::stat,
    _path: &Path,
) -> Result<fs::File> {
    open_directory_at(parent, name).map_err(Into::into)
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(super) fn open_new_stage_for_access(
    parent: &fs::File,
    name: &std::ffi::CStr,
    created: &libc::stat,
    path: &Path,
) -> Result<fs::File> {
    match open_directory_at(parent, name) {
        Ok(directory) => return Ok(directory),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
        Err(error) => return Err(error.into()),
    }

    let before = fstatat_nofollow(parent.as_raw_fd(), name).wrap_err_with(|| {
        format!(
            "failed to inspect new temporary directory {}",
            path.display()
        )
    })?;
    verify_stat_identity(
        created,
        &before,
        libc::S_IFDIR,
        path,
        "new temporary directory",
    )?;
    cvt(unsafe {
        libc::fchmodat(
            parent.as_raw_fd(),
            name.as_ptr(),
            0o700,
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })
    .wrap_err_with(|| {
        format!(
            "failed to bootstrap search access to new temporary directory {} without following symlinks",
            path.display()
        )
    })?;
    let after = fstatat_nofollow(parent.as_raw_fd(), name).wrap_err_with(|| {
        format!(
            "failed to verify new temporary directory {}",
            path.display()
        )
    })?;
    verify_stat_identity(
        created,
        &after,
        libc::S_IFDIR,
        path,
        "new temporary directory",
    )?;
    open_directory_at(parent, name).wrap_err_with(|| {
        format!(
            "failed to retain new temporary directory {} after securing it",
            path.display()
        )
    })
}

pub(super) fn access_descriptor_needs_readable_sync(error: &io::Error) -> bool {
    cfg!(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "solaris",
        target_os = "illumos"
    )) && matches!(
        error.raw_os_error(),
        Some(libc::EBADF) | Some(libc::EINVAL) | Some(libc::ENOTSUP)
    )
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub(super) fn set_retained_mode(directory: &fs::File, mode: u32, path: &Path) -> Result<()> {
    match directory.set_permissions(fs::Permissions::from_mode(mode)) {
        Ok(()) => return Ok(()),
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EBADF) | Some(libc::EINVAL) | Some(libc::ENOTSUP)
            ) => {}
        Err(error) => return Err(error.into()),
    }

    let proc_path = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
    fs::set_permissions(&proc_path, fs::Permissions::from_mode(mode)).wrap_err_with(|| {
        format!(
            "direct descriptor chmod is unsupported and /proc/self/fd fallback is unavailable for {}",
            path.display()
        )
    })?;
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
pub(super) fn set_retained_mode(directory: &fs::File, mode: u32, _path: &Path) -> Result<()> {
    directory
        .set_permissions(fs::Permissions::from_mode(mode))
        .map_err(Into::into)
}

impl Drop for WritableDirGuard {
    fn drop(&mut self) {
        if !self.path.as_os_str().is_empty() {
            let _ = self.restore_mode();
        }
    }
}

#[cfg(test)]
mod tests;
