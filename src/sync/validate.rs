//! Checks of paths, entries, and changes, none of which either side takes on trust.

use color_eyre::eyre::{eyre, Result, WrapErr};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use crate::actions::Action;
use crate::scan::{is_internal_path, Change, ContentDigest, DirEntryWithMeta as Entry};

use super::change::remote_change;
use super::plan::{directories_replacing_others, is_below_any, replaced_destination_paths};

pub fn validate_relative_path(path: &Path) -> Result<()> {
    validate_relative_path_components(path)?;

    if !path
        .components()
        .any(|component| matches!(component, Component::Normal(_)))
    {
        return Err(eyre!(
            "path {} must name an entry below the sync base",
            path.display()
        ));
    }

    Ok(())
}

pub fn validate_scan_path(path: &Path) -> Result<()> {
    validate_relative_path_components(path)
}

fn validate_relative_path_components(path: &Path) -> Result<()> {
    for component in path.components() {
        match component {
            Component::Normal(_) => {}
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(eyre!(
                    "path {} must not contain .. components",
                    path.display()
                ));
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(eyre!(
                    "path {} must be relative to the sync base",
                    path.display()
                ));
            }
        }
    }

    Ok(())
}

pub fn safe_join(base: &Path, path: &Path) -> Result<PathBuf> {
    validate_relative_path(path)?;
    Ok(base.join(path))
}

pub fn validate_entries(description: &str, entries: &[Entry]) -> Result<()> {
    for entry in entries {
        validate_canonical_entry_path(entry.path()).wrap_err_with(|| {
            format!(
                "invalid {} entry path {}",
                description,
                entry.path().display()
            )
        })?;
    }
    Ok(())
}

pub fn validate_actions(actions: &[Action]) -> Result<()> {
    for action in actions {
        match action {
            Action::Local(change) | Action::Remote(change) => validate_change(change)?,
            Action::Conflict(left, right) => {
                validate_change(left)?;
                validate_change(right)?;
            }
            Action::ResolvedLocal((left, right), change)
            | Action::ResolvedRemote((left, right), change) => {
                validate_change(left)?;
                validate_change(right)?;
                validate_change(change)?;
            }
            Action::Identical(left, right) => {
                validate_change(left)?;
                validate_change(right)?;
            }
        }
    }
    Ok(())
}

pub(super) fn validate_staged_structure(actions: &[Action], all_old: &[Entry]) -> Result<()> {
    let mut previous_path: Option<&Path> = None;
    for action in actions {
        let changes: Vec<&Change> = match action {
            Action::Local(change) | Action::Remote(change) => vec![change],
            Action::Conflict(left, right) | Action::Identical(left, right) => vec![left, right],
            Action::ResolvedLocal((left, right), resolved)
            | Action::ResolvedRemote((left, right), resolved) => vec![left, right, resolved],
        };
        let mut paths = Vec::with_capacity(changes.len());
        for change in changes {
            let path = match change {
                Change::Added(entry) | Change::Removed(entry) => entry.path(),
                Change::Modified(old, new) => {
                    if old.path() != new.path() {
                        return Err(eyre!(
                            "modified change path mismatch: {} and {}",
                            old.path().display(),
                            new.path().display()
                        ));
                    }
                    new.path()
                }
            };
            paths.push(path.as_path());
        }
        let path = paths[0];
        if let Some(previous) = previous_path.filter(|previous| *previous >= path) {
            return Err(eyre!(
                "staged actions must be in strictly increasing path order: {} then {}",
                previous.display(),
                path.display()
            ));
        }
        previous_path = Some(path);
        for compound_path in paths.into_iter().skip(1) {
            if compound_path != path {
                return Err(eyre!(
                    "compound action path mismatch: action {} contains change {}",
                    path.display(),
                    compound_path.display()
                ));
            }
        }
    }
    validate_replaced_descendants(actions)?;
    validate_manifest_order(all_old)
}

/// Nothing exists yet below a file or symlink that a directory replaces, so entries
/// there can only be added. Looking for any other entry could follow the symlink, which
/// is why this has to be checked before the filesystem is.
fn validate_replaced_descendants(actions: &[Action]) -> Result<()> {
    let local = replaced_destination_paths(actions);
    let remote = directories_replacing_others(actions.iter().filter_map(remote_change));
    if local.is_empty() && remote.is_empty() {
        return Ok(());
    }
    for action in actions {
        let below_local = is_below_any(action.path(), &local);
        let below_remote = is_below_any(action.path(), &remote);
        let compatible = match action {
            Action::Local(change)
            | Action::ResolvedLocal(_, change)
            | Action::Remote(change)
            | Action::ResolvedRemote(_, change) => {
                let (below_destination, below_source) =
                    if matches!(action, Action::Local(_) | Action::ResolvedLocal(_, _)) {
                        (below_local, below_remote)
                    } else {
                        (below_remote, below_local)
                    };
                (!below_destination || matches!(change, Change::Added(_)))
                    && (!below_source || matches!(change, Change::Removed(_)))
            }
            Action::Identical(left, right) => {
                !(below_local || below_remote)
                    || matches!((left, right), (Change::Removed(_), Change::Removed(_)))
            }
            // Unresolved conflicts are not applied.
            Action::Conflict(_, _) => true,
        };
        if !compatible {
            return Err(eyre!(
                "{} cannot exist below a path that is not a directory yet",
                action.path().display()
            ));
        }
    }
    Ok(())
}

