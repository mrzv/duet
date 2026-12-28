//! Modes and modification times.

use color_eyre::eyre::{eyre, Result, WrapErr};
use std::convert::TryFrom;
use std::fs;
use std::io::{self, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::Path;

#[cfg(not(any(target_os = "linux", target_os = "android")))]
use crate::root::fstatat_nofollow;
use crate::root::{cvt, open_file_at, Stat, SyncRoot};
use crate::scan::DirEntryWithMeta as Entry;

use super::apply::StreamedOutputVerifier;
use super::directory::{
    directory_identity, set_retained_mode, verify_directory_handle_identity, verify_path_identity,
    verify_same_directory_handles,
};
use super::durability::{reopen_readable, MutationDurabilityLedger};
use super::output::TempOutput;
use super::verify::{copy_and_hash, hash_file_range, COPY_BUFFER_BYTES};

pub(super) const SYNCED_MODE_MASK: u32 = 0o7777;

/// Give a staged output the mode and mtime it is published with.
pub(super) fn set_final_metadata(
    file: &fs::File,
    path: &Path,
    entry: &Entry,
) -> Result<fs::Metadata> {
    let meta = file
        .metadata()
        .wrap_err_with(|| format!("failed to read temporary file metadata {}", path.display()))?;
    // Leaving finished metadata alone keeps an output durable that already is.
    if meta.mode() & 0o7777 == synced_mode(entry.mode())
        && (meta.mtime(), meta.mtime_nsec()) == (entry.mtime(), 0)
    {
        return Ok(meta);
    }
    filetime::set_file_handle_times(
        file,
        Some(filetime::FileTime::from_unix_time(meta.atime(), 0)),
        Some(filetime::FileTime::from_unix_time(entry.mtime(), 0)),
    )
    .wrap_err_with(|| format!("failed to set temporary file time {}", path.display()))?;
    file.set_permissions(fs::Permissions::from_mode(synced_mode(entry.mode())))
        .wrap_err_with(|| {
            format!(
                "failed to set temporary file permissions {}",
                path.display()
            )
        })?;

    let final_meta = file.metadata().wrap_err_with(|| {
        format!(
            "failed to verify temporary file metadata {}",
            path.display()
        )
    })?;
    if synced_mode(final_meta.mode()) != synced_mode(entry.mode())
        || final_meta.mtime() != entry.mtime()
    {
        return Err(eyre!(
            "temporary file {} metadata did not match the requested mode and mtime",
            path.display()
        ));
    }
    Ok(final_meta)
}

pub(super) fn stat_mtime_timespec(stat: &libc::stat) -> libc::timespec {
    libc::timespec {
        tv_sec: stat.st_mtime,
        tv_nsec: stat.st_mtime_nsec,
    }
}

pub(super) fn update_meta_staged(
    path: &Path,
    entry: &Entry,
    ledger: &mut MutationDurabilityLedger,
) -> Result<Entry> {
    if entry.is_symlink() {
        let token = ledger.prepare_metadata_parent(path)?;
        let updated = ledger.symlink_times_staged(token, entry.mtime())?;
        let mut result = entry.clone();
        result.set_disk_identity(&updated);
        return Ok(result);
    }

    if entry.is_dir() {
        return update_directory_meta_staged(path, entry, ledger);
    }

    update_file_meta(&ledger.root, path, entry)
}

pub(super) fn update_directory_meta_staged(
    path: &Path,
    entry: &Entry,
    ledger: &mut MutationDurabilityLedger,
) -> Result<Entry> {
    // Otherwise it would get its old mode back later.
    ledger.release_writable()?;
    let directory = open_directory_for_metadata_staged(ledger, path)?;
    let identity = directory_identity(&directory, path, "metadata target directory")?;
    verify_path_identity(path, &directory, "metadata target directory")?;
    if ledger
        .dirty
        .get(path)
        .is_some_and(|recorded| *recorded != identity)
    {
        return Err(eyre!(
            "metadata target directory {} does not match its dirty durability identity",
            path.display()
        ));
    }
    let metadata = directory
        .metadata()
        .wrap_err_with(|| format!("failed to read metadata for {}", path.display()))?;
    let desired_mode = synced_mode(entry.mode());
    ledger.before_namespace_mutation(path)?;
    let update = (|| {
        set_retained_mode(&directory, desired_mode, path)
            .wrap_err_with(|| format!("failed to set permissions for {}", path.display()))?;
        // It may be a new directory, which was private until now.
        ledger.record_restored_mode(path, identity)?;
        filetime::set_file_handle_times(
            &directory,
            Some(filetime::FileTime::from_unix_time(metadata.atime(), 0)),
            Some(filetime::FileTime::from_unix_time(entry.mtime(), 0)),
        )
        .wrap_err_with(|| format!("failed to set time for {}", path.display()))?;
        directory
            .sync_all()
            .wrap_err_with(|| format!("failed to sync metadata for {}", path.display()))
    })();
    let restore = ledger.after_namespace_mutation(path);
    update?;
    restore?;
    verify_directory_handle_identity(&directory, identity, path, "metadata target directory")?;
    verify_path_identity(path, &directory, "metadata target directory")?;
    let final_metadata = directory
        .metadata()
        .wrap_err_with(|| format!("failed to verify metadata for {}", path.display()))?;
    let mut result = entry.clone();
    result.set_disk_identity(&final_metadata);
    ledger.mark_synced(path, identity);
    Ok(result)
}

fn open_directory_for_metadata_staged(
    ledger: &MutationDurabilityLedger,
    path: &Path,
) -> Result<fs::File> {
    let access = ledger
        .root
        .open_directory(path)
        .wrap_err_with(|| format!("failed to open metadata target {}", path.display()))?;
    let readable = reopen_readable(ledger.journal.as_ref(), ledger.root.path(), path, &access)
        .wrap_err_with(|| format!("failed to open metadata target {}", path.display()))?;
    verify_same_directory_handles(&access, &readable, path, "metadata target directory")?;
    verify_path_identity(path, &readable, "metadata target directory")?;
    Ok(readable)
}

pub(super) fn is_hard_linked_file(root: &SyncRoot, path: &Path) -> Result<bool> {
    let metadata = root
        .stat(path)
        .wrap_err_with(|| format!("failed to read metadata for {}", path.display()))?;
    Ok(metadata.is_file() && metadata.nlink() > 1)
}

pub(super) fn refuse_new_hard_link(root: &SyncRoot, path: &Path) -> Result<()> {
    let metadata = root
        .stat(path)
        .wrap_err_with(|| format!("failed to read metadata for {}", path.display()))?;
    refuse_hard_link(&metadata, path)
}

fn refuse_hard_link(metadata: &Stat, path: &Path) -> Result<()> {
    if !metadata.is_dir() && metadata.nlink() > 1 {
        return Err(new_hard_link_error(path));
    }
    Ok(())
}

pub(super) fn new_hard_link_error(path: &Path) -> color_eyre::eyre::Report {
    eyre!(
        "metadata target {} gained another hard link during the sync",
        path.display()
    )
}

/// Whether only the metadata of a symlink changes. Other names of a hard-linked
/// symlink must keep theirs, so it has to be recreated.
pub(super) fn can_update_symlink_in_place(
    root: &SyncRoot,
    path: &Path,
    old: &Entry,
    new: &Entry,
) -> Result<bool> {
    if !new.is_symlink() || !old.same_target(new) {
        return Ok(false);
    }
    let metadata = root
        .stat(path)
        .wrap_err_with(|| format!("failed to read metadata for {}", path.display()))?;
    Ok(metadata.nlink() == 1)
}

/// Fill `output` with the contents of `source`, unless it already is a clone, and
/// check that they are the ones `entry` describes.
pub(super) fn copy_unshared_output(
    source: &mut fs::File,
    output: &mut TempOutput,
    clone_backed: bool,
    entry: &Entry,
    mut reserve: impl FnMut(u64) -> Result<()>,
) -> Result<()> {
    let mut verifier = StreamedOutputVerifier::new();
    let file = output
        .file
        .as_mut()
        .ok_or_else(|| eyre!("temporary output is closed"))?;
    if clone_backed {
        file.seek(SeekFrom::Start(0))?;
        hash_file_range(file, &mut verifier, u64::MAX)?;
    } else {
        let mut remaining = entry.size();
        while remaining > 0 {
            let chunk = remaining.min(COPY_BUFFER_BYTES as u64);
            reserve(chunk)?;
            if copy_and_hash(source, file, &mut verifier, chunk)? < chunk {
                break;
            }
            remaining -= chunk;
        }
    }
    verifier.verify(entry).wrap_err_with(|| {
        format!(
            "failed to copy hard-linked file {}",
            output.final_path.display()
        )
    })
}

/// Set only the modification time of the symlink `name` in `directory`.
pub(super) fn set_symlink_mtime_at(
    directory: RawFd,
    name: &std::ffi::CStr,
    mtime: i64,
    path: &Path,
) -> Result<()> {
    let mtime = libc::time_t::try_from(mtime).map_err(|_| {
        eyre!(
            "symlink mtime {} is out of range for {}",
            mtime,
            path.display()
        )
    })?;
    let times = [
        // Merely reading the target can change atime, so never write it back.
        libc::timespec {
            tv_sec: 0,
            tv_nsec: libc::UTIME_OMIT,
        },
        libc::timespec {
            tv_sec: mtime,
            tv_nsec: 0,
        },
    ];
    cvt(unsafe {
        libc::utimensat(
            directory,
            name.as_ptr(),
            times.as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })
    .wrap_err_with(|| format!("failed to set time for {}", path.display()))
}

pub(super) fn update_file_meta(root: &SyncRoot, path: &Path, entry: &Entry) -> Result<Entry> {
    update_file_meta_with_hook(root, path, entry, || Ok(()))
}

fn update_file_meta_with_hook(
    root: &SyncRoot,
    path: &Path,
    entry: &Entry,
    after_update: impl FnOnce() -> Result<()>,
) -> Result<Entry> {
    let file = open_metadata_target(root, path)
        .wrap_err_with(|| format!("failed to open metadata target {}", path.display()))?;
    // Another name may have been added while the caller checked the contents.
    let metadata = Stat::of(&file)
        .wrap_err_with(|| format!("failed to read metadata for {}", path.display()))?;
    refuse_hard_link(&metadata, path)?;
    file.set_permissions(fs::Permissions::from_mode(synced_mode(entry.mode())))
        .wrap_err_with(|| format!("failed to set permissions for {}", path.display()))?;
    filetime::set_file_handle_times(
        &file,
        None,
        Some(filetime::FileTime::from_unix_time(entry.mtime(), 0)),
    )
    .wrap_err_with(|| format!("failed to set time for {}", path.display()))?;
    file.sync_all()
        .wrap_err_with(|| format!("failed to sync metadata for {}", path.display()))?;
    after_update()?;
    let mut new_entry = entry.clone();
    let final_meta = file
        .metadata()
        .wrap_err_with(|| format!("failed to verify metadata for {}", path.display()))?;
    new_entry.set_disk_identity(&final_meta);
    // Setting mtime would mask an edit made after the caller checked the
    // contents, so have the next scan read them again.
    new_entry.forget_precise_identity();
    Ok(new_entry)
}

/// Open a regular file to change its metadata, whatever its mode is.
fn open_metadata_target(root: &SyncRoot, path: &Path) -> Result<fs::File> {
    let (parent, name) = root.open_parent(path)?;
    for access in [libc::O_RDONLY, libc::O_WRONLY] {
        match open_file_at(&parent, &name, access) {
            Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
            result => return Ok(result?),
        }
    }
    open_inaccessible_file(&parent, &name, path)
}

/// Open a file whose mode denies its owner any access, by granting that first. The
/// caller sets the final mode.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn open_inaccessible_file(
    parent: &fs::File,
    name: &std::ffi::CStr,
    path: &Path,
) -> Result<fs::File> {
    let retained = open_file_at(parent, name, libc::O_PATH)?;
    let metadata = Stat::of(&retained)?;
    refuse_hard_link(&metadata, path)?;
    let mode = metadata.mode() & 0o7777;
    set_retained_mode(&retained, mode | 0o400, path)?;
    // Unlike the name, this can only refer to the same file.
    fs::File::open(format!("/proc/self/fd/{}", retained.as_raw_fd()))
        .wrap_err("failed to open the file after making it readable")
        .map_err(|error| {
            let _ = set_retained_mode(&retained, mode, path);
            error
        })
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn open_inaccessible_file(
    parent: &fs::File,
    name: &std::ffi::CStr,
    path: &Path,
) -> Result<fs::File> {
    let before = fstatat_nofollow(parent.as_raw_fd(), name)?;
    if before.st_mode & libc::S_IFMT != libc::S_IFREG {
        return Err(eyre!("{} is not a regular file", path.display()));
    }
    if before.st_nlink > 1 {
        return Err(new_hard_link_error(path));
    }
    let mode = before.st_mode & 0o7777;
    let chmod = |mode| {
        cvt(unsafe {
            libc::fchmodat(
                parent.as_raw_fd(),
                name.as_ptr(),
                mode,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })
    };
    chmod(mode | 0o400)?;
    let file = open_file_at(parent, name, libc::O_RDONLY).map_err(|error| {
        let _ = chmod(mode);
        error
    })?;
    let after = file.metadata()?;
    if after.dev() != before.st_dev as u64 || after.ino() != before.st_ino as u64 {
        return Err(eyre!("{} was replaced while opening it", path.display()));
    }
    Ok(file)
}

pub(crate) fn synced_mode(mode: u32) -> u32 {
    mode & SYNCED_MODE_MASK
}

#[cfg(test)]
mod tests;
