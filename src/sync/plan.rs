//! What a sync changes in which staging wave, and what committing a wave involves.

use color_eyre::eyre::{eyre, Result, WrapErr};
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::actions::Action;
use crate::root::SyncRoot;
use crate::scan::Change;

use super::capacity::StagingFilesystemInfo;
use super::change::{
    action_change, applied_change, apply_detail_kind_for_change, change_output_entry,
    is_file_metadata_change, remote_change, ApplyDetailKind,
};
use super::directory::owner_writable;
use super::metadata::is_hard_linked_file;
use super::removal::{removed_destination_paths, ApplyOptions, RemovalBlockerPolicy, ScanPolicy};
use super::stream::{source_detail_kind, SourceDetailKind};
use super::validate::{safe_join, validate_canonical_entry_path};

const STAGING_RESERVE_BASIS_POINTS: u64 = 10_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum StagingReserve {
    Bytes(u64),
    BasisPoints(u16),
}

impl<'de> Deserialize<'de> for StagingReserve {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        enum WireReserve {
            Bytes(u64),
            BasisPoints(u16),
        }

        match WireReserve::deserialize(deserializer)? {
            WireReserve::Bytes(bytes) => Ok(Self::Bytes(bytes)),
            WireReserve::BasisPoints(basis_points) if basis_points < 10_000 => {
                Ok(Self::BasisPoints(basis_points))
            }
            WireReserve::BasisPoints(_) => Err(serde::de::Error::custom(
                "staging reserve percentage must be less than 100%",
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagingPolicy {
    pub limit_bytes: Option<u64>,
    pub reserve: StagingReserve,
}

impl Default for StagingPolicy {
    fn default() -> Self {
        Self {
            limit_bytes: None,
            reserve: StagingReserve::BasisPoints(500),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagingBudget {
    pub reserve_bytes: u64,
    pub usable_bytes: u64,
    pub budget_bytes: u64,
    /// What has to be available before anything is written, even into a clone.
    pub block_size: u64,
    pub cow_clone_supported: bool,
}

impl StagingBudget {
    /// Whether a wave can start to write that many bytes. Clones share an unknown part of
    /// them with another file.
    pub fn fits(&self, bytes: u64, clones: bool) -> bool {
        bytes == 0
            || self.usable_bytes >= self.block_size.max(1) && (clones || bytes <= self.usable_bytes)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingWave {
    pub action_indices: Vec<usize>,
    /// The directories that this wave creates, but a later one finishes.
    begun_directories: HashSet<usize>,
    /// The directories that an earlier wave has created.
    finished_directories: HashSet<usize>,
    pub local_reconstructed_bytes: u64,
    pub remote_reconstructed_bytes: u64,
    pub local_staged_regular_outputs: usize,
    pub remote_staged_regular_outputs: usize,
    pub local_exceeds_budget: bool,
    pub remote_exceeds_budget: bool,
    pub local_requires_cow_capacity: bool,
    pub remote_requires_cow_capacity: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagingWavePlan {
    pub waves: Vec<StagingWave>,
    pub hard_linked: HardLinkedTargets,
    pub local_reconstructed_bytes: u64,
    pub remote_reconstructed_bytes: u64,
    pub local_staged_regular_outputs: usize,
    pub remote_staged_regular_outputs: usize,
}

impl StagingWave {
    /// The changes to make in this wave. A directory whose contents arrive in several waves
    /// is private until the last one gives it its mode and modification time. Snapshots
    /// saved in between record it like that, so that a later sync finishes it if this one
    /// stops early.
    pub fn actions(&self, all: &[Action]) -> Vec<Action> {
        self.action_indices
            .iter()
            .map(|index| {
                let action = &all[*index];
                if self.begun_directories.contains(index) {
                    map_change(action, |change| match change {
                        Change::Added(new) => Change::Added(new.private_directory()),
                        Change::Modified(old, new) => {
                            Change::Modified(old.clone(), new.private_directory())
                        }
                        Change::Removed(old) => Change::Removed(old.clone()),
                    })
                } else if self.finished_directories.contains(index) {
                    map_change(action, |change| match change {
                        Change::Added(new) | Change::Modified(_, new) => {
                            Change::Modified(new.private_directory(), new.clone())
                        }
                        Change::Removed(old) => Change::Removed(old.clone()),
                    })
                } else {
                    action.clone()
                }
            })
            .collect()
    }
}

/// Replace the change that an action makes on either side, if it makes one.
fn map_change(action: &Action, map: impl FnOnce(&Change) -> Change) -> Action {
    match action {
        Action::Local(change) => Action::Local(map(change)),
        Action::Remote(change) => Action::Remote(map(change)),
        Action::ResolvedLocal(conflict, change) => {
            Action::ResolvedLocal(conflict.clone(), map(change))
        }
        Action::ResolvedRemote(conflict, change) => {
            Action::ResolvedRemote(conflict.clone(), map(change))
        }
        Action::Conflict(_, _) | Action::Identical(_, _) => action.clone(),
    }
}

#[derive(Debug)]
struct StagingDependencyGroup {
    action_indices: Vec<usize>,
    local_reconstructed_bytes: u64,
    remote_reconstructed_bytes: u64,
    local_staged_regular_outputs: usize,
    remote_staged_regular_outputs: usize,
    local_cow_candidate_outputs: usize,
    remote_cow_candidate_outputs: usize,
    local_requires_cow_capacity: bool,
    remote_requires_cow_capacity: bool,
    isolated: bool,
}

/// Hard-linked files on each side whose metadata changes. A private copy replaces each
/// of them, so they need staging space although their contents stay the same.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HardLinkedTargets {
    pub local: HashSet<PathBuf>,
    pub remote: HashSet<PathBuf>,
}

/// The regular files that `actions` only change the metadata of on the local side.
pub fn file_metadata_targets(actions: &[Action]) -> Vec<PathBuf> {
    actions
        .iter()
        .filter_map(applied_change)
        .filter(|change| is_file_metadata_change(change))
        .map(|change| change.path().clone())
        .collect()
}

pub fn hard_linked_files(root: &SyncRoot, paths: Vec<PathBuf>) -> Result<HashSet<PathBuf>> {
    let mut linked = HashSet::new();
    for path in paths {
        validate_canonical_entry_path(&path)
            .wrap_err_with(|| format!("invalid metadata target path {}", path.display()))?;
        if is_hard_linked_file(root, &safe_join(root.path(), &path)?)? {
            linked.insert(path);
        }
    }
    Ok(linked)
}

pub fn plan_staging_waves(
    actions: &[Action],
    hard_linked: HardLinkedTargets,
    local_budget: StagingBudget,
    remote_budget: StagingBudget,
) -> Result<StagingWavePlan> {
    validate_staging_budget("local", local_budget)?;
    validate_staging_budget("remote", remote_budget)?;
    for (index, action) in actions.iter().enumerate() {
        if index > 0 && actions[index - 1].path() >= action.path() {
            return Err(eyre!(
                "staging wave actions must be in strictly increasing path order: {} then {}",
                actions[index - 1].path().display(),
                action.path().display()
            ));
        }
        if action.is_unresolved_conflict() {
            return Err(eyre!(
                "staging wave planner cannot plan unresolved conflict {}",
                action.path().display()
            ));
        }
    }

    let mut groups = Vec::new();
    let mut directories = Vec::new();
    let mut start = 0;
    // Directories that only gain contents go along with the first of those.
    let mut leading = 0;
    while start < actions.len() {
        let mut end = start + 1;
        if action_has_directory_change(&actions[start]) {
            let below = descendants(actions, start);
            if is_splittable_directory(&actions[start], &actions[below.clone()]) {
                directories.push((start, below.end));
                if end < actions.len() {
                    start = end;
                    leading += 1;
                    continue;
                }
            } else {
                end = below.end;
            }
        }
        let mut group = staging_dependency_group(
            actions,
            start,
            end,
            &hard_linked,
            local_budget,
            remote_budget,
        )?;
        group.action_indices.splice(0..0, start - leading..start);
        groups.push(group);
        leading = 0;
        start = end;
    }

    let mut plan = StagingWavePlan {
        waves: Vec::new(),
        hard_linked,
        local_reconstructed_bytes: 0,
        remote_reconstructed_bytes: 0,
        local_staged_regular_outputs: 0,
        remote_staged_regular_outputs: 0,
    };
    let mut pending: Option<StagingWave> = None;
    for group in groups {
        plan.local_reconstructed_bytes = checked_staging_add(
            plan.local_reconstructed_bytes,
            group.local_reconstructed_bytes,
            "local aggregate reconstructed bytes",
        )?;
        plan.remote_reconstructed_bytes = checked_staging_add(
            plan.remote_reconstructed_bytes,
            group.remote_reconstructed_bytes,
            "remote aggregate reconstructed bytes",
        )?;
        plan.local_staged_regular_outputs = plan
            .local_staged_regular_outputs
            .checked_add(group.local_staged_regular_outputs)
            .ok_or_else(|| eyre!("staging wave local aggregate output count overflow"))?;
        plan.remote_staged_regular_outputs = plan
            .remote_staged_regular_outputs
            .checked_add(group.remote_staged_regular_outputs)
            .ok_or_else(|| eyre!("staging wave remote aggregate output count overflow"))?;

        if group.isolated {
            if let Some(wave) = pending.take() {
                plan.waves.push(wave);
            }
            plan.waves
                .push(staging_wave_from_group(group, local_budget, remote_budget));
            continue;
        }

        if let Some(wave) = pending.as_mut() {
            let local_bytes = checked_staging_add(
                wave.local_reconstructed_bytes,
                group.local_reconstructed_bytes,
                "local wave reconstructed bytes",
            )?;
            let remote_bytes = checked_staging_add(
                wave.remote_reconstructed_bytes,
                group.remote_reconstructed_bytes,
                "remote wave reconstructed bytes",
            )?;
            if local_bytes <= local_budget.budget_bytes
                && remote_bytes <= remote_budget.budget_bytes
            {
                wave.action_indices.extend(group.action_indices);
                wave.local_reconstructed_bytes = local_bytes;
                wave.remote_reconstructed_bytes = remote_bytes;
                wave.local_staged_regular_outputs = wave
                    .local_staged_regular_outputs
                    .checked_add(group.local_staged_regular_outputs)
                    .ok_or_else(|| eyre!("staging wave local output count overflow"))?;
                wave.remote_staged_regular_outputs = wave
                    .remote_staged_regular_outputs
                    .checked_add(group.remote_staged_regular_outputs)
                    .ok_or_else(|| eyre!("staging wave remote output count overflow"))?;
                continue;
            }
            plan.waves.push(pending.take().unwrap());
        }
        pending = Some(staging_wave_from_group(group, local_budget, remote_budget));
    }
    if let Some(wave) = pending {
        plan.waves.push(wave);
    }
    split_directories(&mut plan.waves, actions, &directories);
    Ok(plan)
}

/// The actions below the path of another one, which directly follow it.
fn descendants(actions: &[Action], index: usize) -> std::ops::Range<usize> {
    let path = actions[index].path();
    let below = actions[index + 1..].partition_point(|action| action.path().starts_with(path));
    index + 1..index + 1 + below
}

/// Whether later waves can add to a directory after this action. Whatever removes a
/// directory has to stay together with what empties it.
fn is_splittable_directory(action: &Action, descendants: &[Action]) -> bool {
    let results_in_directory = |change: &Change| match change {
        Change::Added(new) | Change::Modified(_, new) => new.is_dir(),
        Change::Removed(_) => false,
    };
    let (change, is_opposite): (_, fn(&Action) -> bool) = match action {
        Action::Local(change) | Action::ResolvedLocal(_, change) => {
            (change, |action| remote_change(action).is_some())
        }
        Action::Remote(change) | Action::ResolvedRemote(_, change) => {
            (change, |action| applied_change(action).is_some())
        }
        Action::Identical(left, right) => {
            return results_in_directory(left) && results_in_directory(right);
        }
        Action::Conflict(_, _) => return false,
    };
    // Finishing a read-only directory would look like its owner had just made it read-only,
    // which refuses other changes in it.
    results_in_directory(change)
        && (owner_writable(change_mode(change)) || !descendants.iter().any(is_opposite))
}

fn change_mode(change: &Change) -> u32 {
    match change {
        Change::Added(entry) | Change::Removed(entry) | Change::Modified(_, entry) => entry.mode(),
    }
}

/// Finish directories in the wave of their last descendant, because the changes before that
/// need them to be writable, and set their modification time. Each directory comes with
/// where its descendants end.
fn split_directories(
    waves: &mut [StagingWave],
    actions: &[Action],
    directories: &[(usize, usize)],
) {
    let mut wave_of = vec![0; actions.len()];
    for (number, wave) in waves.iter().enumerate() {
        for index in &wave.action_indices {
            wave_of[*index] = number;
        }
    }
    let mut moved = HashSet::new();
    let mut finished = vec![Vec::new(); waves.len()];
    for &(directory, end) in directories {
        let (first, last) = (wave_of[directory], wave_of[end - 1]);
        let change =
            applied_change(&actions[directory]).or_else(|| remote_change(&actions[directory]));
        let (Some(change), true) = (change, first != last) else {
            continue;
        };
        if matches!(change, Change::Modified(old, _) if old.is_dir()) {
            moved.insert(directory);
        } else {
            waves[first].begun_directories.insert(directory);
            waves[last].finished_directories.insert(directory);
        }
        finished[last].push(directory);
    }
    for (wave, finished) in waves.iter_mut().zip(finished) {
        wave.action_indices.retain(|index| !moved.contains(index));
        wave.action_indices.extend(finished);
        wave.action_indices.sort_unstable();
    }
}

fn validate_staging_budget(side: &str, budget: StagingBudget) -> Result<()> {
    if budget.budget_bytes > budget.usable_bytes {
        return Err(eyre!(
            "invalid {side} staging budget: target {} exceeds usable {} with reserve {}",
            budget.budget_bytes,
            budget.usable_bytes,
            budget.reserve_bytes
        ));
    }
    Ok(())
}

fn action_has_directory_change(action: &Action) -> bool {
    match action {
        Action::Identical(left, right) => left.is_dir() || right.is_dir(),
        Action::ResolvedLocal((left, right), resolved)
        | Action::ResolvedRemote((left, right), resolved) => {
            left.is_dir() || right.is_dir() || resolved.is_dir()
        }
        _ => action_change(action).is_dir(),
    }
}

fn staging_dependency_group(
    actions: &[Action],
    start: usize,
    end: usize,
    hard_linked: &HardLinkedTargets,
    local_budget: StagingBudget,
    remote_budget: StagingBudget,
) -> Result<StagingDependencyGroup> {
    let mut group = StagingDependencyGroup {
        action_indices: (start..end).collect(),
        local_reconstructed_bytes: 0,
        remote_reconstructed_bytes: 0,
        local_staged_regular_outputs: 0,
        remote_staged_regular_outputs: 0,
        local_cow_candidate_outputs: 0,
        remote_cow_candidate_outputs: 0,
        local_requires_cow_capacity: false,
        remote_requires_cow_capacity: false,
        isolated: false,
    };
    for action in &actions[start..end] {
        let (local, change) = match action {
            Action::Local(change) | Action::ResolvedLocal((_, _), change) => (Some(true), change),
            Action::Remote(change) | Action::ResolvedRemote((_, _), change) => {
                (Some(false), change)
            }
            Action::Identical(_, _) => (None, action_change(action)),
            Action::Conflict(_, _) => unreachable!("unresolved conflicts were rejected"),
        };
        let Some(local) = local else {
            continue;
        };
        let targets = if local {
            &hard_linked.local
        } else {
            &hard_linked.remote
        };
        let copied = is_file_metadata_change(change) && targets.contains(change.path());
        let detail_kind = apply_detail_kind_for_change(change);
        if detail_kind.is_none() && !copied {
            continue;
        }
        // The private copy of a hard-linked file starts as a clone, too.
        let cow_candidate = copied || detail_kind == Some(ApplyDetailKind::Diff);
        // Diff staging is planned pessimistically at the full reconstructed logical size.
        let size = change_output_entry(change)?.size();
        if local {
            group.local_reconstructed_bytes = checked_staging_add(
                group.local_reconstructed_bytes,
                size,
                "local dependency-group reconstructed bytes",
            )?;
            group.local_staged_regular_outputs = group
                .local_staged_regular_outputs
                .checked_add(1)
                .ok_or_else(|| eyre!("staging wave local group output count overflow"))?;
            if cow_candidate {
                group.local_cow_candidate_outputs += 1;
            }
        } else {
            group.remote_reconstructed_bytes = checked_staging_add(
                group.remote_reconstructed_bytes,
                size,
                "remote dependency-group reconstructed bytes",
            )?;
            group.remote_staged_regular_outputs = group
                .remote_staged_regular_outputs
                .checked_add(1)
                .ok_or_else(|| eyre!("staging wave remote group output count overflow"))?;
            if cow_candidate {
                group.remote_cow_candidate_outputs += 1;
            }
        }
    }
    let (local_isolated, local_requires_cow_capacity) = validate_staging_group_side(
        "local",
        group.local_reconstructed_bytes,
        group.local_staged_regular_outputs,
        group.local_cow_candidate_outputs == 1,
        local_budget.cow_clone_supported,
        local_budget,
        actions[start].path(),
    )?;
    let (remote_isolated, remote_requires_cow_capacity) = validate_staging_group_side(
        "remote",
        group.remote_reconstructed_bytes,
        group.remote_staged_regular_outputs,
        group.remote_cow_candidate_outputs == 1,
        remote_budget.cow_clone_supported,
        remote_budget,
        actions[start].path(),
    )?;
    group.isolated |= local_isolated || remote_isolated;
    group.local_requires_cow_capacity = local_requires_cow_capacity;
    group.remote_requires_cow_capacity = remote_requires_cow_capacity;
    Ok(group)
}

fn validate_staging_group_side(
    side: &str,
    required: u64,
    outputs: usize,
    single_cow_candidate: bool,
    cow_clone_supported: bool,
    budget: StagingBudget,
    path: &Path,
) -> Result<(bool, bool)> {
    let can_clone = outputs == 1 && single_cow_candidate && cow_clone_supported;
    if !budget.fits(required, false) {
        if budget.fits(required, can_clone) {
            return Ok((true, true));
        }
        return Err(eyre!(
            "not enough free space for {side} staging at {}: this dependency group needs {}, but only {} is available above the configured minimum free-space reserve of {}.\n{}\nThis dependency group cannot be split further. The only exception is an isolated modified file that can use filesystem copy-on-write and prepare-time physical-space monitoring, if at least one filesystem block of {} is available above the reserve.",
            path.display(),
            format_staging_bytes(required),
            format_staging_bytes(budget.usable_bytes),
            format_staging_bytes(budget.reserve_bytes),
            staging_reserve_guidance(side, budget.reserve_bytes),
            format_staging_bytes(budget.block_size)
        ));
    }
    if required <= budget.budget_bytes {
        return Ok((false, false));
    }
    if outputs != 1 {
        return Err(eyre!(
            "unsafe {side} staging dependency group at {} requires {required} bytes across {outputs} regular outputs, exceeding wave target {}",
            path.display(),
            budget.budget_bytes
        ));
    }
    Ok((true, false))
}

fn format_staging_bytes(bytes: u64) -> String {
    const KB: u64 = 1_000;
    const MB: u64 = 1_000_000;
    const GB: u64 = 1_000_000_000;
    const TB: u64 = 1_000_000_000_000;
    let human = if bytes < KB {
        format!("{bytes} B")
    } else if bytes < MB {
        format!("{:.2} KB", bytes as f64 / KB as f64)
    } else if bytes < GB {
        format!("{:.2} MB", bytes as f64 / MB as f64)
    } else if bytes < TB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else {
        format!("{:.2} TB", bytes as f64 / TB as f64)
    };
    format!("{human} ({bytes} bytes)")
}

fn staging_reserve_guidance(side: &str, reserve_bytes: u64) -> String {
    let host = if side == "remote" {
        "the remote host"
    } else {
        "this host"
    };
    if reserve_bytes == 0 {
        return format!(
            "The staging reserve is already disabled (--staging-reserve 0%), so free disk space on {host} before retrying."
        );
    }
    format!(
        "The reserve is the minimum space Duet leaves free on {host} (5% of the filesystem's total capacity by default). Free disk space there, or set --staging-reserve <size|percent> below the displayed reserve; --staging-reserve 0% disables it. Absolute sizes such as 10GiB are also accepted."
    )
}

fn staging_wave_from_group(
    group: StagingDependencyGroup,
    local_budget: StagingBudget,
    remote_budget: StagingBudget,
) -> StagingWave {
    StagingWave {
        action_indices: group.action_indices,
        begun_directories: HashSet::new(),
        finished_directories: HashSet::new(),
        local_reconstructed_bytes: group.local_reconstructed_bytes,
        remote_reconstructed_bytes: group.remote_reconstructed_bytes,
        local_staged_regular_outputs: group.local_staged_regular_outputs,
        remote_staged_regular_outputs: group.remote_staged_regular_outputs,
        local_exceeds_budget: group.local_reconstructed_bytes > local_budget.budget_bytes,
        remote_exceeds_budget: group.remote_reconstructed_bytes > remote_budget.budget_bytes,
        local_requires_cow_capacity: group.local_requires_cow_capacity,
        remote_requires_cow_capacity: group.remote_requires_cow_capacity,
    }
}

fn checked_staging_add(left: u64, right: u64, context: &str) -> Result<u64> {
    left.checked_add(right)
        .ok_or_else(|| eyre!("staging wave {context} overflow: {left} + {right}"))
}

impl StagingPolicy {
    pub fn budget(self, filesystem: StagingFilesystemInfo) -> StagingBudget {
        let reserve_bytes = match self.reserve {
            StagingReserve::Bytes(bytes) => bytes,
            StagingReserve::BasisPoints(basis_points) => {
                ((filesystem.total_bytes as u128 * basis_points as u128)
                    / STAGING_RESERVE_BASIS_POINTS as u128) as u64
            }
        };
        let usable_bytes = filesystem.available_bytes.saturating_sub(reserve_bytes);
        let budget_bytes = self
            .limit_bytes
            .map_or(usable_bytes, |limit| limit.min(usable_bytes));
        StagingBudget {
            reserve_bytes,
            usable_bytes,
            budget_bytes,
            block_size: filesystem.block_size,
            cow_clone_supported: filesystem.cow_clone_supported,
        }
    }
}

pub(super) fn readonly_directory_metadata_changes(actions: &[Action]) -> HashSet<PathBuf> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Remote(Change::Modified(old, new))
            | Action::ResolvedRemote((_, _), Change::Modified(old, new))
                if old.is_dir()
                    && new.is_dir()
                    && owner_writable(old.mode())
                    && !owner_writable(new.mode()) =>
            {
                Some(new.path().clone())
            }
            _ => None,
        })
        .collect()
}

pub(super) fn planned_destination_directories(actions: &[Action]) -> HashSet<PathBuf> {
    actions
        .iter()
        .filter_map(|action| match applied_change(action) {
            Some(Change::Added(entry)) if entry.is_dir() => Some(entry.path().clone()),
            _ => None,
        })
        .collect()
}

/// Local files and symlinks that are replaced with directories.
pub(super) fn replaced_destination_paths(actions: &[Action]) -> HashSet<PathBuf> {
    directories_replacing_others(actions.iter().filter_map(applied_change))
}

pub(super) fn directories_replacing_others<'a>(
    changes: impl Iterator<Item = &'a Change>,
) -> HashSet<PathBuf> {
    changes
        .filter_map(|change| match change {
            Change::Modified(old, new) if !old.is_dir() && new.is_dir() => Some(new.path().clone()),
            _ => None,
        })
        .collect()
}

pub(super) fn is_below_any(path: &Path, directories: &HashSet<PathBuf>) -> bool {
    !directories.is_empty()
        && path
            .ancestors()
            .skip(1)
            .any(|ancestor| directories.contains(ancestor))
}

pub(super) struct ParentMutation {
    pub(super) path: PathBuf,
    pub(super) allow_missing_parent: bool,
}

pub(super) struct MetadataTarget {
    pub(super) path: PathBuf,
    /// Whether the entry is updated in place, unless it has other hard links.
    pub(super) metadata_only: bool,
}

pub(super) struct SourceRead {
    pub(super) path: PathBuf,
    pub(super) description: &'static str,
}

pub(super) struct CommitPlan {
    pub(super) removal_policy: RemovalBlockerPolicy,
    pub(super) removed_destination_paths: HashSet<PathBuf>,
    pub(super) readonly_directory_metadata_changes: HashSet<PathBuf>,
    pub(super) planned_destination_directories: HashSet<PathBuf>,
    pub(super) replaced_destination_paths: HashSet<PathBuf>,
    pub(super) metadata_targets: Vec<MetadataTarget>,
    pub(super) parent_mutations: Vec<ParentMutation>,
    pub(super) source_reads: Vec<SourceRead>,
}

impl CommitPlan {
    pub(super) fn new(
        _base: &Path,
        actions: &[Action],
        scan_policy: Option<&ScanPolicy>,
        apply_options: ApplyOptions,
    ) -> Result<Self> {
        let mut source_reads = Vec::new();
        for action in actions {
            if let Some(kind) = source_detail_kind(action) {
                let path = match kind {
                    SourceDetailKind::File(path) | SourceDetailKind::Diff(path) => path,
                };
                source_reads.push(SourceRead {
                    path: path.clone(),
                    description: "source detail",
                });
            }
            match action {
                Action::Local(Change::Modified(old, new))
                | Action::ResolvedLocal((_, _), Change::Modified(old, new))
                    if old.is_file() && new.is_file() && !old.same_contents(new) =>
                {
                    source_reads.push(SourceRead {
                        path: old.path().clone(),
                        description: "destination signature",
                    });
                }
                _ => {}
            }
        }

        Ok(Self {
            removal_policy: RemovalBlockerPolicy::new(scan_policy, apply_options)?,
            removed_destination_paths: removed_destination_paths(actions),
            readonly_directory_metadata_changes: readonly_directory_metadata_changes(actions),
            planned_destination_directories: planned_destination_directories(actions),
            replaced_destination_paths: replaced_destination_paths(actions),
            metadata_targets: apply_metadata_targets(actions),
            parent_mutations: apply_parent_mutations(actions),
            source_reads,
        })
    }
}

fn apply_parent_mutations(actions: &[Action]) -> Vec<ParentMutation> {
    let mut mutations = Vec::new();
    for action in actions {
        match action {
            Action::Local(change) | Action::ResolvedLocal((_, _), change) => match change {
                Change::Removed(e) => mutations.push(ParentMutation {
                    path: e.path().clone(),
                    allow_missing_parent: false,
                }),
                Change::Added(e) => mutations.push(ParentMutation {
                    path: e.path().clone(),
                    allow_missing_parent: true,
                }),
                Change::Modified(old, new) if old.is_file() && new.is_file() => {
                    if !old.same_contents(new) {
                        mutations.push(ParentMutation {
                            path: new.path().clone(),
                            allow_missing_parent: false,
                        });
                    }
                }
                Change::Modified(old, new) if old.is_dir() && new.is_dir() => {}
                Change::Modified(old, new) if old.is_symlink() && new.is_symlink() => {
                    if !old.same_target(new) {
                        mutations.push(ParentMutation {
                            path: new.path().clone(),
                            allow_missing_parent: false,
                        });
                    }
                }
                Change::Modified(_, new) => mutations.push(ParentMutation {
                    path: new.path().clone(),
                    allow_missing_parent: false,
                }),
            },
            _ => {}
        }
    }
    mutations
}

fn apply_metadata_targets(actions: &[Action]) -> Vec<MetadataTarget> {
    actions
        .iter()
        .filter_map(applied_change)
        .filter(|change| !matches!(change, Change::Added(_)))
        .map(|change| MetadataTarget {
            path: change.path().clone(),
            metadata_only: is_file_metadata_change(change)
                || matches!(change, Change::Modified(old, new)
                    if old.is_symlink() && new.is_symlink() && old.same_target(new)),
        })
        .collect()
}

#[cfg(test)]
mod tests;
