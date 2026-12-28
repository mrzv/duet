//! What keeps directories from being removed, and pruning what may go with them.

use color_eyre::eyre::{eyre, Result, WrapErr};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};

use crate::actions::Action;
use crate::journal::PRUNE_PREFIX;
use crate::profile::{Ignore, Prune};
use crate::root::{Child, SyncRoot};
use crate::scan::location::{Location, Locations};
use crate::scan::Change;
use crate::sync_error::display_path;

use super::directory::{directory_is_writable, path_component_cstring};
use super::durability::MutationDurabilityLedger;
use super::staging::temp_nonce;
use super::validate::safe_join;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ApplyOptions {
    pub prune_ignored: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ApplyPreflightReport {
    pub blockers: Vec<RemovalBlocker>,
}

impl ApplyPreflightReport {
    pub fn has_unprunable_blockers(&self) -> bool {
        self.blockers.iter().any(|blocker| !blocker.prunable)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalBlocker {
    pub parent: PathBuf,
    pub child: PathBuf,
    pub kind: RemovalBlockerType,
    pub pattern: Option<String>,
    pub prunable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum RemovalBlockerType {
    Ignored,
    Prune,
    Excluded,
    Unexpected,
}

impl RemovalBlocker {
    pub(super) fn to_error(&self, prune_ignored: bool) -> color_eyre::eyre::Report {
        removal_blocker_error(
            &self.parent,
            &self.child,
            self.kind.to_internal(self.pattern.as_deref()),
            prune_ignored,
        )
    }
}

impl RemovalBlockerType {
    fn to_internal<'a>(self, pattern: Option<&'a str>) -> RemovalBlockerKind<'a> {
        match self {
            RemovalBlockerType::Ignored => RemovalBlockerKind::Ignored(pattern.unwrap_or("")),
            RemovalBlockerType::Prune => RemovalBlockerKind::Prune(pattern.unwrap_or("")),
            RemovalBlockerType::Excluded => RemovalBlockerKind::Excluded,
            RemovalBlockerType::Unexpected => RemovalBlockerKind::Unexpected,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ScanPolicy {
    pub locations: Locations,
    pub ignore: Ignore,
    pub prune: Prune,
    pub excludes: Vec<PathBuf>,
}

impl ScanPolicy {
    #[cfg(test)]
    pub fn new(locations: Locations, ignore: Ignore) -> Self {
        Self::with_prune(locations, ignore, Vec::new())
    }

    pub fn with_prune(locations: Locations, ignore: Ignore, prune: Prune) -> Self {
        Self {
            locations,
            ignore,
            prune,
            excludes: Vec::new(),
        }
    }

    pub fn with_excludes(mut self, excludes: Vec<PathBuf>) -> Self {
        self.excludes = excludes;
        self
    }
}

pub(super) struct RemovalBlockerPolicy {
    locations: Locations,
    ignore: Vec<(String, regex::Regex)>,
    prune: Vec<(String, regex::Regex)>,
    prune_ignored: bool,
    excludes: Vec<PathBuf>,
}

enum RemovalBlockerKind<'a> {
    Ignored(&'a str),
    Prune(&'a str),
    Excluded,
    Unexpected,
}

impl<'a> RemovalBlockerKind<'a> {
    fn blocker_type(&self) -> RemovalBlockerType {
        match self {
            RemovalBlockerKind::Ignored(_) => RemovalBlockerType::Ignored,
            RemovalBlockerKind::Prune(_) => RemovalBlockerType::Prune,
            RemovalBlockerKind::Excluded => RemovalBlockerType::Excluded,
            RemovalBlockerKind::Unexpected => RemovalBlockerType::Unexpected,
        }
    }

    fn pattern(&self) -> Option<&'a str> {
        match self {
            RemovalBlockerKind::Ignored(pattern) | RemovalBlockerKind::Prune(pattern) => {
                Some(pattern)
            }
            RemovalBlockerKind::Excluded | RemovalBlockerKind::Unexpected => None,
        }
    }
}

impl RemovalBlockerPolicy {
    pub(super) fn new(
        scan_policy: Option<&ScanPolicy>,
        apply_options: ApplyOptions,
    ) -> Result<Self> {
        let Some(scan_policy) = scan_policy else {
            return Ok(Self {
                locations: Vec::new(),
                ignore: Vec::new(),
                prune: Vec::new(),
                prune_ignored: apply_options.prune_ignored,
                excludes: Vec::new(),
            });
        };

        let compile_patterns =
            |patterns: &[String], kind: &str| -> Result<Vec<(String, regex::Regex)>> {
                let mut compiled = Vec::new();
                for pattern in patterns {
                    compiled.push((
                        pattern.clone(),
                        crate::scan::compile_glob(pattern)
                            .wrap_err_with(|| format!("invalid {kind} pattern {pattern}"))?,
                    ));
                }
                Ok(compiled)
            };
        let ignore = compile_patterns(&scan_policy.ignore, "ignore")?;
        let prune = compile_patterns(&scan_policy.prune, "prune")?;

        let locations = crate::scan::location::canonicalize(&scan_policy.locations);
        Ok(Self {
            locations,
            ignore,
            prune,
            prune_ignored: apply_options.prune_ignored,
            excludes: scan_policy.excludes.clone(),
        })
    }

    fn classify<'a>(&'a self, relative_path: &Path) -> RemovalBlockerKind<'a> {
        if self
            .excludes
            .iter()
            .any(|exclude| relative_path.starts_with(exclude))
        {
            return RemovalBlockerKind::Excluded;
        }
        if self.is_excluded(relative_path) {
            return RemovalBlockerKind::Excluded;
        }
        if let Some(pattern) = self.matching_prune_pattern(relative_path) {
            return RemovalBlockerKind::Prune(pattern);
        }
        if let Some(pattern) = self.matching_ignore_pattern(relative_path) {
            return RemovalBlockerKind::Ignored(pattern);
        }
        RemovalBlockerKind::Unexpected
    }

    fn should_prune(&self, kind: &RemovalBlockerKind<'_>) -> bool {
        matches!(kind, RemovalBlockerKind::Prune(_))
            || (matches!(kind, RemovalBlockerKind::Ignored(_)) && self.prune_ignored)
    }

    fn matching_prune_pattern(&self, relative_path: &Path) -> Option<&str> {
        Self::matching_pattern(&self.prune, relative_path)
    }

    fn matching_ignore_pattern(&self, relative_path: &Path) -> Option<&str> {
        Self::matching_pattern(&self.ignore, relative_path)
    }

    fn matching_pattern<'a>(
        patterns: &'a [(String, regex::Regex)],
        relative_path: &Path,
    ) -> Option<&'a str> {
        let filename = relative_path.file_name()?.to_str()?;
        patterns
            .iter()
            .find(|(_, regex)| regex.is_match(filename))
            .map(|(pattern, _)| pattern.as_str())
    }

    fn is_excluded(&self, relative_path: &Path) -> bool {
        if self
            .excludes
            .iter()
            .any(|exclude| relative_path.starts_with(exclude))
        {
            return true;
        }
        let mut best: Option<&Location> = None;
        for location in &self.locations {
            if location_applies(location.path(), relative_path) {
                let location_specificity = path_specificity(location.path());
                let replace = best
                    .map(|best| {
                        let best_specificity = path_specificity(best.path());
                        location_specificity > best_specificity
                    })
                    .unwrap_or(true);
                if replace {
                    best = Some(location);
                }
            }
        }
        best.map(Location::is_exclude).unwrap_or(false)
    }
}

fn location_applies(location: &Path, relative_path: &Path) -> bool {
    location.as_os_str().is_empty()
        || location == Path::new(".")
        || relative_path == location
        || relative_path.starts_with(location)
}

fn path_specificity(path: &Path) -> usize {
    if path.as_os_str().is_empty() || path == Path::new(".") {
        0
    } else {
        path.components().count()
    }
}

fn removal_blocker_error(
    dirname: &Path,
    child: &Path,
    kind: RemovalBlockerKind<'_>,
    prune_ignored: bool,
) -> color_eyre::eyre::Report {
    match kind {
        RemovalBlockerKind::Ignored(pattern) => {
            let action = if prune_ignored {
                "the ignored child appeared after pruning was checked; rerun sync to recheck and prune it"
            } else {
                "ignored content is not deleted by default; remove it manually or rerun with --prune-ignored if it is disposable"
            };
            eyre!(
                "destination directory {} is not empty; ignored child {} matched pattern {:?} and would prevent removal. {}",
                display_path(dirname),
                display_path(child),
                pattern,
                action
            )
        }
        RemovalBlockerKind::Prune(pattern) => eyre!(
            "destination directory {} is not empty; prunable child {} matched pattern {:?} and would prevent removal. Duet will prune this disposable content before removing the synced parent",
            display_path(dirname),
            display_path(child),
            pattern
        ),
        RemovalBlockerKind::Excluded => eyre!(
            "destination directory {} is not empty; excluded child {} would prevent removal. Excluded content is outside the sync selection and is not deleted automatically",
            display_path(dirname),
            display_path(child)
        ),
        RemovalBlockerKind::Unexpected => eyre!(
            "destination directory {} is not empty; unexpected child {} would prevent removal",
            display_path(dirname),
            display_path(child)
        ),
    }
}

pub(super) fn preflight_removed_directories(
    root: &SyncRoot,
    removed_paths: &HashSet<PathBuf>,
    policy: &RemovalBlockerPolicy,
) -> Result<()> {
    for path in removed_paths.iter() {
        let dirname = safe_join(root.path(), path)?;
        if is_directory_without_following(root, &dirname)? {
            preflight_removed_directory_contents(root, &dirname, &removed_paths, policy)?;
        }
    }
    Ok(())
}

fn is_directory_without_following(root: &SyncRoot, path: &Path) -> Result<bool> {
    match root.stat(path) {
        Ok(metadata) => Ok(metadata.is_dir()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error).wrap_err_with(|| {
            format!(
                "unable to inspect directory removal target {}",
                path.display()
            )
        }),
    }
}

pub(super) fn removed_destination_paths(actions: &[Action]) -> HashSet<PathBuf> {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Local(Change::Removed(entry))
            | Action::ResolvedLocal((_, _), Change::Removed(entry)) => Some(entry.path().clone()),
            Action::Local(Change::Modified(old, new))
            | Action::ResolvedLocal((_, _), Change::Modified(old, new))
                if old.is_dir() && !new.is_dir() =>
            {
                Some(old.path().clone())
            }
            _ => None,
        })
        .collect()
}

