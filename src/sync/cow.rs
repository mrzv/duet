//! Staged files that start as clones of others.

#[cfg(any(target_os = "macos", target_os = "linux"))]
use color_eyre::eyre::WrapErr;
use color_eyre::eyre::{eyre, Result};
use std::fs;
use std::io::{self, Write};
#[cfg(target_os = "macos")]
use std::os::unix::fs::{MetadataExt, PermissionsExt};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::os::unix::io::AsRawFd;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::Path;
#[cfg(target_os = "macos")]
use std::sync::atomic::Ordering as AtomicOrdering;
use std::sync::Arc;

#[cfg(any(target_os = "macos", target_os = "linux"))]
use crate::root::cvt;
use crate::root::SyncRoot;
#[cfg(target_os = "macos")]
use crate::root::{fstatat_nofollow, open_file_at};

use super::directory::directory_is_writable;
#[cfg(target_os = "macos")]
use super::directory::path_component_cstring;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use super::directory::unlinkat;
use super::output::TempOutput;
#[cfg(target_os = "macos")]
use super::staging::TEMP_OUTPUT_COUNTER;
use super::staging::{CloneOutput, StagingArea, StagingState};

#[cfg(target_os = "macos")]
const CLONE_NOOWNERCOPY: u32 = 0x0002;

#[cfg(target_os = "macos")]
const ACL_TYPE_EXTENDED: libc::c_int = 0x0000_0100;

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn acl_init(count: libc::c_int) -> *mut libc::c_void;
    fn acl_set_fd_np(fd: libc::c_int, acl: *mut libc::c_void, acl_type: libc::c_int)
        -> libc::c_int;
    fn acl_get_fd_np(fd: libc::c_int, acl_type: libc::c_int) -> *mut libc::c_void;
    fn acl_get_entry(
        acl: *mut libc::c_void,
        entry_id: libc::c_int,
        entry: *mut *mut libc::c_void,
    ) -> libc::c_int;
    fn acl_free(object: *mut libc::c_void) -> libc::c_int;
}

impl StagingState {
    #[cfg(target_os = "macos")]
    pub(super) fn clone_output(&self, source: &fs::File) -> Result<CloneOutput> {
        self.verify_identity()?;
        for _ in 0..128 {
            let component = format!(
                "o-{:x}",
                TEMP_OUTPUT_COUNTER.fetch_add(1, AtomicOrdering::Relaxed)
            );
            let name = path_component_cstring(component.as_ref(), "temporary output name")?;
            let path = self.path.join(&component);
            match cvt(unsafe {
                libc::fclonefileat(
                    source.as_raw_fd(),
                    self.directory.as_raw_fd(),
                    name.as_ptr(),
                    CLONE_NOOWNERCOPY,
                )
            }) {
                Ok(()) => {}
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) if clone_error_is_unsupported(&error) => {
                    return Ok(CloneOutput::Unsupported);
                }
                Err(error) => {
                    return Err(error).wrap_err_with(|| {
                        format!("failed to clone temporary file {}", path.display())
                    });
                }
            }

            let setup = (|| -> Result<fs::File> {
                let created =
                    fstatat_nofollow(self.directory.as_raw_fd(), &name).wrap_err_with(|| {
                        format!("failed to inspect cloned file {}", path.display())
                    })?;
                if created.st_mode & libc::S_IFMT != libc::S_IFREG {
                    return Err(eyre!(
                        "cloned output {} is not a regular file",
                        path.display()
                    ));
                }
                let file = open_file_at(&self.directory, &name, libc::O_RDONLY)
                .wrap_err_with(|| {
                    format!(
                        "failed to open cloned staging file {} for metadata normalization (inherited mode {:04o})",
                        path.display(),
                        created.st_mode & 0o7777
                    )
                })?;
                let metadata = file.metadata()?;
                if !metadata.is_file()
                    || metadata.dev() != created.st_dev as u64
                    || metadata.ino() != created.st_ino as u64
                    || metadata.uid() != unsafe { libc::geteuid() }
                {
                    return Err(eyre!(
                        "cloned output {} changed identity or ownership before normalization",
                        path.display()
                    ));
                }
                // Clones inherit read-only modes and ACLs. Normalize through a read-only
                // descriptor before requesting write access, without changing the source.
                normalize_macos_cloned_file(&file, &path)?;
                let file =
                    open_file_at(&self.directory, &name, libc::O_RDWR).wrap_err_with(|| {
                        format!(
                            "failed to reopen normalized cloned staging file {} for writing",
                            path.display()
                        )
                    })?;
                let metadata = file.metadata().wrap_err_with(|| {
                    format!("failed to inspect cloned file {}", path.display())
                })?;
                if !metadata.is_file()
                    || metadata.dev() != created.st_dev as u64
                    || metadata.ino() != created.st_ino as u64
                    || metadata.uid() != unsafe { libc::geteuid() }
                    || metadata.mode() & 0o7777 != 0o600
                {
                    return Err(eyre!(
                        "cloned output {} changed identity or mode during creation",
                        path.display()
                    ));
                }
                Ok(file)
            })();
            match setup {
                Ok(file) => return Ok(CloneOutput::Cloned(path, name, file)),
                Err(error) => return self.discard_unusable_clone(&name, &path, error),
            }
        }

