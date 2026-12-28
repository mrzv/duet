//! Whether files still have the contents that a sync expects.

use color_eyre::eyre::{eyre, Result, WrapErr};
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::time::{Duration, SystemTime};

use crate::root::{Stat, SyncRoot};
use crate::scan::{ContentDigest, DirEntryWithMeta as Entry};
use crate::sync_error::display_path;

use super::apply::StreamedOutputVerifier;
use super::directory::FileIdentity;
use super::metadata::synced_mode;
use super::validate::required_digest;

pub(super) const COPY_BUFFER_BYTES: usize = 128 * 1024;

/// What changes whenever anything writes to a file, or replaces it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct FileFingerprint {
    dev: u64,
    ino: u64,
    pub(super) mode: u32,
    nlink: u64,
    uid: u32,
    gid: u32,
    size: u64,
    mtime_sec: i64,
    mtime_nsec: i64,
    ctime_sec: i64,
    ctime_nsec: i64,
}

impl FileFingerprint {
    pub(super) fn from_metadata(metadata: &fs::Metadata) -> Self {
        Self {
            dev: metadata.dev(),
            ino: metadata.ino(),
            mode: metadata.mode(),
            nlink: metadata.nlink(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            size: metadata.size(),
            mtime_sec: metadata.mtime(),
            mtime_nsec: metadata.mtime_nsec(),
            ctime_sec: metadata.ctime(),
            ctime_nsec: metadata.ctime_nsec(),
        }
    }

    fn from_stat(stat: &Stat) -> Self {
        Self {
            dev: stat.dev(),
            ino: stat.ino(),
            mode: stat.mode(),
            nlink: stat.nlink(),
            uid: stat.uid(),
            gid: stat.gid(),
            size: stat.size(),
            mtime_sec: stat.mtime(),
            mtime_nsec: stat.mtime_nsec(),
            ctime_sec: stat.ctime(),
            ctime_nsec: stat.ctime_nsec(),
        }
    }

    /// Whether every write since `time` has given the file another fingerprint. One that
    /// quickly follows the previous write may not, and neither may any on a filesystem
    /// that only stores whole seconds.
    fn shows_writes_since(&self, time: SystemTime) -> bool {
        let nanos = |since: Duration| since.as_nanos() as i128;
        let changed = i128::from(self.ctime_sec) * nanos(Duration::from_secs(1))
            + i128::from(self.ctime_nsec);
        self.ctime_nsec != 0
            && time
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(false, |time| changed + nanos(SETTLED_AFTER) <= nanos(time))
    }
}

/// Far more than the resolution of the clock that filesystems use.
pub(super) const SETTLED_AFTER: Duration = Duration::from_secs(1);

pub(super) fn copy_and_hash(
    source: &mut fs::File,
    output: &mut fs::File,
    verifier: &mut StreamedOutputVerifier,
    len: u64,
) -> Result<u64> {
    let mut remaining = len;
    let mut copied = 0u64;
    let mut buf = vec![0; COPY_BUFFER_BYTES];
    while remaining > 0 {
        let want = std::cmp::min(remaining as usize, buf.len());
        let n = source.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        output.write_all(&buf[..n])?;
        verifier.update(&buf[..n]);
        remaining -= n as u64;
        copied += n as u64;
    }
    Ok(copied)
}

pub(super) fn hash_file_range(
    file: &mut fs::File,
    verifier: &mut StreamedOutputVerifier,
    len: u64,
) -> Result<u64> {
    let mut remaining = len;
    let mut hashed = 0u64;
    let mut buf = vec![0; COPY_BUFFER_BYTES];
    while remaining > 0 {
        let want = std::cmp::min(remaining as usize, buf.len());
        let n = file.read(&mut buf[..want])?;
        if n == 0 {
            break;
        }
        verifier.update(&buf[..n]);
        remaining -= n as u64;
        hashed += n as u64;
    }
    Ok(hashed)
}

/// Fail unless `entry` describes the contents of the file. Returns its fingerprint, if that
/// is going to show later writes.
fn verify_file_matches_entry(
    root: &SyncRoot,
    filename: &Path,
    entry: &Entry,
    description: &str,
) -> Result<Option<FileFingerprint>> {
    let started = SystemTime::now();
    let mut file = root
        .open_file(filename)
        .wrap_err_with(|| format!("failed to open file {}", filename.display()))?;
    let inspect = |file: &fs::File| {
        file.metadata()
            .wrap_err_with(|| format!("failed to read metadata for {}", filename.display()))
    };
    let metadata = inspect(&file)?;
    #[cfg(test)]
    tests::TARGET_HASHES.with(|hashes| hashes.set(hashes.get() + 1));
    verify_open_file_contents_match_entry(&mut file, &metadata, filename, entry, description)?;
    let fingerprint = FileFingerprint::from_metadata(&metadata);
    let is_reliable = fingerprint.shows_writes_since(started)
        && fingerprint == FileFingerprint::from_metadata(&inspect(&file)?);
    Ok(is_reliable.then_some(fingerprint))
}

pub(super) fn verify_open_file_matches_entry(
    file: &mut fs::File,
    filename: &Path,
    entry: &Entry,
    description: &str,
) -> Result<()> {
    let meta = file
        .metadata()
        .wrap_err_with(|| format!("failed to read metadata for {}", filename.display()))?;
    verify_open_file_contents_match_entry(file, &meta, filename, entry, description)
}

pub(super) fn verify_open_file_contents_match_entry(
    file: &mut fs::File,
    meta: &fs::Metadata,
    filename: &Path,
    entry: &Entry,
    description: &str,
) -> Result<()> {
    if !meta.is_file() {
        return Err(eyre!(
            "{} {} is not a regular file",
            description,
            entry.path().display()
        ));
    }
    if meta.size() != entry.size() {
        return Err(eyre!(
            "{} {} size mismatch: expected {}, got {}",
            description,
            entry.path().display(),
            entry.size(),
            meta.size()
        ));
    }

    file.seek(SeekFrom::Start(0))
        .wrap_err_with(|| format!("failed to seek file {}", filename.display()))?;
    let expected = required_digest(entry)?;
    let actual = content_digest_reader(file)
        .wrap_err_with(|| format!("failed to hash {}", filename.display()))?;
    if actual != expected {
        return Err(eyre!(
            "{} {} strong digest mismatch: expected {}, got {}",
            description,
            entry.path().display(),
            expected,
            actual
        ));
    }

    Ok(())
}

pub(super) fn verify_temp_output_metadata(
    metadata: &fs::Metadata,
    identity: FileIdentity,
    path: &Path,
) -> Result<()> {
    if !metadata.is_file() || metadata.dev() != identity.dev || metadata.ino() != identity.ino {
        return Err(eyre!(
            "temporary path {} no longer refers to the prepared output file",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn content_digest(data: &[u8]) -> ContentDigest {
    let digest = blake2_rfc::blake2b::blake2b(32, &[], data);
    let mut bytes = [0; 32];
    bytes.copy_from_slice(digest.as_bytes());
    ContentDigest(bytes)
}

pub(super) fn content_digest_reader(reader: &mut impl Read) -> io::Result<ContentDigest> {
    let mut state = blake2_rfc::blake2b::Blake2b::new(32);
    let mut buffer = [0; COPY_BUFFER_BYTES];
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        state.update(&buffer[..read]);
    }
    let digest = state.finalize();
    let mut bytes = [0; 32];
    bytes.copy_from_slice(digest.as_bytes());
    Ok(ContentDigest(bytes))
}

pub(super) fn verify_current_matches_entry(
    root: &SyncRoot,
    filename: &Path,
    entry: &Entry,
    description: &str,
) -> Result<()> {
    verify_target(root, filename, entry, description, None).map(|_| ())
}

/// Fail unless `entry` still describes the file. An earlier success for the same entry may
/// have returned the fingerprint of its contents, which are not hashed again as long as the
/// file keeps that.
pub(super) fn verify_target(
    root: &SyncRoot,
    filename: &Path,
    entry: &Entry,
    description: &str,
    validated: Option<FileFingerprint>,
) -> Result<Option<FileFingerprint>> {
    let mut fingerprint = None;
    let meta = root
        .stat(filename)
        .wrap_err_with(|| format!("failed to read metadata for {}", display_path(filename)))?;

    if entry.is_file() {
        let current = FileFingerprint::from_stat(&meta);
        fingerprint = if validated == Some(current) {
            validated
        } else {
            verify_file_matches_entry(root, filename, entry, description)?
                .filter(|hashed| *hashed == current)
        };
    } else if entry.is_dir() {
        if !meta.is_dir() {
            return Err(eyre!(
                "{} {} is not a directory",
                description,
                display_path(entry.path())
            ));
        }
    } else if entry.is_symlink() {
        if !meta.is_symlink() {
            return Err(eyre!(
                "{} {} is not a symlink",
                description,
                display_path(entry.path())
            ));
        }
        let target = root
            .read_link(filename)
            .wrap_err_with(|| format!("failed to read symlink {}", display_path(filename)))?;
        if Some(target.as_os_str()) != entry.target().as_deref().map(Path::as_os_str) {
            return Err(eyre!(
                "{} {} symlink target mismatch: expected {}, got {}",
                description,
                display_path(entry.path()),
                entry
                    .target()
                    .as_ref()
                    .map(|target| display_path(target))
                    .unwrap_or_else(|| "<none>".to_string()),
                display_path(&target)
            ));
        }
    } else {
        return Err(eyre!(
            "unsupported entry for {}",
            display_path(entry.path())
        ));
    }

    if !entry.is_symlink() && synced_mode(meta.mode()) != synced_mode(entry.mode()) {
        return Err(eyre!(
            "{} {} mode mismatch: expected {:o}, got {:o}",
            description,
            display_path(entry.path()),
            synced_mode(entry.mode()),
            synced_mode(meta.mode())
        ));
    }
    if !entry.is_dir() && meta.mtime() != entry.mtime() {
        return Err(eyre!(
            "{} {} mtime mismatch: expected {}, got {}",
            description,
            display_path(entry.path()),
            entry.mtime(),
            meta.mtime()
        ));
    }

    Ok(fingerprint)
}

#[cfg(test)]
pub(super) mod tests;