pub(super) fn removal_blocker_report(
    root: &SyncRoot,
    removed_paths: &HashSet<PathBuf>,
    policy: &RemovalBlockerPolicy,
) -> Result<ApplyPreflightReport> {
    let mut report = ApplyPreflightReport::default();
    for path in removed_paths.iter() {
        let dirname = safe_join(root.path(), path)?;
        if is_directory_without_following(root, &dirname)? {
            collect_removed_directory_blockers(
                root,
                &dirname,
                &removed_paths,
                policy,
                &mut report,
            )?;
        }
    }
    Ok(report)
}

fn collect_removed_directory_blockers(
    root: &SyncRoot,
    dirname: &Path,
    removed_paths: &HashSet<PathBuf>,
    policy: &RemovalBlockerPolicy,
    report: &mut ApplyPreflightReport,
) -> Result<()> {
    for Child { path, is_dir } in root.children(dirname).wrap_err_with(|| {
        format!(
            "unable to preflight directory removal {}",
            dirname.display()
        )
    })? {
        let relative_path = path.strip_prefix(root.path()).wrap_err_with(|| {
            format!(
                "unable to preflight directory removal path {}",
                path.display()
            )
        })?;
        if !removed_paths.contains(relative_path) {
            let kind = policy.classify(relative_path);
            if policy.should_prune(&kind) {
                preflight_prunable_ignored_path(root, &path, is_dir, root.device()?, policy)?;
            }
            report.blockers.push(RemovalBlocker {
                parent: dirname.to_path_buf(),
                child: path.clone(),
                kind: kind.blocker_type(),
                pattern: kind.pattern().map(str::to_string),
                prunable: policy.should_prune(&kind),
            });
            continue;
        }
        if is_dir {
            collect_removed_directory_blockers(root, &path, removed_paths, policy, report)?;
        }
    }
    Ok(())
}