        Err(eyre!(
            "failed to create a unique cloned file in {}",
            self.path.display()
        ))
    }

    #[cfg(target_os = "linux")]
    pub(super) fn clone_output(&self, source: &fs::File) -> Result<CloneOutput> {
        let (path, name, file) = self.create_output()?;
        match cvt(unsafe { libc::ioctl(file.as_raw_fd(), libc::FICLONE as _, source.as_raw_fd()) })
        {
            Ok(()) => Ok(CloneOutput::Cloned(path, name, file)),
            Err(error) if clone_error_is_unsupported(&error) => {
                unlinkat(self.directory.as_raw_fd(), &name, 0).wrap_err_with(|| {
                    format!(
                        "failed to remove unsupported cloned output {}",
                        path.display()
                    )
                })?;
                Ok(CloneOutput::Unsupported)
            }
            Err(error) => self.discard_unusable_clone(&name, &path, error.into()),
        }
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(super) fn clone_output(&self, _source: &fs::File) -> Result<CloneOutput> {
        Ok(CloneOutput::Unsupported)
    }

    /// A clone is only an optimization, so callers can copy instead, provided
    /// that nothing unrecorded stays behind in the staging directory.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn discard_unusable_clone(
        &self,
        name: &std::ffi::CStr,
        path: &Path,
        error: color_eyre::eyre::Report,
    ) -> Result<CloneOutput> {
        match unlinkat(self.directory.as_raw_fd(), name, 0) {
            Ok(()) => {
                log::debug!(
                    "copying instead of cloning, because the clone {} is unusable: {:#}",
                    path.display(),
                    error
                );
                Ok(CloneOutput::Unsupported)
            }
            Err(cleanup_error) => Err(error).wrap_err_with(|| {
                format!(
                    "failed to initialize cloned file {}; additionally failed to remove it: {}",
                    path.display(),
                    cleanup_error
                )
            }),
        }
    }
}

fn clone_error_is_unsupported(error: &io::Error) -> bool {
    let Some(code) = error.raw_os_error() else {
        return false;
    };
    if code == libc::EXDEV || code == libc::ENOSYS || code == libc::EOPNOTSUPP {
        return true;
    }
    #[cfg(target_os = "linux")]
    if code == libc::ENOTTY || code == libc::EINVAL || code == libc::EBADF {
        return true;
    }
    false
}

