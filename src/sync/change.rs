//! What kind of work each change means for either side.

use color_eyre::eyre::{eyre, Result};
use std::path::{Path, PathBuf};

use crate::actions::Action;
use crate::scan::{Change, DirEntryWithMeta as Entry};

use super::validate::safe_join;

pub(super) fn is_directory_to_file(change: &Change) -> bool {
    matches!(change, Change::Modified(old, new) if old.is_dir() && new.is_file())
}

pub(crate) fn applied_change(action: &Action) -> Option<&Change> {
    match action {
        Action::Local(change) | Action::ResolvedLocal((_, _), change) => Some(change),
        _ => None,
    }
}

pub(super) fn action_change(action: &Action) -> &Change {
    match action {
        Action::Local(change)
        | Action::Remote(change)
        | Action::ResolvedLocal((_, _), change)
        | Action::ResolvedRemote((_, _), change) => change,
        Action::Conflict(left, _) | Action::Identical(left, _) => left,
    }
}

pub(super) fn remote_change(action: &Action) -> Option<&Change> {
    match action {
        Action::Remote(change) | Action::ResolvedRemote(_, change) => Some(change),
        _ => None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ApplyDetailKind {
    File,
    Diff,
}

pub(super) fn apply_detail_kind(action: &Action) -> Option<ApplyDetailKind> {
    let change = match action {
        Action::Local(change) | Action::ResolvedLocal((_, _), change) => change,
        _ => return None,
    };

    apply_detail_kind_for_change(change)
}

pub(super) fn apply_detail_kind_for_change(change: &Change) -> Option<ApplyDetailKind> {
    match change {
        Change::Removed(_) => None,
        Change::Added(e) => e.is_file().then_some(ApplyDetailKind::File),
        Change::Modified(e1, e2) => {
            if e1.is_file() && e2.is_file() && !e1.same_contents(e2) {
                Some(ApplyDetailKind::Diff)
            } else if !e1.is_file() && e2.is_file() {
                Some(ApplyDetailKind::File)
            } else {
                None
            }
        }
    }
}

pub(super) fn detail_filename(base: &Path, action: &Action) -> Result<PathBuf> {
    match action {
        Action::Local(Change::Added(e))
        | Action::ResolvedLocal((_, _), Change::Added(e))
        | Action::Local(Change::Modified(_, e))
        | Action::ResolvedLocal((_, _), Change::Modified(_, e)) => safe_join(base, e.path()),
        _ => Err(eyre!("action has no detail filename")),
    }
}

pub(super) fn action_output_entry(action: &Action) -> Result<&Entry> {
    let change = match action {
        Action::Local(change) | Action::ResolvedLocal((_, _), change) => change,
        _ => return Err(eyre!("action has no regular file output")),
    };
    change_output_entry(change)
}

pub(super) fn change_output_entry(change: &Change) -> Result<&Entry> {
    let entry = match change {
        Change::Added(entry) | Change::Modified(_, entry) => entry,
        Change::Removed(_) => return Err(eyre!("action has no regular file output")),
    };
    if !entry.is_file() {
        return Err(eyre!("action has no regular file output"));
    }
    Ok(entry)
}

/// The entry that a published file atomically replaces. A directory cannot be
/// replaced that way; it is removed first.
pub(super) fn replacement_old_entry(action: &Action) -> Option<&Entry> {
    match applied_change(action) {
        Some(Change::Modified(old, _)) if !old.is_dir() => Some(old),
        _ => None,
    }
}

pub(super) fn is_file_metadata_change(change: &Change) -> bool {
    matches!(change, Change::Modified(old, new)
        if old.is_file() && new.is_file() && old.same_contents(new))
}