fn preflight_removed_directory_contents(
    root: &SyncRoot,
    dirname: &Path,
    removed_paths: &HashSet<PathBuf>,
    policy: &RemovalBlockerPolicy,
) -> Result<()> {
    for Child { path, is_dir } in root.children(dirname).wrap_err_with(|| {
        format!(
            "unable to preflight directory removal {}",
            dirname.display()
        )
    })? {
        let relative_path = path.strip_prefix(root.path()).wrap_err_with(|| {
            format!(
                "unable to preflight directory removal path {}",
                path.display()
            )
        })?;
        if !removed_paths.contains(relative_path) {
            let kind = policy.classify(relative_path);
            if policy.should_prune(&kind) {
                preflight_prunable_ignored_path(root, &path, is_dir, root.device()?, policy)?;
                continue;
            }
            return Err(removal_blocker_error(
                dirname,
                &path,
                kind,
                policy.prune_ignored,
            ));
        }
        if is_dir {
            preflight_removed_directory_contents(root, &path, removed_paths, policy)?;
        }
    }
    Ok(())
}

pub(super) fn prune_ignored_removal_blockers(
    dirname: &Path,
    removed_paths: &HashSet<PathBuf>,
    policy: &RemovalBlockerPolicy,
    durability: &mut MutationDurabilityLedger,
) -> Result<()> {
    let root = durability.root.clone();
    for Child { path, is_dir } in root.children(dirname).wrap_err_with(|| {
        format!(
            "unable to preflight directory removal {}",
            dirname.display()
        )
    })? {
        let relative_path = path.strip_prefix(root.path()).wrap_err_with(|| {
            format!(
                "unable to preflight directory removal path {}",
                path.display()
            )
        })?;
        if removed_paths.contains(relative_path) {
            if is_dir {
                prune_ignored_removal_blockers(&path, removed_paths, policy, durability)?;
            }
            continue;
        }

        let kind = policy.classify(relative_path);
        if policy.should_prune(&kind) {
            if is_dir {
                remove_ignored_dir_all_same_device(&path, root.device()?, policy, durability)
                    .wrap_err_with(|| {
                        format!("failed to prune ignored directory {}", path.display())
                    })?;
            } else {
                let token = durability.prepare_parent(&path)?;
                durability
                    .unlink_staged(token, 0)
                    .wrap_err_with(|| format!("failed to prune file {}", path.display()))?;
            }
        } else {
            return Err(removal_blocker_error(
                dirname,
                &path,
                kind,
                policy.prune_ignored,
            ));
        }
    }
    Ok(())
}

