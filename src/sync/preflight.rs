//! Checks that run before anything changes.

use color_eyre::eyre::{eyre, Result, WrapErr};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::actions::Action;
use crate::root::{Stat, SyncRoot};

use super::directory::{
    directory_is_writable, is_owned, open_directory_for_access, output_parent, owner_writable,
};
use super::plan::{is_below_any, CommitPlan, ParentMutation, SourceRead};
use super::removal::{
    preflight_removed_directories, removal_blocker_report, ApplyOptions, ApplyPreflightReport,
    ScanPolicy,
};
use super::validate::{safe_join, validate_actions, validate_staged_structure};

pub fn preflight_apply_with_policy(
    root: &SyncRoot,
    actions: &Vec<Action>,
    scan_policy: Option<&ScanPolicy>,
    apply_options: ApplyOptions,
) -> Result<()> {
    validate_actions(actions)?;
    validate_staged_structure(actions, &[])?;
    let plan = CommitPlan::new(root.path(), actions, scan_policy, apply_options)?;
    preflight_commit_plan(root, &plan, apply_options)
}

pub(super) fn preflight_commit_plan(
    root: &SyncRoot,
    plan: &CommitPlan,
    apply_options: ApplyOptions,
) -> Result<()> {
    let base = root.path();
    preflight_source_reads_from_plan(root, &plan.source_reads)?;
    let report =
        removal_blocker_report(root, &plan.removed_destination_paths, &plan.removal_policy)?;
    if let Some(blocker) = report.blockers.iter().find(|blocker| !blocker.prunable) {
        return Err(blocker.to_error(apply_options.prune_ignored));
    }
    preflight_removed_directories(root, &plan.removed_destination_paths, &plan.removal_policy)?;

    let mut replaced_hard_links = Vec::new();
    for target in &plan.metadata_targets {
        let target_path = safe_join(base, &target.path)?;
        let metadata = root.stat(&target_path).wrap_err_with(|| {
            format!(
                "unable to preflight destination metadata for {}",
                target_path.display()
            )
        })?;
        if target.metadata_only && !metadata.is_dir() && metadata.nlink() > 1 {
            replaced_hard_links.push(ParentMutation {
                path: target.path.clone(),
                allow_missing_parent: false,
            });
        }
    }

    for mutation in plan.parent_mutations.iter().chain(&replaced_hard_links) {
        let target = &mutation.path;
        let Some(parent) = target.parent() else {
            continue;
        };
        let parent_path = if parent.as_os_str().is_empty() {
            base.to_path_buf()
        } else {
            safe_join(base, parent)?
        };
        if is_below_any(target, &plan.replaced_destination_paths) {
            // The parent is created after a file or symlink above it is removed.
            // Until then it cannot be inspected without following that symlink.
            continue;
        }
        let meta = match root.stat(&parent_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if plan.planned_destination_directories.contains(parent) {
                    continue;
                }
                if mutation.allow_missing_parent {
                    preflight_creatable_directory(root, &parent_path)?;
                    continue;
                }
                return Err(eyre!(
                    "destination parent {} does not exist",
                    parent_path.display()
                ));
            }
            Err(error) => {
                return Err(error).wrap_err_with(|| {
                    format!(
                        "unable to preflight destination parent {}",
                        parent_path.display()
                    )
                });
            }
        };
        if !meta.is_dir() {
            return Err(eyre!(
                "destination parent {} is not a directory",
                parent_path.display()
            ));
        }
        if directory_is_writable(&meta, || root.open_directory(&parent_path)) {
            continue;
        }

        // Only its owner can make a directory writable for the duration of a change.
        if !is_owned(&meta) || plan.readonly_directory_metadata_changes.contains(parent) {
            return Err(eyre!(
                "destination parent {} is not writable",
                parent_path.display()
            ));
        }
    }
    Ok(())
}

/// Check the directory that a missing parent would have to be created in.
fn preflight_creatable_directory(root: &SyncRoot, path: &Path) -> Result<()> {
    let ancestor = nearest_existing_directory(root, path)?;
    let meta = root
        .stat(ancestor)
        .wrap_err_with(|| format!("unable to preflight {}", ancestor.display()))?;
    if !directory_is_writable(&meta, || root.open_directory(ancestor)) {
        return Err(eyre!(
            "destination parent ancestor {} is not writable",
            ancestor.display()
        ));
    }
    Ok(())
}

