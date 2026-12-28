//! Staging the changes of one wave, and applying each of them.

use color_eyre::eyre::{eyre, Result, WrapErr};
use std::collections::HashSet;
use std::fs;
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;
#[cfg(test)]
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::actions::Action;
use crate::journal::{AttemptJournal, Phase};
use crate::root::SyncRoot;
use crate::scan::{Change, ContentDigest, DirEntryWithMeta as Entry};

use super::capacity::{StagingSpaceMonitor, StagingSpaceMonitorState};
use super::change::{
    action_output_entry, applied_change, apply_detail_kind, detail_filename, is_directory_to_file,
    is_file_metadata_change, replacement_old_entry, ApplyDetailKind,
};
use super::commit::{
    duration_us, test_pause_for_marker_observation, PreparedApply, StagedMarkerLifecycleProfile,
};
use super::directory::output_parent;
use super::durability::{
    create_private_directory_staged, ensure_parent_directory_staged, MutationDurabilityLedger,
};
use super::metadata::{
    can_update_symlink_in_place, copy_unshared_output, is_hard_linked_file, update_meta_staged,
};
use super::output::{FilePublicationBatch, OutputPublication, PreparedOutput, TempOutput};
use super::plan::{is_below_any, replaced_destination_paths, CommitPlan, StagingPolicy};
use super::removal::{prune_ignored_removal_blockers, ApplyOptions, ScanPolicy};
use super::staging::StagingArea;
use super::stream::{DetailFrame, DetailPayload, FileByteChunk};
use super::validate::{
    required_digest, safe_join, validate_actions, validate_entries, validate_staged_structure,
};
use super::verify::{
    copy_and_hash, hash_file_range, verify_current_matches_entry, verify_open_file_matches_entry,
    verify_target, FileFingerprint,
};

enum ApplyState {
    File {
        action_index: usize,
        output: TempOutput,
        verifier: StreamedOutputVerifier,
    },
    Diff {
        action_index: usize,
        source: fs::File,
        output: TempOutput,
        verifier: StreamedOutputVerifier,
        output_position: u64,
        clone_backed: bool,
    },
}

pub(super) struct StreamedOutputVerifier {
    bytes: u64,
    digest: blake2_rfc::blake2b::Blake2b,
}

impl StreamedOutputVerifier {
    pub(super) fn new() -> Self {
        Self {
            bytes: 0,
            digest: blake2_rfc::blake2b::Blake2b::new(32),
        }
    }

    pub(super) fn update(&mut self, bytes: &[u8]) {
        self.bytes = self.bytes.saturating_add(bytes.len() as u64);
        self.digest.update(bytes);
    }

    pub(super) fn verify(self, entry: &Entry) -> Result<()> {
        if self.bytes != entry.size() {
            return Err(eyre!(
                "file output {} size mismatch: expected {}, got {}",
                entry.path().display(),
                entry.size(),
                self.bytes
            ));
        }
        let expected = required_digest(entry)?;
        let mut bytes = [0; 32];
        bytes.copy_from_slice(self.digest.finalize().as_bytes());
        let actual = ContentDigest(bytes);
        if actual != expected {
            return Err(eyre!(
                "file output {} strong digest mismatch: expected {}, got {}",
                entry.path().display(),
                expected,
                actual
            ));
        }
        Ok(())
    }
}

pub struct DetailApplier {
    pub(super) root: SyncRoot,
    pub(super) actions: Vec<Action>,
    pub(super) all_old: Vec<Entry>,
    pub(super) attempt_id: String,
    pub(super) journal: AttemptJournal,
    scan_policy: Option<ScanPolicy>,
    pub(super) apply_options: ApplyOptions,
    pub(super) action_index: usize,
    pub(super) local_results: Vec<Option<Entry>>,
    state: Option<ApplyState>,
    pub(super) output_batch: FilePublicationBatch,
    pub(super) prepared_outputs: Vec<Option<PreparedOutput>>,
    // Drop pending outputs before removing their shared staging directory.
    pub(super) staging: Option<StagingArea>,
    pub(super) staging_space_monitor: StagingSpaceMonitor,
    /// The hard-linked files that the staging waves have space for.
    planned_hard_links: HashSet<PathBuf>,
    failed: Option<String>,
    replaced_destination_paths: HashSet<PathBuf>,
    /// The targets that do not need another hash unless they change.
    pub(super) validated_targets: Vec<Option<FileFingerprint>>,
}

