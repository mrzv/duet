//! How much space there is for staging, and how much of it is left.

use color_eyre::eyre::{eyre, Result, WrapErr};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::actions::Action;
use crate::root::SyncRoot;

use super::change::{
    applied_change, apply_detail_kind_for_change, is_file_metadata_change, ApplyDetailKind,
};
use super::cow::probe_cow_clone;
use super::plan::StagingPolicy;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagingFilesystemInfo {
    pub total_bytes: u64,
    pub available_bytes: u64,
    pub available_inodes: u64,
    pub block_size: u64,
    pub cow_clone_supported: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct StagingWriteCapacity {
    reserve_bytes: u64,
    pub(super) required_bytes: u64,
    pub(super) available_above_reserve: u64,
}

const STAGING_CAPACITY_WINDOW_BYTES: u64 = 64 * 1024 * 1024;

pub(super) fn staging_write_capacity(
    policy: StagingPolicy,
    filesystem: StagingFilesystemInfo,
    requested_bytes: u64,
) -> StagingWriteCapacity {
    let block_size = filesystem.block_size.max(1);
    let rounded_bytes = requested_bytes
        .checked_add(block_size - 1)
        .map(|bytes| bytes / block_size)
        .and_then(|blocks| blocks.checked_mul(block_size))
        .unwrap_or(u64::MAX);
    let required_bytes = rounded_bytes.saturating_add(block_size);
    let reserve_bytes = policy.budget(filesystem).reserve_bytes;
    StagingWriteCapacity {
        reserve_bytes,
        required_bytes,
        available_above_reserve: filesystem.available_bytes.saturating_sub(reserve_bytes),
    }
}

#[derive(Clone)]
pub(super) struct StagingSpaceMonitor {
    pub(super) root: SyncRoot,
    pub(super) policy: StagingPolicy,
    pub(super) state: Arc<Mutex<StagingSpaceMonitorState>>,
}

#[derive(Default)]
pub(super) struct StagingSpaceMonitorState {
    /// Zero until something is staged. Plans allow anything that needs no space, even if
    /// there is less than the reserve, so this has to do the same.
    block_size: u64,
    remaining_credit: u64,
}

impl StagingSpaceMonitor {
    pub(super) fn check(&self, path: &Path, requested_bytes: u64) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| eyre!("staging capacity monitor lock was poisoned"))?;
        if state.block_size != 0 {
            let charged_bytes = round_staging_charge(requested_bytes, state.block_size);
            if charged_bytes <= state.remaining_credit {
                state.remaining_credit -= charged_bytes;
                return Ok(());
            }
        }

        self.refresh_locked(path, requested_bytes, &mut state)
    }

    /// Check for space before creating a file with that many bytes.
    pub(super) fn check_output(&self, path: &Path, output_bytes: u64) -> Result<()> {
        if output_bytes == 0 {
            return Ok(());
        }
        self.check(path, 0)
    }

    pub(super) fn recheck(&self, path: &Path) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| eyre!("staging capacity monitor lock was poisoned"))?;
        if state.block_size == 0 {
            return Ok(());
        }
        let filesystem = staging_filesystem_info(&self.root)?;
        self.refresh_with_filesystem_locked(path, 0, filesystem, &mut state)
    }

    fn refresh_locked(
        &self,
        path: &Path,
        requested_bytes: u64,
        state: &mut StagingSpaceMonitorState,
    ) -> Result<()> {
        let filesystem = staging_filesystem_info(&self.root)?;
        self.refresh_with_filesystem_locked(path, requested_bytes, filesystem, state)
    }

    fn refresh_with_filesystem_locked(
        &self,
        path: &Path,
        requested_bytes: u64,
        filesystem: StagingFilesystemInfo,
        state: &mut StagingSpaceMonitorState,
    ) -> Result<()> {
        let block_size = filesystem.block_size.max(1);
        let charged_bytes = round_staging_charge(requested_bytes, block_size);
        let capacity = staging_write_capacity(self.policy, filesystem, requested_bytes);
        if capacity.required_bytes > capacity.available_above_reserve {
            return Err(eyre!(
                "staged preparation for {} was aborted before commit: requested {} bytes requires {} bytes with block rounding and safety allowance, but {} bytes are available and {} bytes are reserved",
                path.display(),
                requested_bytes,
                capacity.required_bytes,
                filesystem.available_bytes,
                capacity.reserve_bytes
            ));
        }
        let spendable = capacity.available_above_reserve.saturating_sub(block_size);
        let window = STAGING_CAPACITY_WINDOW_BYTES.max(charged_bytes);
        state.block_size = block_size;
        state.remaining_credit = spendable.min(window).saturating_sub(charged_bytes);
        // statvfs is authoritative for policy enforcement at this instant, but a concurrent
        // writer can still consume space before the write. Native ENOSPC remains precommit.
        Ok(())
    }
}

