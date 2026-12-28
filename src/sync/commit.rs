//! Validating a staged wave, and committing it.

use color_eyre::eyre::{eyre, Result, WrapErr};
use serde::{Deserialize, Serialize};
use std::io;
#[cfg(test)]
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
#[cfg(test)]
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use crate::actions::Action;
use crate::journal::Phase;
use crate::limits;
use crate::scan::{Change, DirEntryWithMeta as Entry};

use super::apply::DetailApplier;
use super::change::{applied_change, is_directory_to_file, is_file_metadata_change};
use super::durability::MutationDurabilityLedger;
use super::metadata::{refuse_new_hard_link, set_final_metadata};
use super::output::{PreparedOutput, MAX_OUTPUT_SYNC_WORKERS};
use super::plan::{is_below_any, CommitPlan};
use super::preflight::preflight_commit_plan;
use super::validate::safe_join;
use super::verify::{verify_target, FileFingerprint};

const ENV_VALIDATION_WORKERS: &str = "DUET_SYNC_VALIDATION_WORKERS";
const MAX_VALIDATION_WORKERS: usize = 16;

/// The staged file, and what it takes to find it again.
const DESCRIPTORS_PER_VALIDATION: usize = 2;

pub struct PreparedApply {
    pub(super) inner: DetailApplier,
    pub(super) plan: CommitPlan,
    pub(super) validation_generation: u64,
    pub(super) validation_receipt: Option<CommitValidationReceipt>,
    #[cfg(test)]
    pub(super) validation_hash_count: Arc<AtomicUsize>,
    #[cfg(test)]
    pub(super) after_receipt_check_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(super) durability_sync_hook: Option<Arc<dyn Fn(&Path) -> Result<()> + Send + Sync>>,
    #[cfg(test)]
    pub(super) durability_marker_sync_hook: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(super) after_namespace_mutation_hook:
        Option<Arc<dyn Fn(&Path) -> Result<()> + Send + Sync>>,
}

pub(super) struct CommitValidationReceipt {
    generation: u64,
    attempt_id: String,
    output_slots: usize,
    fingerprints: ValidatedFiles,
}