pub fn validate_strong_actions(actions: &[Action]) -> Result<()> {
    validate_actions(actions)?;
    for action in actions {
        match action {
            Action::Local(change) | Action::Remote(change) => validate_strong_change(change)?,
            Action::Conflict(left, right) | Action::Identical(left, right) => {
                validate_strong_change(left)?;
                validate_strong_change(right)?;
            }
            Action::ResolvedLocal((left, right), change)
            | Action::ResolvedRemote((left, right), change) => {
                validate_strong_change(left)?;
                validate_strong_change(right)?;
                validate_strong_change(change)?;
            }
        }
    }
    Ok(())
}

pub(crate) fn validate_strong_change(change: &Change) -> Result<()> {
    match change {
        Change::Added(entry) | Change::Removed(entry) => validate_strong_entry(entry),
        Change::Modified(old, new) => {
            validate_strong_entry(old)?;
            validate_strong_entry(new)
        }
    }
}

fn validate_strong_entry(entry: &Entry) -> Result<()> {
    if entry.is_file() {
        required_digest(entry)?;
    }
    Ok(())
}

pub(super) fn required_digest(entry: &Entry) -> Result<ContentDigest> {
    entry.digest().ok_or_else(|| {
        eyre!(
            "strong-digest action entry {} is missing its content digest",
            entry.path().display()
        )
    })
}

/// Check a list of changes from another process, before anything else looks at it.
pub(crate) fn validate_changes(changes: &[Change]) -> Result<()> {
    let mut previous: Option<&Path> = None;
    for change in changes {
        validate_change(change)?;
        let path = change.path();
        if previous.map_or(false, |previous| previous >= path.as_path()) {
            return Err(eyre!(
                "changes must be in strictly increasing path order: {}",
                path.display()
            ));
        }
        previous = Some(path);
    }
    Ok(())
}

/// Check a list of entries from another process.
pub(crate) fn validate_manifest(entries: &[Entry]) -> Result<()> {
    for entry in entries {
        validate_entry(entry)?;
    }
    validate_manifest_order(entries)
}

pub(crate) fn validate_manifest_order(entries: &[Entry]) -> Result<()> {
    for entries in entries.windows(2) {
        if entries[0].path() >= entries[1].path() {
            return Err(eyre!(
                "manifest entries must be in strictly increasing path order: {} then {}",
                entries[0].path().display(),
                entries[1].path().display()
            ));
        }
    }
    Ok(())
}

fn validate_change(change: &Change) -> Result<()> {
    match change {
        Change::Added(entry) | Change::Removed(entry) => validate_entry(entry),
        Change::Modified(old, new) => {
            validate_entry(old)?;
            validate_entry(new)?;
            if old.path() != new.path() {
                return Err(eyre!(
                    "change of {} also refers to {}",
                    old.path().display(),
                    new.path().display()
                ));
            }
            Ok(())
        }
    }
}

fn validate_entry(entry: &Entry) -> Result<()> {
    validate_canonical_entry_path(entry.path())
        .wrap_err_with(|| format!("invalid action entry path {}", entry.path().display()))?;
    if entry.is_dir() && entry.is_symlink() {
        return Err(eyre!(
            "action entry {} is both a directory and a symlink",
            entry.path().display()
        ));
    }
    // Scans never report these.
    if is_internal_path(entry.path()) {
        return Err(eyre!(
            "action entry path {} is reserved for Duet's own temporary files",
            entry.path().display()
        ));
    }
    Ok(())
}

pub(super) fn validate_canonical_entry_path(path: &Path) -> Result<()> {
    validate_relative_path(path)?;
    let bytes = path.as_os_str().as_bytes();
    if bytes.is_empty()
        || bytes
            .split(|byte| *byte == b'/')
            .any(|component| component.is_empty() || component == b".")
    {
        return Err(eyre!(
            "path {} must use nonempty canonical components without . aliases",
            path.display()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests;