/// `path` itself, or the closest directory above it, if that does not exist.
pub(super) fn nearest_existing_directory<'a>(root: &SyncRoot, path: &'a Path) -> Result<&'a Path> {
    let mut current = path;
    loop {
        match root.stat(current) {
            Ok(meta) if meta.is_dir() => return Ok(current),
            Ok(_) => return Err(eyre!("{} is not a directory", current.display())),
            Err(error) if error.kind() == io::ErrorKind::NotFound && current != root.path() => {
                current = output_parent(current);
            }
            Err(error) => {
                return Err(error)
                    .wrap_err_with(|| format!("unable to inspect {}", current.display()));
            }
        }
    }
}

pub fn preflight_apply_report(
    root: &SyncRoot,
    actions: &Vec<Action>,
    scan_policy: Option<&ScanPolicy>,
    apply_options: ApplyOptions,
) -> Result<ApplyPreflightReport> {
    validate_actions(actions)?;
    validate_staged_structure(actions, &[])?;
    let plan = CommitPlan::new(root.path(), actions, scan_policy, apply_options)?;
    removal_blocker_report(root, &plan.removed_destination_paths, &plan.removal_policy)
}

pub fn preflight_state_save(state_path: &Path) -> Result<()> {
    let parent = state_path.parent().ok_or_else(|| {
        eyre!(
            "state file {} has no parent directory",
            state_path.display()
        )
    })?;

    preflight_directory_writable_or_creatable(parent, "state directory")?;

    if state_path
        .try_exists()
        .wrap_err_with(|| format!("unable to preflight state file {}", state_path.display()))?
    {
        let meta = fs::symlink_metadata(state_path).wrap_err_with(|| {
            format!(
                "unable to preflight state file metadata for {}",
                state_path.display()
            )
        })?;
        if !meta.is_file() {
            return Err(eyre!(
                "state path {} is not a regular file",
                state_path.display()
            ));
        }
        if !owner_writable(meta.permissions().mode()) {
            return Err(eyre!("state file {} is not writable", state_path.display()));
        }
        fs::OpenOptions::new()
            .write(true)
            .open(state_path)
            .wrap_err_with(|| {
                format!(
                    "unable to open state file {} for writing",
                    state_path.display()
                )
            })?;
    }

    Ok(())
}

fn preflight_directory_writable_or_creatable(path: &Path, description: &str) -> Result<()> {
    if path
        .try_exists()
        .wrap_err_with(|| format!("unable to preflight {} {}", description, path.display()))?
    {
        return preflight_existing_writable_directory(path, description);
    }

    let ancestor = nearest_existing_ancestor(path).ok_or_else(|| {
        eyre!(
            "unable to find existing ancestor for {} {}",
            description,
            path.display()
        )
    })?;
    preflight_existing_writable_directory(&ancestor, "state directory ancestor")
}

fn nearest_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut current = path.to_path_buf();
    loop {
        if current.try_exists().ok()? {
            return Some(current);
        }
        if !current.pop() {
            return None;
        }
    }
}

fn preflight_existing_writable_directory(path: &Path, description: &str) -> Result<()> {
    let name = std::ffi::CString::new(path.as_os_str().as_bytes())?;
    let meta = Stat::at(libc::AT_FDCWD, &name).wrap_err_with(|| {
        format!(
            "unable to preflight {} metadata for {}",
            description,
            path.display()
        )
    })?;
    if !meta.is_dir() {
        return Err(eyre!(
            "{} {} is not a directory",
            description,
            path.display()
        ));
    }
    if !directory_is_writable(&meta, || open_directory_for_access(path)) {
        return Err(eyre!("{} {} is not writable", description, path.display()));
    }
    Ok(())
}

fn preflight_source_reads_from_plan(root: &SyncRoot, source_reads: &[SourceRead]) -> Result<()> {
    for source in source_reads {
        preflight_read_file(root, &source.path, source.description)?;
    }
    Ok(())
}

pub(super) fn preflight_read_file(root: &SyncRoot, path: &Path, description: &str) -> Result<()> {
    let filename = safe_join(root.path(), path)?;
    root.open_file(&filename).wrap_err_with(|| {
        format!(
            "unable to preflight {} read for {}",
            description,
            filename.display()
        )
    })?;
    Ok(())
}

#[cfg(test)]
mod tests;