/// The files that validation has hashed, by action.
struct ValidatedFiles {
    outputs: Vec<Option<FileFingerprint>>,
    /// The files that the actions replace, remove, or change. Those whose fingerprint
    /// could miss a write are left out.
    targets: Vec<Option<FileFingerprint>>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedCommitProfile {
    pub(crate) revalidation_us: u64,
    pub(crate) committing_marker_transition_us: u64,
    pub(crate) forward_apply_publication_us: u64,
    pub(crate) reverse_directory_pass_us: u64,
    pub(crate) manifest_finalization_us: u64,
    pub(crate) durability_staging_cleanup_us: u64,
    pub(crate) committed_marker_transition_us: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedMarkerLifecycleProfile {
    pub(crate) preparing_to_prepared_us: u64,
    pub(crate) committed_to_state_save_us: u64,
    pub(crate) state_save_to_finished_us: u64,
    pub(crate) marker_unlink_us: u64,
    pub(crate) marker_parent_sync_us: u64,
}

pub(crate) fn duration_us(duration: Duration) -> u64 {
    duration.as_micros().min(u64::MAX as u128) as u64
}

#[cfg(debug_assertions)]
pub(super) fn test_pause_for_marker_observation(variable: &str) {
    let Some(ms) = std::env::var(variable)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
    else {
        return;
    };
    // Integration tests still synchronize on the durable phase marker and use
    // the interrupt-aware orchestrator pause. This short hold only keeps the
    // remote phase observable until its prepare/commit RPC can return.
    thread::sleep(Duration::from_millis(ms.min(1_000)));
}

#[cfg(not(debug_assertions))]
pub(super) fn test_pause_for_marker_observation(_variable: &str) {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreparedApplyReport {
    pub action_count: usize,
    pub prepared_file_count: usize,
    pub prepared_file_bytes: u64,
}

fn merge_staged_manifest(
    all_old: Vec<Entry>,
    actions: Vec<Action>,
    mut local_results: Vec<Option<Entry>>,
) -> Result<Vec<Entry>> {
    if local_results.len() != actions.len() {
        return Err(eyre!(
            "local result slot count mismatch: expected {}, got {}",
            actions.len(),
            local_results.len()
        ));
    }
    let mut merged = Vec::with_capacity(all_old.len().saturating_add(actions.len()));
    let mut old = all_old.into_iter().peekable();
    for (action_index, action) in actions.into_iter().enumerate() {
        while old.peek().is_some_and(|entry| entry.path() < action.path()) {
            if let Some(entry) = old.next() {
                merged.push(entry);
            }
        }
        let matched_old = if old
            .peek()
            .is_some_and(|entry| entry.path() == action.path())
        {
            old.next()
        } else {
            None
        };
        let local_result = local_results[action_index].take();
        let expects_local_result = matches!(
            &action,
            Action::Local(Change::Added(_) | Change::Modified(_, _))
                | Action::ResolvedLocal((_, _), Change::Added(_) | Change::Modified(_, _))
        );
        if !expects_local_result {
            if let Some(entry) = local_result.as_ref() {
                return Err(eyre!(
                    "unexpected local mutation result for action {} at {}",
                    action_index,
                    entry.path().display()
                ));
            }
        }

        match action {
            Action::Local(Change::Removed(_))
            | Action::ResolvedLocal((_, _), Change::Removed(_)) => {}
            Action::Local(Change::Added(_) | Change::Modified(_, _))
            | Action::ResolvedLocal((_, _), Change::Added(_) | Change::Modified(_, _)) => {
                merged.push(local_result.ok_or_else(|| {
                    eyre!("missing local mutation result for action {}", action_index)
                })?);
            }
            Action::Remote(change)
            | Action::ResolvedRemote((_, _), change)
            | Action::Identical(change, _) => match change {
                Change::Removed(_) => {}
                Change::Added(entry) | Change::Modified(_, entry) => merged.push(entry),
            },
            Action::Conflict(_, _) => {
                if let Some(entry) = matched_old {
                    merged.push(entry);
                }
            }
        }
    }
    merged.extend(old);
    Ok(merged)
}

pub(super) trait PreparedOutputValidator: Sync {
    fn validate(&self, action_index: usize, output: &PreparedOutput) -> Result<FileFingerprint>;
}

struct FilePreparedOutputValidator {
    #[cfg(test)]
    hash_count: Arc<AtomicUsize>,
}

impl PreparedOutputValidator for FilePreparedOutputValidator {
    fn validate(&self, _action_index: usize, output: &PreparedOutput) -> Result<FileFingerprint> {
        #[cfg(test)]
        self.hash_count.fetch_add(1, AtomicOrdering::SeqCst);
        output.output.verify_prepared_contents(&output.final_entry)
    }
}

/// Makes final metadata durable for many outputs at once, because publication syncs
/// them one by one. That later sync then has nothing left to write.
pub(super) struct FinalMetadataSyncer;

impl PreparedOutputValidator for FinalMetadataSyncer {
    fn validate(&self, _action_index: usize, output: &PreparedOutput) -> Result<FileFingerprint> {
        let entry = &output.final_entry;
        let (file, mut metadata) = output.output.reopen_prepared(entry)?;
        // Publication has to be able to open the output for reading once more.
        if entry.mode() & 0o400 != 0 {
            metadata = set_final_metadata(&file, &output.output.temp_path, entry)?;
            file.sync_all().wrap_err_with(|| {
                format!(
                    "failed to sync temporary file {}",
                    output.output.temp_path.display()
                )
            })?;
        }
        Ok(FileFingerprint::from_metadata(&metadata))
    }
}

fn validation_worker_limit() -> usize {
    let available = thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    validation_worker_limit_from(
        std::env::var(ENV_VALIDATION_WORKERS).ok().as_deref(),
        available,
        validation_fd_limit(),
    )
}

fn validation_worker_limit_from(
    configured: Option<&str>,
    available: usize,
    fd_limit: usize,
) -> usize {
    let available = available.max(1);
    let requested = match configured {
        Some(value) => match value.parse::<usize>() {
            Ok(value) if value > 0 => value,
            _ => {
                log::warn!(
                    "ignoring invalid {ENV_VALIDATION_WORKERS}={value:?}; using {available}"
                );
                available
            }
        },
        None => available,
    };
    requested
        .min(available)
        .min(MAX_VALIDATION_WORKERS)
        .min(fd_limit.max(1))
        .max(1)
}

/// Every worker keeps the output it syncs open.
fn final_metadata_worker_limit(sync_workers: usize, fd_limit: usize) -> usize {
    sync_workers.min(fd_limit).max(1)
}

fn validation_fd_limit() -> usize {
    limits::workers(MAX_OUTPUT_SYNC_WORKERS, DESCRIPTORS_PER_VALIDATION)
}

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_string()
    } else if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

pub(super) fn validate_prepared_outputs(
    outputs: &[Option<PreparedOutput>],
    workers: usize,
    validator: &dyn PreparedOutputValidator,
) -> Result<Vec<Option<FileFingerprint>>> {
    validate_prepared_outputs_with_spawn_failure(outputs, workers, validator, None)
}

fn validate_prepared_outputs_with_spawn_failure(
    outputs: &[Option<PreparedOutput>],
    workers: usize,
    validator: &dyn PreparedOutputValidator,
    injected_spawn_failure: Option<io::ErrorKind>,
) -> Result<Vec<Option<FileFingerprint>>> {
    let prepared = outputs
        .iter()
        .enumerate()
        .filter_map(|(index, output)| output.as_ref().map(|output| (index, output)))
        .collect::<Vec<_>>();
    if prepared.is_empty() {
        return Ok(vec![None; outputs.len()]);
    }

    let next = AtomicUsize::new(0);
    let worker_count = workers.max(1).min(prepared.len());
    let mut results = thread::scope(|scope| -> Result<Vec<_>> {
        let mut handles = Vec::with_capacity(worker_count);
        for _ in 0..worker_count {
            if let Some(kind) = injected_spawn_failure {
                return Err(io::Error::from(kind))
                    .wrap_err("unable to create prepared output validation worker");
            }
            let handle = thread::Builder::new()
                .name("duet-staged-validation".to_string())
                .spawn_scoped(scope, || {
                    let mut worker_results = Vec::new();
                    loop {
                        let position = next.fetch_add(1, AtomicOrdering::Relaxed);
                        let Some(&(action_index, output)) = prepared.get(position) else {
                            break;
                        };
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            validator.validate(action_index, output)
                        }))
                        .unwrap_or_else(|payload| {
                            Err(eyre!(
                                "prepared output validation worker panicked for action {}: {}",
                                action_index,
                                panic_message(payload)
                            ))
                        });
                        worker_results.push((action_index, result));
                    }
                    worker_results
                })
                .wrap_err("unable to create prepared output validation worker")?;
            handles.push(handle);
        }
        Ok(handles
            .into_iter()
            .flat_map(|handle| {
                handle.join().unwrap_or_else(|payload| {
                    vec![(
                        usize::MAX,
                        Err(eyre!(
                            "prepared output validation worker panicked: {}",
                            panic_message(payload)
                        )),
                    )]
                })
            })
            .collect::<Vec<_>>())
    })?;
    results.sort_by_key(|(action_index, _)| *action_index);
    let mut fingerprints = vec![None; outputs.len()];
    for (action_index, result) in results {
        fingerprints[action_index] = Some(result?);
    }
    Ok(fingerprints)
}