/// Integration tests set this to `local:<n>` or `remote:<n>`, so that the process of that
/// side dies after its nth change, without any chance to clean up.
#[cfg(debug_assertions)]
fn test_crash_after_change(changes: u64) {
    let side = if std::env::args().any(|argument| argument == "--server") {
        "remote"
    } else {
        "local"
    };
    if std::env::var("DUET_TEST_CRASH_AFTER_CHANGES")
        .map_or(false, |crash| crash == format!("{side}:{changes}"))
    {
        unsafe { libc::_exit(99) };
    }
}

#[cfg(not(debug_assertions))]
fn test_crash_after_change(_changes: u64) {}

impl DetailApplier {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        root: SyncRoot,
        actions: Vec<Action>,
        all_old: Vec<Entry>,
        attempt_state: PathBuf,
        attempt_id: String,
        scan_policy: Option<ScanPolicy>,
        apply_options: ApplyOptions,
        staging_policy: StagingPolicy,
        planned_hard_links: HashSet<PathBuf>,
    ) -> Self {
        let mut prepared_outputs = Vec::with_capacity(actions.len());
        prepared_outputs.resize_with(actions.len(), || None);
        let mut local_results = Vec::with_capacity(actions.len());
        local_results.resize_with(actions.len(), || None);
        DetailApplier {
            replaced_destination_paths: replaced_destination_paths(&actions),
            staging_space_monitor: StagingSpaceMonitor {
                root: root.clone(),
                policy: staging_policy,
                state: Arc::new(Mutex::new(StagingSpaceMonitorState::default())),
            },
            root,
            actions,
            all_old,
            journal: AttemptJournal::new(attempt_state, attempt_id.clone()),
            attempt_id,
            scan_policy,
            apply_options,
            action_index: 0,
            local_results,
            state: None,
            staging: None,
            planned_hard_links,
            output_batch: FilePublicationBatch::new(),
            prepared_outputs,
            failed: None,
            validated_targets: Vec::new(),
        }
    }

    pub fn apply_frame(&mut self, frame: DetailFrame) -> Result<()> {
        if let Some(failed) = &self.failed {
            return Err(eyre!("detail apply stream already failed: {}", failed));
        }
        let result = self.apply_frame_inner(frame);
        if let Err(error) = &result {
            self.failed = Some(format!("{:#}", error));
        }
        result
    }

    fn apply_frame_inner(&mut self, frame: DetailFrame) -> Result<()> {
        let frame_index = frame.action_index as usize;
        if frame_index >= self.actions.len() {
            return Err(eyre!(
                "detail frame references missing action {}",
                frame_index
            ));
        }

        let staging_space_monitor = self.staging_space_monitor.clone();
        match &mut self.state {
            Some(ApplyState::File {
                action_index,
                output,
                verifier,
            }) => {
                if *action_index != frame_index {
                    return Err(eyre!(
                        "detail frame for action {} arrived while applying action {}",
                        frame_index,
                        action_index
                    ));
                }
                match frame.payload {
                    DetailPayload::FileBytes(bytes) => {
                        staging_space_monitor.check(&output.final_path, bytes.len() as u64)?;
                        output
                            .file
                            .as_mut()
                            .ok_or_else(|| eyre!("temporary output is closed"))?
                            .write_all(&bytes)?;
                        verifier.update(&bytes);
                    }
                    DetailPayload::FileEnd => self.finish_file_detail()?,
                    _ => return Err(eyre!("unexpected file detail frame")),
                }
                return Ok(());
            }
            Some(ApplyState::Diff {
                action_index,
                source,
                output,
                verifier,
                output_position,
                clone_backed,
            }) => {
                if *action_index != frame_index {
                    return Err(eyre!(
                        "detail frame for action {} arrived while applying action {}",
                        frame_index,
                        action_index
                    ));
                }
                match frame.payload {
                    DetailPayload::DiffCopy { offset, len } => {
                        if !(*clone_backed && offset == *output_position) {
                            staging_space_monitor.check(&output.final_path, len)?;
                        }
                        let output_file = output
                            .file
                            .as_mut()
                            .ok_or_else(|| eyre!("temporary output is closed"))?;
                        apply_diff_copy(
                            source,
                            output_file,
                            verifier,
                            output_position,
                            *clone_backed,
                            offset,
                            len,
                        )?;
                    }
                    DetailPayload::DiffBytes(bytes) => {
                        staging_space_monitor.check(&output.final_path, bytes.len() as u64)?;
                        let output_file = output
                            .file
                            .as_mut()
                            .ok_or_else(|| eyre!("temporary output is closed"))?;
                        apply_diff_bytes(output_file, verifier, output_position, &bytes)?;
                    }
                    DetailPayload::DiffEnd => {
                        output
                            .file
                            .as_ref()
                            .ok_or_else(|| eyre!("temporary output is closed"))?
                            .set_len(*output_position)?;
                        self.finish_file_detail()?;
                    }
                    _ => return Err(eyre!("unexpected diff detail frame")),
                }
                return Ok(());
            }
            None => {}
        }

        if frame_index < self.action_index {
            return Err(eyre!(
                "detail frame for action {} arrived after action {} was already processed",
                frame_index,
                self.action_index.saturating_sub(1)
            ));
        }

        self.advance_to_action(frame_index)?;
        let expected_detail = apply_detail_kind(&self.actions[frame_index]);
        match frame.payload {
            DetailPayload::FileBegin if expected_detail == Some(ApplyDetailKind::File) => {
                self.begin_file_detail(frame_index)
            }
            DetailPayload::DiffBegin if expected_detail == Some(ApplyDetailKind::Diff) => {
                self.begin_diff_detail(frame_index)
            }
            DetailPayload::FileBegin | DetailPayload::DiffBegin => {
                Err(eyre!("unexpected detail kind for action {}", frame_index))
            }
            _ => Err(eyre!(
                "detail stream for action {} did not begin with a begin frame",
                frame_index
            )),
        }
    }

    pub fn apply_file_byte_chunk(&mut self, chunk: FileByteChunk) -> Result<()> {
        self.apply_frame(DetailFrame {
            action_index: chunk.action_index,
            payload: DetailPayload::FileBytes(chunk.into_bytes()),
        })
    }

    pub(crate) fn finish_preparation(
        mut self,
    ) -> Result<(PreparedApply, StagedMarkerLifecycleProfile)> {
        if let Some(failed) = &self.failed {
            return Err(eyre!("detail apply stream already failed: {}", failed));
        }
        if self.state.is_some() {
            return Err(eyre!("detail stream ended with an unfinished file"));
        }
        self.advance_to_action(self.actions.len())?;
        self.seal_outputs()?;
        if let Some(staging) = &self.staging {
            staging.seal()?;
        }
        self.staging_space_monitor.recheck(self.root.path())?;
        validate_actions(&self.actions)?;
        validate_entries("old manifest", &self.all_old)?;
        validate_staged_structure(&self.actions, &self.all_old)?;
        let plan = CommitPlan::new(
            self.root.path(),
            &self.actions,
            self.scan_policy.as_ref(),
            self.apply_options,
        )?;
        let mut marker_profile = StagedMarkerLifecycleProfile::default();
        let started = Instant::now();
        self.journal
            .write(|journal| journal.advance(Phase::Preparing))?;
        marker_profile.preparing_to_prepared_us = duration_us(started.elapsed());
        test_pause_for_marker_observation("DUET_TEST_PAUSE_AFTER_STAGED_PREPARE_MS");
        Ok((
            PreparedApply {
                inner: self,
                plan,
                validation_generation: 0,
                validation_receipt: None,
                #[cfg(test)]
                validation_hash_count: Arc::new(AtomicUsize::new(0)),
                #[cfg(test)]
                after_receipt_check_hook: None,
                #[cfg(test)]
                durability_sync_hook: None,
                #[cfg(test)]
                durability_marker_sync_hook: None,
                #[cfg(test)]
                after_namespace_mutation_hook: None,
            },
            marker_profile,
        ))
    }

    fn advance_to_action(&mut self, target_index: usize) -> Result<()> {
        while self.action_index < target_index {
            if apply_detail_kind(&self.actions[self.action_index]).is_some() {
                return Err(eyre!(
                    "missing detail frames for action {}",
                    self.action_index
                ));
            }
            self.prepare_unshared_metadata_output(self.action_index)?;
            self.action_index += 1;
        }
        Ok(())
    }

    /// Changing the metadata of a hard-linked file in place would also change its
    /// other names, which may be excluded from this sync or have changes of their
    /// own. Stage a private copy to replace just the one name instead.
    fn prepare_unshared_metadata_output(&mut self, action_index: usize) -> Result<()> {
        let (old, new) = match applied_change(&self.actions[action_index]) {
            Some(change @ Change::Modified(old, new)) if is_file_metadata_change(change) => {
                (old.clone(), new.clone())
            }
            _ => return Ok(()),
        };
        let filename = safe_join(self.root.path(), new.path())?;
        if !is_hard_linked_file(&self.root, &filename)? {
            return Ok(());
        }
        if !self.planned_hard_links.contains(new.path()) {
            return Err(eyre!(
                "{} gained another hard link after staging space was planned; rerun the sync",
                filename.display()
            ));
        }
        self.flush_before_output(new.size())?;
        let mut source = self
            .root
            .open_file(&filename)
            .wrap_err_with(|| format!("failed to open hard-linked file {}", filename.display()))?;
        let (mut output, clone_backed) =
            self.new_diff_output(filename.clone(), &source, new.size())?;
        let monitor = &self.staging_space_monitor;
        copy_unshared_output(&mut source, &mut output, clone_backed, &new, |bytes| {
            monitor.check(&filename, bytes)
        })?;
        let prepared = output.prepare(&new, OutputPublication::Replace { expected: old })?;
        if self.output_batch.push(action_index, prepared) {
            self.seal_outputs()?;
        }
        Ok(())
    }

    fn validated_target(&self, action_index: usize) -> Option<FileFingerprint> {
        self.validated_targets.get(action_index).copied().flatten()
    }

    pub(super) fn apply_action_without_detail(
        &mut self,
        action_index: usize,
        durability: &mut MutationDurabilityLedger,
    ) -> Result<()> {
        let validated = self.validated_target(action_index);
        match &self.actions[action_index] {
            Action::Local(change) | Action::ResolvedLocal((_, _), change) => match change {
                Change::Removed(e) => {
                    let filename = safe_join(self.root.path(), e.path())?;
                    if !e.is_dir() {
                        verify_target(&self.root, &filename, e, "remove target", validated)?;
                        let token = durability.prepare_parent(&filename)?;
                        durability.unlink_staged(token, 0)?;
                    }
                }
                Change::Added(e) => {
                    let filename = safe_join(self.root.path(), e.path())?;
                    ensure_parent_directory_staged(&filename, durability)?;
                    if let Some(p) = e.target() {
                        let token = durability.prepare_parent(&filename)?;
                        durability.symlink_staged(token, p)?;
                        let result = update_meta_staged(&filename, e, durability)?;
                        assign_local_result(
                            &self.actions,
                            &mut self.local_results,
                            action_index,
                            result,
                        )?;
                    } else if e.is_dir() {
                        create_private_directory_staged(&filename, durability)?;
                    } else {
                        return Err(eyre!("missing file detail for {}", e.path().display()));
                    }
                }
                Change::Modified(e1, e2) => {
                    let filename = safe_join(self.root.path(), e2.path())?;
                    if e1.is_file() {
                        if e2.is_file() {
                            if !e1.same_contents(e2) {
                                return Err(eyre!(
                                    "missing diff detail for {}",
                                    e2.path().display()
                                ));
                            } else {
                                verify_target(
                                    &self.root,
                                    &filename,
                                    e1,
                                    "metadata target",
                                    validated,
                                )?;
                            }
                            let result = update_meta_staged(&filename, e2, durability)?;
                            assign_local_result(
                                &self.actions,
                                &mut self.local_results,
                                action_index,
                                result,
                            )?;
                        } else {
                            verify_target(&self.root, &filename, e1, "replace target", validated)?;
                            let token = durability.prepare_parent(&filename)?;
                            durability.unlink_staged(token, 0)?;
                            if let Some(p) = e2.target() {
                                let token = durability.prepare_parent(&filename)?;
                                durability.symlink_staged(token, p)?;
                                let result = update_meta_staged(&filename, e2, durability)?;
                                assign_local_result(
                                    &self.actions,
                                    &mut self.local_results,
                                    action_index,
                                    result,
                                )?;
                            } else if e2.is_dir() {
                                create_private_directory_staged(&filename, durability)?;
                            } else {
                                return Err(eyre!(
                                    "unsupported new entry for {}",
                                    e2.path().display()
                                ));
                            }
                        }
                    } else if e1.is_symlink() {
                        if e2.is_file() {
                            return Err(eyre!("missing file detail for {}", e2.path().display()));
                        }
                        verify_target(&self.root, &filename, e1, "replace target", validated)?;
                        let update_in_place =
                            can_update_symlink_in_place(&self.root, &filename, e1, e2)?;
                        if !update_in_place {
                            let token = durability.prepare_parent(&filename)?;
                            durability.unlink_staged(token, 0)?;
                        }
                        if let Some(p) = e2.target() {
                            if !update_in_place {
                                let token = durability.prepare_parent(&filename)?;
                                durability.symlink_staged(token, p)?;
                            }
                            let result = update_meta_staged(&filename, e2, durability)?;
                            assign_local_result(
                                &self.actions,
                                &mut self.local_results,
                                action_index,
                                result,
                            )?;
                        } else if e2.is_dir() {
                            create_private_directory_staged(&filename, durability)?;
                        }
                    } else if e1.is_dir() {
                        if e2.is_file() {
                            return Err(eyre!("missing file detail for {}", e2.path().display()));
                        }
                    } else {
                        return Err(eyre!("unsupported old entry for {}", e1.path().display()));
                    }
                }
            },
            Action::Remote(_) | Action::ResolvedRemote((_, _), _) | Action::Identical(_, _) => {}
            Action::Conflict(_, _) => {}
        }
        // Changes of directories are only done after the second pass.
        if applied_change(&self.actions[action_index]).map_or(false, |change| !change.is_dir()) {
            self.record_done(action_index)?;
        }
        Ok(())
    }

    fn record_done(&self, action_index: usize) -> Result<()> {
        match applied_change(&self.actions[action_index]) {
            Some(change) => self
                .journal
                .write(|journal| journal.record_done(change))
                .map(test_crash_after_change),
            None => Ok(()),
        }
    }

    fn begin_file_detail(&mut self, action_index: usize) -> Result<()> {
        let entry = action_output_entry(&self.actions[action_index])?;
        let output_bytes = entry.size();
        let verifier = StreamedOutputVerifier::new();
        self.flush_before_output(output_bytes)?;
        let filename = detail_filename(self.root.path(), &self.actions[action_index])?;
        let output = self.new_output(filename, output_bytes)?;
        self.state = Some(ApplyState::File {
            action_index,
            output,
            verifier,
        });
        Ok(())
    }

    fn begin_diff_detail(&mut self, action_index: usize) -> Result<()> {
        let entry = action_output_entry(&self.actions[action_index])?;
        let output_bytes = entry.size();
        let verifier = StreamedOutputVerifier::new();
        self.flush_before_output(output_bytes)?;
        let filename = detail_filename(self.root.path(), &self.actions[action_index])?;
        let old_entry = match &self.actions[action_index] {
            Action::Local(Change::Modified(e, _))
            | Action::ResolvedLocal((_, _), Change::Modified(e, _)) => e,
            _ => return Err(eyre!("diff detail began for non-diff action")),
        };
        let mut source = self
            .root
            .open_file(&filename)
            .wrap_err_with(|| format!("failed to open diff source {}", filename.display()))?;
        verify_open_file_matches_entry(&mut source, &filename, old_entry, "diff source")?;
        let (output, clone_backed) = self.new_diff_output(filename, &source, output_bytes)?;
        self.state = Some(ApplyState::Diff {
            action_index,
            source,
            output,
            verifier,
            output_position: 0,
            clone_backed,
        });
        Ok(())
    }

    fn new_diff_output(
        &mut self,
        final_path: PathBuf,
        source: &fs::File,
        output_bytes: u64,
    ) -> Result<(TempOutput, bool)> {
        self.staging_space_monitor
            .check_output(&final_path, output_bytes)?;
        self.ensure_staging()?;
        let staging = self
            .staging
            .as_ref()
            .expect("staging area is initialized")
            .shared();
        let (output, clone_backed) =
            match TempOutput::clone_from(final_path.clone(), Arc::clone(&staging), source)? {
                Some(output) => (output, true),
                None => (TempOutput::new(final_path, staging)?, false),
            };
        self.record_new_output(&output)?;
        Ok((output, clone_backed))
    }

    fn new_output(&mut self, final_path: PathBuf, output_bytes: u64) -> Result<TempOutput> {
        self.staging_space_monitor
            .check_output(&final_path, output_bytes)?;
        self.ensure_staging()?;
        let staging = self
            .staging
            .as_ref()
            .expect("staging area is initialized")
            .shared();
        let below_replacement = final_path
            .strip_prefix(self.root.path())
            .is_ok_and(|path| is_below_any(path, &self.replaced_destination_paths));
        let output = if below_replacement {
            TempOutput::new_below_replacement(final_path, staging)?
        } else {
            TempOutput::new(final_path, staging)?
        };
        self.record_new_output(&output)?;
        Ok(output)
    }

    fn ensure_staging(&mut self) -> Result<()> {
        if self.staging.is_none() {
            self.staging = Some(StagingArea::new(&self.root, Some(self.journal.clone()))?);
        }
        Ok(())
    }

    fn record_new_output(&mut self, output: &TempOutput) -> Result<()> {
        self.journal.write(|journal| {
            journal.record_stage_entry(&output.output_name.to_string_lossy(), output.identity)
        })
    }

    fn finish_file_detail(&mut self) -> Result<()> {
        let state = self
            .state
            .take()
            .ok_or_else(|| eyre!("no file detail in progress"))?;
        let (action_index, output, verifier) = match state {
            ApplyState::File {
                action_index,
                output,
                verifier,
            } => (action_index, output, verifier),
            ApplyState::Diff {
                action_index,
                output,
                verifier,
                ..
            } => (action_index, output, verifier),
        };
        let entry = match &self.actions[action_index] {
            Action::Local(Change::Added(e))
            | Action::ResolvedLocal((_, _), Change::Added(e))
            | Action::Local(Change::Modified(_, e))
            | Action::ResolvedLocal((_, _), Change::Modified(_, e)) => e,
            _ => return Err(eyre!("file detail finished for non-file action")),
        };
        verifier.verify(entry)?;
        let publication =
            if let Some(old_entry) = replacement_old_entry(&self.actions[action_index]) {
                OutputPublication::Replace {
                    expected: old_entry.clone(),
                }
            } else {
                OutputPublication::NoReplace {
                    description: "rename target".to_string(),
                }
            };
        let prepared = output.prepare(entry, publication)?;
        let flush = self.output_batch.push(action_index, prepared);
        self.action_index = action_index + 1;
        if flush {
            self.seal_outputs()?;
        }
        Ok(())
    }

    fn flush_before_output(&mut self, bytes: u64) -> Result<()> {
        if self.output_batch.should_flush_before(bytes) {
            self.seal_outputs()?;
        }
        Ok(())
    }

    fn seal_outputs(&mut self) -> Result<()> {
        self.output_batch
            .seal_into(&mut self.prepared_outputs, Some(&self.journal))?;
        self.staging_space_monitor.recheck(self.root.path())?;
        Ok(())
    }

    pub(super) fn publish_prepared_output(
        &mut self,
        action_index: usize,
        durability: &mut MutationDurabilityLedger,
    ) -> Result<()> {
        let PreparedOutput {
            output,
            final_entry,
            publication,
        } = self.prepared_outputs[action_index]
            .take()
            .ok_or_else(|| eyre!("missing prepared output for action {}", action_index))?;
        ensure_parent_directory_staged(&output.final_path, durability)?;
        #[cfg(test)]
        let post_commit_hook = self.output_batch.post_commit_hook.clone();
        let on_commit = || -> Result<()> {
            self.record_done(action_index)?;
            #[cfg(test)]
            if let Some(hook) = &post_commit_hook {
                hook(action_index)?;
            }
            Ok(())
        };
        let published = match publication {
            OutputPublication::Replace { expected } => {
                let validated = self.validated_target(action_index);
                output.publish_replacing(
                    final_entry,
                    &expected,
                    validated,
                    durability,
                    on_commit,
                )?
            }
            OutputPublication::NoReplace { description } => output.publish_without_replacing(
                final_entry,
                &description,
                durability,
                on_commit,
            )?,
        };
        assign_local_result(
            &self.actions,
            &mut self.local_results,
            action_index,
            published,
        )
    }

    pub(super) fn apply_directory_second_pass(
        &mut self,
        plan: &CommitPlan,
        durability: &mut MutationDurabilityLedger,
    ) -> Result<()> {
        for action_index in (0..self.actions.len()).rev() {
            match &self.actions[action_index] {
                Action::Local(change) | Action::ResolvedLocal((_, _), change) => {
                    if !change.is_dir() {
                        continue;
                    }
                    // The checks below need the original mode of the directory.
                    let dirname = safe_join(self.root.path(), change.path())?;
                    durability.release_writable_unless(output_parent(&dirname))?;
                    // Retire old directories only after every descendant has
                    // been processed, before publishing a replacement.
                    let removed_directory = match change {
                        Change::Removed(e) => Some(e),
                        Change::Modified(old, new) if old.is_dir() && !new.is_dir() => Some(old),
                        _ => None,
                    };
                    if let Some(e) = removed_directory {
                        verify_current_matches_entry(&self.root, &dirname, e, "remove target")?;
                        prune_ignored_removal_blockers(
                            &dirname,
                            &plan.removed_destination_paths,
                            &plan.removal_policy,
                            durability,
                        )?;
                        let token = durability.prepare_parent(&dirname)?;
                        let retirement = durability.prepare_retirement(&dirname)?;
                        durability.before_retirement(&dirname)?;
                        retirement.verify_source()?;
                        durability.after_retirement_verify(&dirname)?;
                        durability.unlink_staged_unarmed(&token, libc::AT_REMOVEDIR)?;
                        retirement.finish_removed(durability)?;
                        durability.arm(token)?;
                    }
                    if is_directory_to_file(change) {
                        // This also records the action.
                        self.publish_prepared_output(action_index, durability)?;
                        continue;
                    }
                    match change {
                        Change::Removed(_) => {}
                        Change::Added(e) => {
                            let result = update_meta_staged(&dirname, e, durability)?;
                            assign_local_result(
                                &self.actions,
                                &mut self.local_results,
                                action_index,
                                result,
                            )?;
                        }
                        Change::Modified(e1, e2) => {
                            if e1.is_dir() && !e2.is_dir() {
                                let target = e2.target().as_ref().ok_or_else(|| {
                                    eyre!("unsupported new entry for {}", e2.path().display())
                                })?;
                                let token = durability.prepare_parent(&dirname)?;
                                durability.symlink_staged(token, target)?;
                            }
                            if e1.is_dir() && e2.is_dir() {
                                verify_current_matches_entry(
                                    &self.root,
                                    &dirname,
                                    e1,
                                    "metadata target",
                                )?;
                            }
                            let result = update_meta_staged(&dirname, e2, durability)?;
                            assign_local_result(
                                &self.actions,
                                &mut self.local_results,
                                action_index,
                                result,
                            )?;
                        }
                    }
                    self.record_done(action_index)?;
                }
                _ => {}
            }
        }
        Ok(())
    }
}