fn preflight_prunable_ignored_path(
    root: &SyncRoot,
    path: &Path,
    is_dir: bool,
    base_dev: u64,
    policy: &RemovalBlockerPolicy,
) -> Result<()> {
    preflight_prune_unlink_parent(root, path)?;
    if is_dir {
        preflight_prunable_ignored_dir(root, path, base_dev, policy)?;
    }
    Ok(())
}

fn preflight_prune_unlink_parent(root: &SyncRoot, path: &Path) -> Result<()> {
    let parent = path.parent().ok_or_else(|| {
        eyre!(
            "ignored path {} has no parent directory for pruning",
            path.display()
        )
    })?;
    let meta = root.stat(parent).wrap_err_with(|| {
        format!(
            "unable to preflight ignored prune parent {}",
            parent.display()
        )
    })?;
    if !directory_is_writable(&meta, || root.open_directory(parent)) {
        return Err(eyre!(
            "ignored prune parent {} is not writable",
            parent.display()
        ));
    }
    Ok(())
}

fn preflight_prunable_ignored_dir(
    root: &SyncRoot,
    path: &Path,
    base_dev: u64,
    policy: &RemovalBlockerPolicy,
) -> Result<()> {
    let meta = root
        .stat(path)
        .wrap_err_with(|| format!("failed to read ignored directory {}", path.display()))?;
    if meta.dev() != base_dev {
        return Err(eyre!(
            "ignored directory {} is on another filesystem; refusing to prune it",
            path.display()
        ));
    }
    if !directory_is_writable(&meta, || root.open_directory(path)) {
        return Err(eyre!(
            "ignored directory {} is not writable for pruning",
            path.display()
        ));
    }

    for Child {
        path: child,
        is_dir,
    } in root
        .children(path)
        .wrap_err_with(|| format!("unable to preflight ignored directory {}", path.display()))?
    {
        let relative_child = child.strip_prefix(root.path()).wrap_err_with(|| {
            format!(
                "unable to preflight ignored directory path {}",
                child.display()
            )
        })?;
        if policy.is_excluded(relative_child) {
            return Err(removal_blocker_error(
                path,
                &child,
                RemovalBlockerKind::Excluded,
                policy.prune_ignored,
            ));
        }
        if is_dir {
            preflight_prunable_ignored_dir(root, &child, base_dev, policy)?;
        }
    }

    Ok(())
}