impl PreparedApply {
    pub fn report(&self) -> PreparedApplyReport {
        let mut prepared_file_count = 0;
        let mut prepared_file_bytes = 0u64;
        for output in self.inner.prepared_outputs.iter().flatten() {
            prepared_file_count += 1;
            prepared_file_bytes = prepared_file_bytes.saturating_add(output.final_entry.size());
        }
        PreparedApplyReport {
            action_count: self.inner.actions.len(),
            prepared_file_count,
            prepared_file_bytes,
        }
    }

    pub(crate) fn validate_commit(&mut self) -> Result<()> {
        self.validation_receipt = None;
        self.validation_generation = self
            .validation_generation
            .checked_add(1)
            .ok_or_else(|| eyre!("staged validation generation exhausted"))?;
        let fingerprints = self.validate_commit_full()?;
        self.validation_receipt = Some(CommitValidationReceipt {
            generation: self.validation_generation,
            attempt_id: self.inner.attempt_id.clone(),
            output_slots: self.inner.prepared_outputs.len(),
            fingerprints,
        });
        Ok(())
    }

    fn validate_commit_full(&self) -> Result<ValidatedFiles> {
        preflight_commit_plan(&self.inner.root, &self.plan, self.inner.apply_options)?;
        let outputs = validate_prepared_outputs(
            &self.inner.prepared_outputs,
            validation_worker_limit(),
            &FilePreparedOutputValidator {
                #[cfg(test)]
                hash_count: Arc::clone(&self.validation_hash_count),
            },
        )?;
        let targets = self.validate_commit_targets_and_capacity(&[])?;
        Ok(ValidatedFiles { outputs, targets })
    }