#[cfg(target_os = "macos")]
fn normalize_macos_cloned_file(file: &fs::File, path: &Path) -> Result<()> {
    cvt(unsafe { libc::fchflags(file.as_raw_fd(), 0) })
        .wrap_err_with(|| format!("failed to clear cloned file flags {}", path.display()))?;
    clear_macos_acl(file, path)?;
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .wrap_err_with(|| {
            format!(
                "failed to normalize cloned file permissions {}",
                path.display()
            )
        })?;
    remove_macos_xattrs(file, path)?;

    let metadata = file
        .metadata()
        .wrap_err_with(|| format!("failed to verify cloned file metadata {}", path.display()))?;
    if metadata.uid() != unsafe { libc::geteuid() } {
        return Err(eyre!(
            "cloned output {} is not owned by the current user",
            path.display()
        ));
    }
    let retained_xattrs = macos_xattr_names(file, path)?.collect::<Vec<_>>();
    if retained_xattrs
        .iter()
        .any(|name| is_removable_clone_xattr(name))
    {
        return Err(eyre!(
            "cloned output {} retained extended attributes {:?}",
            path.display(),
            retained_xattrs
        ));
    }
    if !macos_acl_is_empty(file, path)? {
        return Err(eyre!(
            "cloned output {} retained an extended ACL",
            path.display()
        ));
    }
    let mut stat = std::mem::MaybeUninit::uninit();
    cvt(unsafe { libc::fstat(file.as_raw_fd(), stat.as_mut_ptr()) })
        .wrap_err_with(|| format!("failed to inspect cloned file flags {}", path.display()))?;
    if unsafe { stat.assume_init() }.st_flags != 0 {
        return Err(eyre!(
            "cloned output {} retained file flags",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn macos_xattr_names(file: &fs::File, path: &Path) -> Result<std::vec::IntoIter<Vec<u8>>> {
    let size = unsafe { libc::flistxattr(file.as_raw_fd(), std::ptr::null_mut(), 0, 0) };
    if size == -1 {
        return Err(io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to list cloned file attributes {}", path.display()));
    }
    if size == 0 {
        return Ok(Vec::new().into_iter());
    }

    let mut names = vec![0_u8; size as usize];
    let read =
        unsafe { libc::flistxattr(file.as_raw_fd(), names.as_mut_ptr().cast(), names.len(), 0) };
    if read == -1 {
        return Err(io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to read cloned file attributes {}", path.display()));
    }
    names.truncate(read as usize);
    let parsed = names
        .split(|byte| *byte == 0)
        .filter(|name| !name.is_empty())
        .map(<[u8]>::to_vec)
        .collect::<Vec<_>>();
    Ok(parsed.into_iter())
}

#[cfg(target_os = "macos")]
fn remove_macos_xattrs(file: &fs::File, path: &Path) -> Result<()> {
    for name in macos_xattr_names(file, path)?.filter(|name| is_removable_clone_xattr(name)) {
        let name = std::ffi::CString::new(name)
            .map_err(|_| eyre!("cloned file attribute name contains an interior NUL byte"))?;
        cvt(unsafe { libc::fremovexattr(file.as_raw_fd(), name.as_ptr(), 0) }).wrap_err_with(
            || {
                format!(
                    "failed to remove cloned file attribute {:?} from {}",
                    name,
                    path.display()
                )
            },
        )?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn clear_macos_acl(file: &fs::File, path: &Path) -> Result<()> {
    let acl = unsafe { acl_init(0) };
    if acl.is_null() {
        return Err(io::Error::last_os_error())
            .wrap_err_with(|| format!("failed to create an empty ACL for {}", path.display()));
    }
    let set_result = cvt(unsafe { acl_set_fd_np(file.as_raw_fd(), acl, ACL_TYPE_EXTENDED) })
        .wrap_err_with(|| format!("failed to clear cloned file ACL {}", path.display()));
    let free_result = cvt(unsafe { acl_free(acl) })
        .wrap_err_with(|| format!("failed to release cloned file ACL {}", path.display()));
    set_result?;
    free_result
}

#[cfg(target_os = "macos")]
fn macos_acl_is_empty(file: &fs::File, path: &Path) -> Result<bool> {
    let acl = unsafe { acl_get_fd_np(file.as_raw_fd(), ACL_TYPE_EXTENDED) };
    if acl.is_null() {
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ENOENT) {
            return Ok(true);
        }
        return Err(error)
            .wrap_err_with(|| format!("failed to inspect cloned file ACL {}", path.display()));
    }
    let mut entry = std::ptr::null_mut();
    let get_result = unsafe { acl_get_entry(acl, 0, &mut entry) };
    // Releasing the ACL can overwrite errno.
    let get_error = io::Error::last_os_error();
    let free_result = cvt(unsafe { acl_free(acl) })
        .wrap_err_with(|| format!("failed to release cloned file ACL {}", path.display()));
    let empty = darwin_acl_is_empty(get_result, get_error)
        .wrap_err_with(|| format!("failed to read cloned file ACL {}", path.display()))?;
    free_result?;
    Ok(empty)
}

/// Interpret Darwin's `acl_get_entry`, which unlike POSIX.1e drafts returns 0 when
/// it finds an entry, and fails with `EINVAL` when there is none.
#[cfg(any(target_os = "macos", test))]
fn darwin_acl_is_empty(result: libc::c_int, error: io::Error) -> io::Result<bool> {
    match result {
        0 => Ok(false),
        -1 if error.raw_os_error() == Some(libc::EINVAL) => Ok(true),
        _ => Err(error),
    }
}

/// The system attaches `com.apple.provenance` itself and refuses to remove it.
#[cfg(any(target_os = "macos", test))]
fn is_removable_clone_xattr(name: &[u8]) -> bool {
    name != b"com.apple.provenance"
}

pub(super) fn probe_cow_clone(root: &SyncRoot) -> Result<bool> {
    let base = root.path();
    let writable = directory_is_writable(&root.stat(base)?, || root.open_directory(base));
    if !writable {
        // There is no journal yet that could remember its mode.
        return Ok(false);
    }
    let staging = StagingArea::new(root, None)?;
    let shared = staging.shared();
    let source_path = base.join(".duet-cow-probe-source");
    let mut source = TempOutput::new(source_path, Arc::clone(&shared))?;
    let source_file = source
        .file
        .as_mut()
        .ok_or_else(|| eyre!("COW probe source is closed"))?;
    source_file.write_all(&[0])?;
    source_file.sync_all()?;

    let clone_path = base.join(".duet-cow-probe-clone");
    let cloned = TempOutput::clone_from(clone_path, shared, source_file)?;
    Ok(cloned.is_some())
}

#[cfg(test)]
mod tests;