fn round_staging_charge(requested_bytes: u64, block_size: u64) -> u64 {
    requested_bytes
        .checked_add(block_size - 1)
        .map(|bytes| bytes / block_size)
        .and_then(|blocks| blocks.checked_mul(block_size))
        .unwrap_or(u64::MAX)
        .max(block_size)
}

pub fn staging_filesystem_info(root: &SyncRoot) -> Result<StagingFilesystemInfo> {
    let stats = root
        .statvfs()
        .wrap_err_with(|| format!("read filesystem capacity for {}", root.path().display()))?;
    #[cfg(debug_assertions)]
    if let Some(available_bytes) = test_available_bytes() {
        return Ok(StagingFilesystemInfo {
            total_bytes: u64::MAX,
            available_bytes,
            available_inodes: u64::MAX,
            block_size: stats.f_frsize as u64,
            cow_clone_supported: false,
        });
    }
    staging_filesystem_info_from_counts(
        stats.f_blocks as u64,
        stats.f_bavail as u64,
        stats.f_files as u64,
        stats.f_favail as u64,
        stats.f_frsize as u64,
        stats.f_bsize as u64,
        root.path(),
    )
}

/// Integration tests set this to pretend that the filesystem is almost full. Other tests
/// change how much space there really is.
#[cfg(debug_assertions)]
fn test_available_bytes() -> Option<u64> {
    std::env::var("DUET_TEST_AVAILABLE_BYTES")
        .ok()?
        .parse()
        .ok()
}

/// Whether a file on the local side starts as a clone of another one, if the filesystem can
/// do that. Finding that out changes the sync root for a moment.
pub fn can_use_clones(actions: &[Action], hard_linked: &HashSet<PathBuf>) -> bool {
    actions.iter().filter_map(applied_change).any(|change| {
        apply_detail_kind_for_change(change) == Some(ApplyDetailKind::Diff)
            || is_file_metadata_change(change) && hard_linked.contains(change.path())
    })
}

pub fn staging_filesystem_info_with_clone_probe(root: &SyncRoot) -> Result<StagingFilesystemInfo> {
    let mut info = staging_filesystem_info(root)?;
    info.cow_clone_supported = match probe_cow_clone(root) {
        Ok(supported) => supported,
        Err(error) => {
            log::debug!(
                "copy-on-write staging probe failed for {}: {:#}",
                root.path().display(),
                error
            );
            false
        }
    };
    Ok(info)
}

fn staging_filesystem_info_from_counts(
    blocks: u64,
    available_blocks: u64,
    total_inodes: u64,
    available_inodes: u64,
    fragment_size: u64,
    block_size_fallback: u64,
    base: &Path,
) -> Result<StagingFilesystemInfo> {
    let block_size = if fragment_size != 0 {
        fragment_size
    } else {
        block_size_fallback
    };
    if block_size == 0 {
        return Err(eyre!(
            "filesystem capacity for {} reported a zero block size",
            base.display()
        ));
    }

    Ok(StagingFilesystemInfo {
        total_bytes: blocks.saturating_mul(block_size),
        available_bytes: available_blocks.saturating_mul(block_size),
        // Some filesystems have no fixed inode table.
        available_inodes: if total_inodes == 0 {
            u64::MAX
        } else {
            available_inodes
        },
        block_size,
        // A trustworthy clone-capability check requires creating files on the target filesystem.
        cow_clone_supported: false,
    })
}

#[cfg(test)]
mod tests;