    /// Check what the actions are about to change. Targets that still have the fingerprint
    /// in `validated` are not hashed again.
    fn validate_commit_targets_and_capacity(
        &self,
        validated: &[Option<FileFingerprint>],
    ) -> Result<Vec<Option<FileFingerprint>>> {
        self.inner.root.verify_in_place()?;
        let mut targets = vec![None; self.inner.actions.len()];
        for (index, target) in targets.iter_mut().enumerate() {
            let action = &self.inner.actions[index];
            let output = &self.inner.prepared_outputs[index];
            let Some(change) = applied_change(action) else {
                continue;
            };
            let path = safe_join(self.inner.root.path(), change.path())?;
            if is_file_metadata_change(change) && output.is_none() {
                refuse_new_hard_link(&self.inner.root, &path)?;
            }
            match change {
                // Nothing can exist below a file. Looking below a symlink would
                // leave the sync root. The replaced object itself is verified.
                Change::Added(entry)
                    if is_below_any(entry.path(), &self.plan.replaced_destination_paths) => {}
                Change::Added(_) => match self.inner.root.stat(&path) {
                    Ok(_) => {
                        return Err(eyre!(
                            "destination {} appeared after staged preparation",
                            path.display()
                        ));
                    }
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error).wrap_err_with(|| {
                            format!("unable to validate destination {}", path.display())
                        });
                    }
                },
                Change::Removed(old) | Change::Modified(old, _) => {
                    *target = verify_target(
                        &self.inner.root,
                        &path,
                        old,
                        "staged commit target",
                        validated.get(index).copied().flatten(),
                    )?;
                }
            }
        }
        self.inner
            .staging_space_monitor
            .recheck(self.inner.root.path())?;
        Ok(targets)
    }

    fn receipt_is_structurally_valid(&self, receipt: &CommitValidationReceipt) -> bool {
        receipt.generation == self.validation_generation
            && receipt.attempt_id == self.inner.attempt_id
            && receipt.output_slots == self.inner.prepared_outputs.len()
            && receipt.fingerprints.outputs.len() == self.inner.prepared_outputs.len()
            && self
                .inner
                .prepared_outputs
                .iter()
                .zip(&receipt.fingerprints.outputs)
                .all(|(output, fingerprint)| output.is_some() == fingerprint.is_some())
    }

    fn validate_commit_from_receipt(
        &self,
        receipt: &CommitValidationReceipt,
    ) -> Result<Vec<Option<FileFingerprint>>> {
        for (output, fingerprint) in self
            .inner
            .prepared_outputs
            .iter()
            .zip(&receipt.fingerprints.outputs)
        {
            if let (Some(output), Some(fingerprint)) = (output, fingerprint) {
                output
                    .output
                    .verify_prepared_fingerprint(&output.final_entry, *fingerprint)?;
            }
        }
        #[cfg(test)]
        if let Some(hook) = &self.after_receipt_check_hook {
            hook();
        }
        preflight_commit_plan(&self.inner.root, &self.plan, self.inner.apply_options)?;
        self.validate_commit_targets_and_capacity(&receipt.fingerprints.targets)
    }

    pub(crate) fn commit(mut self) -> Result<(Vec<Entry>, StagedCommitProfile)> {
        let receipt = self.validation_receipt.take();
        let mut profile = StagedCommitProfile::default();
        let started = Instant::now();
        self.inner.validated_targets = match receipt {
            Some(receipt) if self.receipt_is_structurally_valid(&receipt) => {
                self.validate_commit_from_receipt(&receipt)?
            }
            _ => self.validate_commit_full()?.targets,
        };
        profile.revalidation_us = duration_us(started.elapsed());

        let started = Instant::now();
        validate_prepared_outputs(
            &self.inner.prepared_outputs,
            final_metadata_worker_limit(
                self.inner.output_batch.config.workers,
                validation_fd_limit(),
            ),
            &FinalMetadataSyncer,
        )?;
        let final_metadata_us = duration_us(started.elapsed());

        let started = Instant::now();
        self.inner
            .journal
            .write(|journal| journal.advance(Phase::Prepared))?;
        profile.committing_marker_transition_us = duration_us(started.elapsed());
        let mut durability = MutationDurabilityLedger::with_journal(
            self.inner.root.clone(),
            self.inner.journal.clone(),
            &self.inner.actions,
        );
        #[cfg(test)]
        {
            durability.sync_hook = self.durability_sync_hook.clone();
            durability.after_namespace_mutation_hook = self.after_namespace_mutation_hook.clone();
        }

        let started = Instant::now();
        self.inner.action_index = 0;
        for action_index in 0..self.inner.actions.len() {
            if applied_change(&self.inner.actions[action_index]).is_some_and(is_directory_to_file) {
                // The directory still has contents. The second pass replaces it.
            } else if self.inner.prepared_outputs[action_index].is_some() {
                self.inner
                    .publish_prepared_output(action_index, &mut durability)?;
            } else {
                self.inner
                    .apply_action_without_detail(action_index, &mut durability)?;
            }
            self.inner.action_index = action_index + 1;
        }
        durability.release_writable()?;
        profile.forward_apply_publication_us =
            final_metadata_us.saturating_add(duration_us(started.elapsed()));

        let started = Instant::now();
        self.inner
            .apply_directory_second_pass(&self.plan, &mut durability)?;
        profile.reverse_directory_pass_us = duration_us(started.elapsed());

        let started = Instant::now();
        let entries = merge_staged_manifest(
            std::mem::take(&mut self.inner.all_old),
            std::mem::take(&mut self.inner.actions),
            std::mem::take(&mut self.inner.local_results),
        )?;
        profile.manifest_finalization_us = duration_us(started.elapsed());

        let started = Instant::now();
        if let Some(staging) = self.inner.staging.take() {
            durability.release_writable()?;
            staging.finish_staged(&mut durability)?;
        }
        durability.sync_remaining()?;
        #[cfg(test)]
        if let Some(hook) = &self.durability_marker_sync_hook {
            hook();
        }
        self.inner.journal.write(|journal| journal.sync())?;
        profile.durability_staging_cleanup_us = duration_us(started.elapsed());

        let started = Instant::now();
        self.inner
            .journal
            .write(|journal| journal.advance(Phase::Committing))?;
        test_pause_for_marker_observation("DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS");
        profile.committed_marker_transition_us = duration_us(started.elapsed());
        Ok((entries, profile))
    }
}

#[cfg(test)]
mod tests;