pub(super) fn assign_local_result(
    actions: &[Action],
    results: &mut [Option<Entry>],
    action_index: usize,
    entry: Entry,
) -> Result<()> {
    let action = actions
        .get(action_index)
        .ok_or_else(|| eyre!("local result references missing action {}", action_index))?;
    if entry.path() != action.path() {
        return Err(eyre!(
            "local result path mismatch for action {}: expected {}, got {}",
            action_index,
            action.path().display(),
            entry.path().display()
        ));
    }
    let slot = results
        .get_mut(action_index)
        .ok_or_else(|| eyre!("local result slot is missing for action {}", action_index))?;
    if slot.is_some() {
        return Err(eyre!(
            "duplicate local result assignment for action {} at {}",
            action_index,
            entry.path().display()
        ));
    }
    *slot = Some(entry);
    Ok(())
}

pub(super) fn apply_diff_copy(
    source: &mut fs::File,
    output: &mut fs::File,
    verifier: &mut StreamedOutputVerifier,
    output_position: &mut u64,
    clone_backed: bool,
    offset: u64,
    len: u64,
) -> Result<()> {
    if clone_backed && offset == *output_position {
        output.seek(SeekFrom::Start(*output_position))?;
        let copied = hash_file_range(output, verifier, len)?;
        *output_position = output_position
            .checked_add(copied)
            .ok_or_else(|| eyre!("diff output position overflow"))?;
        return Ok(());
    }

    source.seek(SeekFrom::Start(offset))?;
    output.seek(SeekFrom::Start(*output_position))?;
    let copied = copy_and_hash(source, output, verifier, len)?;
    *output_position = output_position
        .checked_add(copied)
        .ok_or_else(|| eyre!("diff output position overflow"))?;
    Ok(())
}

pub(super) fn apply_diff_bytes(
    output: &mut fs::File,
    verifier: &mut StreamedOutputVerifier,
    output_position: &mut u64,
    bytes: &[u8],
) -> Result<()> {
    output.seek(SeekFrom::Start(*output_position))?;
    output.write_all(bytes)?;
    verifier.update(bytes);
    *output_position = output_position
        .checked_add(bytes.len() as u64)
        .ok_or_else(|| eyre!("diff output position overflow"))?;
    Ok(())
}

#[cfg(test)]
mod tests;