pub(super) fn remove_ignored_dir_all_same_device(
    path: &Path,
    base_dev: u64,
    policy: &RemovalBlockerPolicy,
    durability: &mut MutationDurabilityLedger,
) -> Result<()> {
    preflight_prunable_ignored_dir(&durability.root, path, base_dev, policy)?;

    let temp_path = ignored_prune_temp_path(&durability.root, path)?;
    let temp_name = path_component_cstring(
        temp_path
            .file_name()
            .ok_or_else(|| eyre!("ignored prune path has no final component"))?,
        "ignored prune path component",
    )?;
    let token = durability.prepare_parent(path)?;
    let retirement = durability.prepare_retirement(path)?;
    if let Some(journal) = &durability.journal {
        let temp_path = temp_path.strip_prefix(durability.root.path())?;
        journal.write(|journal| journal.record_prune(temp_path, retirement.identity))?;
    }
    durability.before_retirement(path)?;
    retirement.verify_source()?;
    durability
        .rename_staged_same_parent(&token, &temp_name)
        .wrap_err_with(|| {
            format!(
                "failed to move ignored directory {} aside for pruning",
                path.display()
            )
        })?;
    retirement.finish_renamed(&temp_path, durability)?;
    durability.arm(token)?;
    remove_quarantined_ignored_path(&temp_path, base_dev, durability)
}

fn ignored_prune_temp_path(root: &SyncRoot, path: &Path) -> Result<PathBuf> {
    let parent = path.parent().ok_or_else(|| {
        eyre!(
            "ignored path {} has no parent directory for pruning",
            path.display()
        )
    })?;
    // Names that contain the original one could become too long.
    for _ in 0..100 {
        let temp_path = parent.join(format!(
            "{PRUNE_PREFIX}{}-{:016x}",
            std::process::id(),
            temp_nonce()
        ));
        match root.stat(&temp_path) {
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(temp_path),
            Err(error) => {
                return Err(error).wrap_err_with(|| {
                    format!("failed to check ignored prune path {}", temp_path.display())
                });
            }
        }
    }

    Err(eyre!(
        "failed to choose temporary prune path for {}",
        path.display()
    ))
}

pub(crate) fn remove_quarantined_ignored_path(
    path: &Path,
    base_dev: u64,
    durability: &mut MutationDurabilityLedger,
) -> Result<()> {
    let meta = durability
        .root
        .stat(path)
        .wrap_err_with(|| format!("failed to read ignored path {}", path.display()))?;
    if !meta.is_dir() {
        let token = durability.prepare_parent(path)?;
        return durability
            .unlink_staged(token, 0)
            .wrap_err_with(|| format!("failed to prune ignored file {}", path.display()));
    }
    if meta.dev() != base_dev {
        return Err(eyre!(
            "ignored directory {} is on another filesystem; refusing to prune it",
            path.display()
        ));
    }

    for child in durability
        .root
        .children(path)
        .wrap_err_with(|| format!("failed to read ignored directory {}", path.display()))?
    {
        remove_quarantined_ignored_path(&child.path, base_dev, durability)?;
    }

    let token = durability.prepare_parent(path)?;
    let retirement = durability.prepare_retirement(path)?;
    durability.before_retirement(path)?;
    retirement.verify_source()?;
    durability.after_retirement_verify(path)?;
    durability
        .unlink_staged_unarmed(&token, libc::AT_REMOVEDIR)
        .wrap_err_with(|| format!("failed to prune ignored directory {}", path.display()))?;
    retirement.finish_removed(durability)?;
    durability.arm(token)
}

#[cfg(test)]
mod tests;
