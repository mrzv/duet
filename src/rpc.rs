use std::collections::{HashMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Instant;

use color_eyre::eyre::{eyre, Report, Result, WrapErr};
use essrpc::essrpc;
use essrpc::transports::{BincodeTransport, ReadWrite};
use essrpc::{RPCError, RPCErrorKind, RPCServer};
use serde::{Deserialize, Serialize};

use crate::actions::{self, Actions, LegacyActions};
use crate::performance::{duration_ms, RemoteStreamProfile};
use crate::profile;
use crate::scan::location::Locations;
use crate::session::{self, PairGeneration, StateLock, StateSession};
use crate::state::{ChangesV2, Entries, LegacyChanges, SessionChanges, SnapshotHeader};
use crate::sync::{
    self, ApplyStreamId, ChangeDetails, DetailFrame, DetailProducer, DetailStreamId,
    SignatureWithPath,
};
use crate::sync_error::{self, StructuredSyncError};

pub(crate) const SERVER_LOG_ENV: &str = "DUET_SERVER_LOG";
pub(crate) const PROTOCOL_VERSION: u32 = 2;
pub(crate) const CAPABILITY_PROFILE_FILE_STATE_DIR: &str = "profile-file-state-dir";
pub(crate) const CAPABILITY_STREAMED_DETAILS: &str = "streamed-details-v1";
pub(crate) const CAPABILITY_STREAMED_DETAIL_BATCHES: &str = "streamed-detail-batches-v1";
pub(crate) const CAPABILITY_APPLY_ATTEMPT_PREPARE: &str = "apply-attempt-prepare-v1";
pub(crate) const CAPABILITY_APPLY_ATTEMPT_ID: &str = "apply-attempt-id-v1";
pub(crate) const CAPABILITY_CREATABLE_ADDED_PARENTS: &str = "creatable-added-parents-v1";
pub(crate) const CAPABILITY_SYNC_TUNING: &str = "sync-tuning-v1";
pub(crate) const CAPABILITY_STREAM_PERFORMANCE: &str = "stream-performance-v1";
pub(crate) const CAPABILITY_FILE_BYTE_CHUNKS: &str = "file-byte-chunks-v1";
pub(crate) const CAPABILITY_REMOTE_STATE_ID_SELECTION: &str = "remote-state-id-selection-v1";
pub(crate) const CAPABILITY_APPLY_OPTIONS: &str = "apply-options-v1";
pub(crate) const CAPABILITY_PRUNE_PATTERNS: &str = "prune-patterns-v1";
pub(crate) const CAPABILITY_PREFLIGHT_REPORT: &str = "preflight-report-v1";
pub(crate) const CAPABILITY_RECOVERY: &str = "recovery-v1";
pub(crate) const CAPABILITY_PREFLIGHT_APPLY: &str = "preflight-apply-v1";
pub(crate) const CAPABILITY_REMOVAL_BLOCKER_REPORT: &str = "removal-blocker-report-v1";
// The digest and scan-exclude capabilities cover every RPC that carries scan
// entries. Bump both whenever the serialized `DirEntryWithMeta` layout changes,
// so that mixed releases fall back or refuse instead of misreading each other.
pub(crate) const CAPABILITY_CONTENT_DIGEST_BLAKE2B256: &str = "content-digest-blake2b256-v2";
pub(crate) const CAPABILITY_COORDINATED_MARKER_CLEANUP: &str = "coordinated-marker-cleanup-v1";
pub(crate) const CAPABILITY_STAGED_APPLY: &str = "staged-apply-v1";
pub(crate) const CAPABILITY_STAGING_CAPACITY: &str = "staging-capacity-v1";
pub(crate) const CAPABILITY_CHECKPOINTED_STAGING: &str = "checkpointed-staging-v1";
pub(crate) const CAPABILITY_STAGING_RESERVE_ENFORCEMENT: &str = "staging-reserve-enforcement-v1";
pub(crate) const CAPABILITY_STAGING_INODE_CAPACITY: &str = "staging-inode-capacity-v1";
pub(crate) const CAPABILITY_SCAN_EXCLUDES: &str = "scan-excludes-v2";
pub(crate) const CAPABILITY_STAGED_COMMIT_PROFILE: &str = "staged-commit-profile-v1";
pub(crate) const CAPABILITY_STAGED_VALIDATION_RECEIPT: &str = "staged-validation-receipt-v1";
pub(crate) const CAPABILITY_STAGED_MARKER_PROFILE: &str = "staged-marker-profile-v1";
pub(crate) const CAPABILITY_STATE_SESSION: &str = "state-session-v1";
pub(crate) const CAPABILITY_STAGED_DIRECTORY_TO_FILE: &str = "staged-directory-to-file-v1";
/// The peer stages private copies of hard-linked files whose metadata changes.
pub(crate) const CAPABILITY_HARD_LINK_ISOLATION: &str = "hard-link-isolation-v1";
const CLIENT_CAPABILITIES: &[&str] = &[
    CAPABILITY_PROFILE_FILE_STATE_DIR,
    CAPABILITY_STREAMED_DETAILS,
    CAPABILITY_STREAMED_DETAIL_BATCHES,
    CAPABILITY_APPLY_ATTEMPT_PREPARE,
    CAPABILITY_APPLY_ATTEMPT_ID,
    CAPABILITY_CREATABLE_ADDED_PARENTS,
    CAPABILITY_SYNC_TUNING,
    CAPABILITY_STREAM_PERFORMANCE,
    CAPABILITY_FILE_BYTE_CHUNKS,
    CAPABILITY_REMOTE_STATE_ID_SELECTION,
    CAPABILITY_APPLY_OPTIONS,
    CAPABILITY_PRUNE_PATTERNS,
    CAPABILITY_PREFLIGHT_REPORT,
    CAPABILITY_RECOVERY,
    CAPABILITY_PREFLIGHT_APPLY,
    CAPABILITY_REMOVAL_BLOCKER_REPORT,
    CAPABILITY_CONTENT_DIGEST_BLAKE2B256,
    CAPABILITY_COORDINATED_MARKER_CLEANUP,
    CAPABILITY_STAGED_APPLY,
    CAPABILITY_STAGING_CAPACITY,
    CAPABILITY_CHECKPOINTED_STAGING,
    CAPABILITY_STAGING_RESERVE_ENFORCEMENT,
    CAPABILITY_STAGING_INODE_CAPACITY,
    CAPABILITY_SCAN_EXCLUDES,
    CAPABILITY_STAGED_COMMIT_PROFILE,
    CAPABILITY_STAGED_VALIDATION_RECEIPT,
    CAPABILITY_STAGED_MARKER_PROFILE,
    CAPABILITY_STATE_SESSION,
    CAPABILITY_STAGED_DIRECTORY_TO_FILE,
    CAPABILITY_HARD_LINK_ISOLATION,
];

pub(crate) fn client_capabilities() -> &'static [&'static str] {
    CLIENT_CAPABILITIES
}

mod built_info {
    include!(concat!(env!("OUT_DIR"), "/built.rs"));
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub protocol_version: u32,
    pub duet_version: String,
    pub capabilities: Vec<String>,
}

#[essrpc(sync, async)]
pub trait DuetServer {
    // This trait is the wire protocol. To preserve compatibility with older
    // servers, only append methods; never reorder, remove, or change signatures.
    fn set_base(&mut self, base: String) -> Result<(), RPCError>;
    fn set_actions(&mut self, actions: LegacyActions) -> Result<(), RPCError>;
    fn changes(
        &mut self,
        path: PathBuf,
        locations: Locations,
        ignore: profile::Ignore,
        remote_id: String,
    ) -> Result<LegacyChanges, RPCError>;
    fn get_signatures(&self) -> Result<Vec<SignatureWithPath>, RPCError>;
    fn get_detailed_changes(
        &self,
        signatures: Vec<SignatureWithPath>,
    ) -> Result<Vec<sync::ChangeDetails>, RPCError>;
    fn apply_detailed_changes(&mut self, details: Vec<ChangeDetails>) -> Result<(), RPCError>;
    fn save_state(&self) -> Result<(), RPCError>;
    fn set_remote_state_dir(&mut self, remote_state_dir: PathBuf) -> Result<(), RPCError>;
    fn server_info(&self) -> Result<ServerInfo, RPCError>;
    fn begin_detail_stream(
        &mut self,
        signatures: Vec<SignatureWithPath>,
        max_chunk_bytes: u32,
    ) -> Result<DetailStreamId, RPCError>;
    fn next_detail_chunk(
        &mut self,
        stream_id: DetailStreamId,
    ) -> Result<Option<DetailFrame>, RPCError>;
    fn end_detail_stream(&mut self, stream_id: DetailStreamId) -> Result<(), RPCError>;
    fn begin_apply_stream(&mut self) -> Result<ApplyStreamId, RPCError>;
    fn apply_detail_chunk(
        &mut self,
        stream_id: ApplyStreamId,
        frame: DetailFrame,
    ) -> Result<(), RPCError>;
    fn finish_apply_stream(&mut self, stream_id: ApplyStreamId) -> Result<(), RPCError>;
    fn next_detail_chunks(
        &mut self,
        stream_id: DetailStreamId,
        max_frames: u32,
        max_payload_bytes: u32,
    ) -> Result<Vec<DetailFrame>, RPCError>;
    fn apply_detail_chunks(
        &mut self,
        stream_id: ApplyStreamId,
        frames: Vec<DetailFrame>,
    ) -> Result<(), RPCError>;
    fn prepare_apply_attempt(&mut self) -> Result<(), RPCError>;
    fn prepare_apply_attempt_with_id(&mut self, attempt_id: String) -> Result<(), RPCError>;
    fn negotiate_sync_tuning(
        &mut self,
        request: sync::SyncTuningRequest,
    ) -> Result<sync::SyncTuning, RPCError>;
    fn stream_performance(&self) -> Result<RemoteStreamProfile, RPCError>;
    fn apply_file_byte_chunk(
        &mut self,
        stream_id: ApplyStreamId,
        chunk: sync::FileByteChunk,
    ) -> Result<(), RPCError>;
    fn select_remote_state_id(
        &self,
        stable_id: String,
        legacy_id: Option<String>,
    ) -> Result<String, RPCError>;
    fn set_apply_options(&mut self, options: sync::ApplyOptions) -> Result<(), RPCError>;
    fn set_prune_patterns(&mut self, prune: profile::Prune) -> Result<(), RPCError>;
    fn preflight_apply_report(
        &self,
        actions: LegacyActions,
        options: sync::ApplyOptions,
    ) -> Result<sync::ApplyPreflightReport, RPCError>;
    fn describe_apply_attempt(&mut self, remote_id: String) -> Result<Option<String>, RPCError>;
    fn clear_apply_attempt(&mut self, remote_id: String) -> Result<(), RPCError>;
    fn preflight_apply(
        &self,
        actions: LegacyActions,
        options: sync::ApplyOptions,
    ) -> Result<(), RPCError>;
    fn removal_blocker_report(
        &self,
        actions: LegacyActions,
        options: sync::ApplyOptions,
    ) -> Result<sync::ApplyPreflightReport, RPCError>;
    fn changes_v2(
        &mut self,
        path: PathBuf,
        locations: Locations,
        ignore: profile::Ignore,
        remote_id: String,
    ) -> Result<ChangesV2, RPCError>;
    fn set_actions_v2(&mut self, actions: Actions) -> Result<(), RPCError>;
    fn preflight_apply_report_v2(
        &self,
        actions: Actions,
        options: sync::ApplyOptions,
    ) -> Result<sync::ApplyPreflightReport, RPCError>;
    fn preflight_apply_v2(
        &self,
        actions: Actions,
        options: sync::ApplyOptions,
    ) -> Result<(), RPCError>;
    fn removal_blocker_report_v2(
        &self,
        actions: Actions,
        options: sync::ApplyOptions,
    ) -> Result<sync::ApplyPreflightReport, RPCError>;
    fn save_state_v2(&self) -> Result<(), RPCError>;
    fn prepare_migration_v2(&mut self) -> Result<(), RPCError>;
    fn save_state_pending(&self, strong: bool) -> Result<(), RPCError>;
    fn begin_staged_apply(&mut self, attempt_id: String) -> Result<ApplyStreamId, RPCError>;
    fn finish_staged_prepare(
        &mut self,
        stream_id: ApplyStreamId,
        attempt_id: String,
    ) -> Result<sync::PreparedApplyReport, RPCError>;
    fn abort_staged_apply(&mut self, attempt_id: String) -> Result<(), RPCError>;
    fn commit_staged_apply(&mut self, attempt_id: String) -> Result<(), RPCError>;
    fn save_staged_state_pending(
        &mut self,
        attempt_id: String,
        strong: bool,
    ) -> Result<(), RPCError>;
    fn complete_staged_apply(&mut self, attempt_id: String) -> Result<(), RPCError>;
    fn validate_staged_apply(&self, attempt_id: String) -> Result<(), RPCError>;
    fn staging_filesystem_info(&self) -> Result<sync::StagingFilesystemInfo, RPCError>;
    fn set_staging_policy(&mut self, policy: sync::StagingPolicy) -> Result<(), RPCError>;
    fn changes_scope(
        &mut self,
        scope: crate::scan::ScanScope,
        locations: Locations,
        ignore: profile::Ignore,
        remote_id: String,
        strong: bool,
    ) -> Result<ChangesV2, RPCError>;
    fn commit_staged_apply_profiled(
        &mut self,
        attempt_id: String,
    ) -> Result<sync::StagedCommitProfile, RPCError>;
    fn validate_staged_apply_receipted(&mut self, attempt_id: String) -> Result<(), RPCError>;
    fn finish_staged_prepare_profiled(
        &mut self,
        stream_id: ApplyStreamId,
        attempt_id: String,
    ) -> Result<
        (
            sync::PreparedApplyReport,
            sync::StagedMarkerLifecycleProfile,
        ),
        RPCError,
    >;
    fn save_staged_state_pending_profiled(
        &mut self,
        attempt_id: String,
        strong: bool,
    ) -> Result<sync::StagedMarkerLifecycleProfile, RPCError>;
    fn complete_staged_apply_profiled(
        &mut self,
        attempt_id: String,
    ) -> Result<sync::StagedMarkerLifecycleProfile, RPCError>;
    /// Lock the state file until the server exits, and report what must be checked
    /// before scanning.
    fn begin_state_session(
        &mut self,
        remote_id: String,
        mountpoints: Vec<PathBuf>,
    ) -> Result<StateSession, RPCError>;
    fn session_changes(
        &mut self,
        scope: crate::scan::ScanScope,
        locations: Locations,
        ignore: profile::Ignore,
    ) -> Result<SessionChanges, RPCError>;
    /// Choose the generation that the following V3 snapshot saves record.
    fn set_state_generation(&mut self, generation: PairGeneration) -> Result<(), RPCError>;
    /// Save the snapshot although nothing was applied.
    fn save_unchanged_state(&mut self) -> Result<(), RPCError>;
    /// Check that the snapshot can be saved, without changing it.
    fn preflight_state_save(&self) -> Result<(), RPCError>;
    /// Find the files among `paths` that have other hard links. The client plans staging
    /// space for these, so later staged applies refuse to copy any others.
    fn hard_linked_files(&mut self, paths: Vec<PathBuf>) -> Result<HashSet<PathBuf>, RPCError>;
}

enum ApplyStream {
    Legacy(sync::DetailApplier),
    Staged(sync::DetailApplier),
}

impl ApplyStream {
    fn applier_mut(&mut self) -> &mut sync::DetailApplier {
        match self {
            Self::Legacy(applier) | Self::Staged(applier) => applier,
        }
    }
}

enum StagedApplyState {
    Preparing {
        attempt_id: String,
        state_path: PathBuf,
        stream_id: Option<ApplyStreamId>,
    },
    Prepared {
        attempt_id: String,
        state_path: PathBuf,
        prepared: sync::PreparedApply,
    },
    Committing {
        attempt_id: String,
        state_path: PathBuf,
    },
    Committed {
        attempt_id: String,
        state_path: PathBuf,
        state_save_started: bool,
        state_saved: bool,
    },
    Aborted {
        attempt_id: String,
        state_path: PathBuf,
    },
}

struct DuetServerImpl {
    base: PathBuf,
    remote_id: String,
    changes_ready: bool,
    actions_ready: bool,
    remote_state_dir: PathBuf,
    all_old: Entries,
    actions: Actions,
    scan_policy: Option<sync::ScanPolicy>,
    prune: profile::Prune,
    apply_options: sync::ApplyOptions,
    apply_attempt_id: Option<String>,
    detail_streams: HashMap<DetailStreamId, DetailProducer>,
    apply_streams: HashMap<ApplyStreamId, ApplyStream>,
    staged_apply: Option<StagedApplyState>,
    staging_policy: Option<sync::StagingPolicy>,
    planned_hard_links: Option<HashSet<PathBuf>>,
    next_stream_id: u64,
    tuning: sync::SyncTuning,
    stream_performance: RemoteStreamProfile,
    current_scan: Entries,
    scope: crate::scan::ScanScope,
    state_lock: Option<StateLock>,
    session_id: Option<String>,
    header: Option<SnapshotHeader>,
    scan_started: i64,
    generation: Option<PairGeneration>,
}

impl DuetServerImpl {
    fn new() -> Result<Self> {
        Ok(DuetServerImpl {
            base: PathBuf::from(""),
            remote_id: "".to_string(),
            changes_ready: false,
            actions_ready: false,
            remote_state_dir: profile::remote_state_dir()?,
            all_old: Vec::new(),
            actions: Vec::new(),
            scan_policy: None,
            prune: Vec::new(),
            apply_options: sync::ApplyOptions::default(),
            apply_attempt_id: None,
            detail_streams: HashMap::new(),
            apply_streams: HashMap::new(),
            staged_apply: None,
            staging_policy: None,
            planned_hard_links: None,
            next_stream_id: 1,
            tuning: sync::SyncTuning::legacy(),
            stream_performance: RemoteStreamProfile::default(),
            current_scan: Vec::new(),
            scope: crate::scan::ScanScope::default(),
            state_lock: None,
            session_id: None,
            header: None,
            scan_started: 0,
            generation: None,
        })
    }

    fn next_detail_stream_id(&mut self) -> DetailStreamId {
        let id = DetailStreamId(self.next_stream_id);
        self.next_stream_id += 1;
        id
    }

    fn next_apply_stream_id(&mut self) -> ApplyStreamId {
        let id = ApplyStreamId(self.next_stream_id);
        self.next_stream_id += 1;
        id
    }

    fn apply_attempt_id(&self) -> Option<&str> {
        self.apply_attempt_id.as_deref()
    }

    /// Fail while a staged apply still needs the root, the snapshot, and the state lock
    /// that it started with. Check this before changing any of them.
    fn check_no_staged_apply(&self, operation: &str) -> Result<(), RPCError> {
        match &self.staged_apply {
            None | Some(StagedApplyState::Aborted { .. }) => Ok(()),
            Some(
                StagedApplyState::Preparing { state_path, .. }
                | StagedApplyState::Prepared { state_path, .. }
                | StagedApplyState::Committing { state_path, .. }
                | StagedApplyState::Committed { state_path, .. },
            ) => Err(rpc_error(
                operation,
                Some(state_path),
                "a staged apply attempt is already active",
            )),
        }
    }

    fn reset_changes_context(&mut self) {
        self.changes_ready = false;
        self.all_old.clear();
        self.scan_policy = None;
        self.current_scan.clear();
        self.scope = crate::scan::ScanScope::default();
        self.apply_options = sync::ApplyOptions::default();
        self.staging_policy = None;
        self.planned_hard_links = None;
        self.header = None;
        self.generation = None;
        self.reset_actions_context();
    }

    /// Lock the state file that the following scan and sync use, for as long as the
    /// server runs. Clients that predate state sessions get the same protection from
    /// their first scan or recovery call.
    fn lock_state(&mut self, state: &Path) -> Result<(), RPCError> {
        if !self.holds_lock(state) {
            self.state_lock = Some(acquire_state_lock(state)?);
        }
        Ok(())
    }

    fn holds_lock(&self, state: &Path) -> bool {
        matches!(&self.state_lock, Some(lock) if lock.covers(state))
    }

    /// Lock a state file for a recovery call. If the server already holds the lock of
    /// another state, keep that one and return a lock for just this call.
    fn lock_for_recovery(&mut self, state: &Path) -> Result<Option<StateLock>, RPCError> {
        if self.state_lock.is_some() && !self.holds_lock(state) {
            return acquire_state_lock(state).map(Some);
        }
        self.lock_state(state)?;
        Ok(None)
    }

    /// Save the scanned snapshot over a state file that this server has locked.
    fn save_locked_snapshot(
        &self,
        operation: &str,
        state: &Path,
        strong: bool,
    ) -> Result<(), RPCError> {
        if !self.holds_lock(state) {
            return Err(rpc_error(operation, Some(state), "the state is not locked"));
        }
        let header = self.snapshot_header(strong)?;
        crate::state::save_snapshot(state, &self.all_old, header.as_ref())
            .map_err(|e| rpc_report_error(operation, Some(state), e))
    }

    /// The header to save, or `None` for a legacy snapshot.
    fn snapshot_header(&self, strong: bool) -> Result<Option<SnapshotHeader>, RPCError> {
        if !strong {
            return Ok(None);
        }
        let generation = self.generation.as_ref().ok_or_else(|| {
            rpc_error(
                "save remote state",
                None,
                "the snapshot generation must be set before saving",
            )
        })?;
        Ok(Some(generation.header(
            self.header.as_ref(),
            &self.base,
            self.scan_started,
        )))
    }

    fn reset_actions_context(&mut self) {
        self.actions_ready = false;
        self.actions.clear();
        self.apply_attempt_id = None;
        self.detail_streams.clear();
        self.apply_streams
            .retain(|_, stream| matches!(stream, ApplyStream::Staged(_)));
        self.stream_performance = RemoteStreamProfile::default();
    }

    fn initialized_remote_state(&self, operation: &str) -> Result<PathBuf, RPCError> {
        if !self.changes_ready {
            return Err(rpc_error(
                operation,
                Some(&self.base),
                "changes must be requested before applying changes",
            ));
        }
        profile::validate_remote_state_id(&self.remote_id)
            .map_err(|e| RPCError::new(RPCErrorKind::Other, e.to_string()))?;
        Ok(profile::remote_state_in(
            &self.remote_state_dir,
            &self.remote_id,
        ))
    }

    fn remote_state_for_id(&self, remote_id: &str) -> Result<PathBuf, RPCError> {
        profile::validate_remote_state_id(remote_id)
            .map_err(|e| RPCError::new(RPCErrorKind::Other, e.to_string()))?;
        Ok(profile::remote_state_in(&self.remote_state_dir, remote_id))
    }

    fn accepted_actions(&self, operation: &str) -> Result<(), RPCError> {
        if !self.actions_ready {
            return Err(rpc_error(
                operation,
                Some(&self.base),
                "actions must be set before applying changes",
            ));
        }
        Ok(())
    }

    fn scan_changes(
        &mut self,
        scope: crate::scan::ScanScope,
        locations: Locations,
        ignore: profile::Ignore,
        remote_id: String,
        strong: bool,
    ) -> Result<SessionChanges, RPCError> {
        self.check_no_staged_apply("scan changes")?;
        self.reset_changes_context();
        sync::validate_scan_path(&scope.restrict)
            .map_err(|e| rpc_report_error("validate scan path", Some(&scope.restrict), e))?;
        for exclude in &scope.excludes {
            sync::validate_scan_path(exclude)
                .map_err(|e| rpc_report_error("validate scan exclude", Some(exclude), e))?;
        }
        let scope = crate::scan::ScanScope::new(scope.restrict, scope.excludes);
        validate_locations(&locations)
            .map_err(|e| rpc_report_error("validate scan locations", Some(&scope.restrict), e))?;
        profile::validate_remote_state_id(&remote_id)
            .map_err(|e| RPCError::new(RPCErrorKind::Other, e.to_string()))?;
        self.remote_id = remote_id;
        let remote_state = profile::remote_state_in(&self.remote_state_dir, &self.remote_id);
        self.lock_state(&remote_state)?;
        sync::check_apply_attempt_clear(&remote_state)
            .map_err(|e| rpc_report_error("check apply recovery", Some(&remote_state), e))?;
        let result = tokio::runtime::Handle::current().block_on(crate::state::old_and_changes(
            &self.base,
            &scope,
            &locations,
            &ignore,
            Some(&remote_state),
            strong,
        ));
        match result {
            Ok(context) => {
                self.all_old = context.all_old;
                if context.migration_needed {
                    crate::state::replace_scope(&mut self.all_old, &scope, &context.current);
                }
                self.scan_policy = Some(
                    sync::ScanPolicy::with_prune(locations, ignore, self.prune.clone())
                        .with_excludes(scope.excludes.clone()),
                );
                self.current_scan = context.current.clone();
                self.scope = scope.clone();
                self.header = context.header;
                self.scan_started = context.scan_started;
                self.changes_ready = true;
                Ok(SessionChanges {
                    changes: ChangesV2 {
                        changes: context.changes,
                        current: context.current,
                        migration_needed: context.migration_needed,
                    },
                    tracked: context.tracked,
                    needs_save: context.needs_save,
                })
            }
            Err(e) => Err(rpc_report_error(
                "scan changes",
                Some(&self.base.join(scope.restrict)),
                e,
            )),
        }
    }

    fn set_actions_internal(&mut self, actions: Actions) -> Result<(), RPCError> {
        log::debug!("Setting {} actions", actions.len());
        self.reset_actions_context();
        sync::validate_actions(&actions)
            .map_err(|e| rpc_report_error("validate actions", Some(&self.base), e))?;
        let remote_state = self.initialized_remote_state("set actions")?;
        sync::preflight_state_save(&remote_state)
            .map_err(|e| rpc_report_error("preflight state save", Some(&remote_state), e))?;
        sync::preflight_apply_with_policy(
            &self.base,
            &actions,
            self.scan_policy.as_ref(),
            self.apply_options,
        )
        .map_err(|e| rpc_report_error("preflight apply", Some(&self.base), e))?;
        self.actions = actions;
        self.actions_ready = true;
        self.stream_performance = RemoteStreamProfile::default();
        Ok(())
    }

    fn save_state_as(&self, strong: bool, clear_marker: bool) -> Result<(), RPCError> {
        let remote_state = self.initialized_remote_state("save state")?;
        self.accepted_actions("save state")?;
        self.save_locked_snapshot("save remote state", &remote_state, strong)?;
        if clear_marker {
            sync::finish_apply_attempt(&remote_state)
                .map_err(|e| rpc_report_error("finish apply recovery", Some(&remote_state), e))?;
        }
        Ok(())
    }

    fn commit_staged_apply_inner(
        &mut self,
        attempt_id: String,
    ) -> Result<sync::StagedCommitProfile, RPCError> {
        let state = self.staged_apply.take().ok_or_else(|| {
            rpc_error(
                "commit staged apply",
                None,
                "no staged apply attempt is active",
            )
        })?;
        let (state_path, prepared) = match state {
            StagedApplyState::Prepared {
                attempt_id: active_id,
                state_path,
                prepared,
            } if active_id == attempt_id => (state_path, prepared),
            other => {
                self.staged_apply = Some(other);
                return Err(rpc_error(
                    "commit staged apply",
                    None,
                    "staged apply attempt ID mismatch or attempt is not prepared",
                ));
            }
        };
        self.staged_apply = Some(StagedApplyState::Committing {
            attempt_id: attempt_id.clone(),
            state_path: state_path.clone(),
        });
        match prepared.commit_profiled() {
            Ok((all_old, profile)) => {
                self.all_old = all_old;
                self.staged_apply = Some(StagedApplyState::Committed {
                    attempt_id,
                    state_path,
                    state_save_started: false,
                    state_saved: false,
                });
                Ok(profile)
            }
            Err(error) => Err(rpc_report_error(
                "commit staged apply",
                Some(&state_path),
                error,
            )),
        }
    }

    fn finish_staged_prepare_inner(
        &mut self,
        stream_id: ApplyStreamId,
        attempt_id: String,
    ) -> Result<
        (
            sync::PreparedApplyReport,
            sync::StagedMarkerLifecycleProfile,
        ),
        RPCError,
    > {
        let state_path = match &self.staged_apply {
            Some(StagedApplyState::Preparing {
                attempt_id: active_id,
                state_path,
                stream_id: Some(active_stream),
            }) if active_id == &attempt_id && active_stream == &stream_id => state_path.clone(),
            Some(StagedApplyState::Preparing {
                attempt_id: active_id,
                ..
            }) => {
                return Err(rpc_error(
                    "finish staged prepare",
                    None,
                    format!(
                        "staged apply attempt or stream mismatch; active attempt is {active_id}"
                    ),
                ));
            }
            _ => {
                return Err(rpc_error(
                    "finish staged prepare",
                    None,
                    "staged apply attempt is not preparing",
                ));
            }
        };
        let stream = self.apply_streams.remove(&stream_id).ok_or_else(|| {
            rpc_error(
                "finish staged prepare",
                Some(&state_path),
                "staged apply stream does not exist",
            )
        })?;
        let ApplyStream::Staged(applier) = stream else {
            self.apply_streams.insert(stream_id, stream);
            return Err(rpc_error(
                "finish staged prepare",
                Some(&state_path),
                "apply stream is not staged",
            ));
        };
        self.staged_apply = Some(StagedApplyState::Preparing {
            attempt_id: attempt_id.clone(),
            state_path: state_path.clone(),
            stream_id: None,
        });
        let (prepared, profile) = applier
            .finish_preparation_profiled()
            .map_err(|e| rpc_report_error("finish staged preparation", Some(&state_path), e))?;
        let report = prepared.report();
        self.staged_apply = Some(StagedApplyState::Prepared {
            attempt_id,
            state_path,
            prepared,
        });
        Ok((report, profile))
    }

    fn save_staged_state_pending_inner(
        &mut self,
        attempt_id: String,
        strong: bool,
    ) -> Result<sync::StagedMarkerLifecycleProfile, RPCError> {
        let (state_path, state_save_started, state_saved) = match &self.staged_apply {
            Some(StagedApplyState::Committed {
                attempt_id: active_id,
                state_path,
                state_save_started,
                state_saved,
            }) if active_id == &attempt_id => {
                (state_path.clone(), *state_save_started, *state_saved)
            }
            _ => {
                return Err(rpc_error(
                    "save staged state",
                    None,
                    "staged apply attempt ID mismatch or attempt is not committed",
                ));
            }
        };
        if state_saved {
            return Ok(sync::StagedMarkerLifecycleProfile::default());
        }
        let mut profile = sync::StagedMarkerLifecycleProfile::default();
        if !state_save_started {
            profile = sync::mark_staged_apply_attempt_state_save_profiled(&state_path, &attempt_id)
                .map_err(|e| rpc_report_error("mark staged state save", Some(&state_path), e))?;
            if let Some(StagedApplyState::Committed {
                state_save_started, ..
            }) = &mut self.staged_apply
            {
                *state_save_started = true;
            }
        }
        self.save_locked_snapshot("save staged state", &state_path, strong)?;
        if let Some(StagedApplyState::Committed { state_saved, .. }) = &mut self.staged_apply {
            *state_saved = true;
        }
        Ok(profile)
    }

    fn complete_staged_apply_inner(
        &mut self,
        attempt_id: String,
    ) -> Result<sync::StagedMarkerLifecycleProfile, RPCError> {
        let state_path = match &self.staged_apply {
            Some(StagedApplyState::Committed {
                attempt_id: active_id,
                state_path,
                state_saved: true,
                ..
            }) if active_id == &attempt_id => state_path.clone(),
            _ => {
                return Err(rpc_error(
                    "complete staged apply",
                    None,
                    "staged apply attempt ID mismatch or state save is incomplete",
                ));
            }
        };
        let profile = sync::finish_staged_apply_attempt_profiled(&state_path, &attempt_id)
            .map_err(|e| rpc_report_error("complete staged apply", Some(&state_path), e))?;
        self.staged_apply = None;
        Ok(profile)
    }
}

fn rpc_error(operation: &str, path: Option<&Path>, error: impl std::fmt::Debug) -> RPCError {
    RPCError::new(
        RPCErrorKind::Other,
        StructuredSyncError::remote(operation, path.map(Path::to_path_buf), error).to_string(),
    )
}

fn rpc_report_error(operation: &str, path: Option<&Path>, error: Report) -> RPCError {
    RPCError::new(
        RPCErrorKind::Other,
        StructuredSyncError::from_report("remote", operation, path.map(Path::to_path_buf), error)
            .to_string(),
    )
}

fn clamp_rpc_limit(requested: u32, max: usize) -> usize {
    requested.clamp(1, max.min(u32::MAX as usize) as u32) as usize
}

fn validate_locations(locations: &Locations) -> Result<(), Report> {
    for location in locations {
        sync::validate_scan_path(location.path()).wrap_err_with(|| {
            format!("invalid scan location path {}", location.path().display())
        })?;
    }
    Ok(())
}

impl DuetServer for DuetServerImpl {
    fn set_base(&mut self, base: String) -> Result<(), RPCError> {
        self.check_no_staged_apply("set base")?;
        self.base = match crate::full(&base).and_then(|base| session::resolve_root(&base)) {
            Ok(s) => s,
            Err(e) => return Err(rpc_report_error("set base", Some(Path::new(&base)), e)),
        };
        self.reset_changes_context();
        self.session_id = None;
        log::debug!("Set base {}", self.base.display());
        Ok(())
    }

    fn set_actions(&mut self, actions: LegacyActions) -> Result<(), RPCError> {
        self.set_actions_internal(actions::from_legacy(actions))
    }

    fn changes(
        &mut self,
        path: PathBuf,
        locations: Locations,
        ignore: profile::Ignore,
        remote_id: String,
    ) -> Result<LegacyChanges, RPCError> {
        Ok(self
            .scan_changes(
                crate::scan::ScanScope::new(path, Vec::new()),
                locations,
                ignore,
                remote_id,
                false,
            )?
            .changes
            .changes
            .into_iter()
            .map(Into::into)
            .collect())
    }

    fn get_signatures(&self) -> Result<Vec<SignatureWithPath>, RPCError> {
        log::debug!("Getting signatures");
        let result = sync::get_signatures_with_config(
            &self.base,
            &self.actions,
            self.tuning.signature_window_config(),
        );
        match result {
            Ok(signatures) => Ok(signatures),
            Err(e) => Err(rpc_report_error("read signatures", Some(&self.base), e)),
        }
    }

    fn get_detailed_changes(
        &self,
        signatures: Vec<SignatureWithPath>,
    ) -> Result<Vec<sync::ChangeDetails>, RPCError> {
        log::debug!(
            "Getting detailed changes for {} signatures",
            signatures.len()
        );
        let result = sync::get_detailed_changes(&self.base, &self.actions, &signatures);
        match result {
            Ok(details) => Ok(details),
            Err(e) => Err(rpc_report_error(
                "read detailed changes",
                Some(&self.base),
                e,
            )),
        }
    }

    fn apply_detailed_changes(&mut self, details: Vec<ChangeDetails>) -> Result<(), RPCError> {
        log::debug!("Appling detailed changes, with {} details", details.len());
        let remote_state = self.initialized_remote_state("apply details")?;
        self.accepted_actions("apply details")?;
        sync::preflight_apply_with_policy(
            &self.base,
            &self.actions,
            self.scan_policy.as_ref(),
            self.apply_options,
        )
        .map_err(|e| rpc_report_error("preflight apply details", Some(&self.base), e))?;
        sync::start_apply_attempt(
            "remote",
            &remote_state,
            &self.base,
            &self.actions,
            self.apply_attempt_id(),
        )
        .map_err(|e| rpc_report_error("start apply recovery", Some(&remote_state), e))?;
        let result = sync::apply_detailed_changes_with_policy(
            &self.base,
            &self.actions,
            &details,
            &mut self.all_old,
            Some(&remote_state),
            self.scan_policy.as_ref(),
            self.apply_options,
        );
        match result {
            Ok(()) => {
                sync::mark_apply_attempt_state_save(
                    "remote",
                    &remote_state,
                    &self.base,
                    &self.actions,
                    self.apply_attempt_id(),
                )
                .map_err(|e| {
                    rpc_report_error("mark apply recovery state-save", Some(&remote_state), e)
                })?;
                Ok(())
            }
            Err(e) => Err(rpc_report_error("apply details", Some(&self.base), e)),
        }
    }

    fn save_state(&self) -> Result<(), RPCError> {
        self.save_state_as(false, true)
    }

    fn set_remote_state_dir(&mut self, remote_state_dir: PathBuf) -> Result<(), RPCError> {
        self.check_no_staged_apply("set remote state dir")?;
        log::debug!("Set remote state dir {}", remote_state_dir.display());
        self.remote_state_dir = remote_state_dir;
        self.reset_changes_context();
        self.session_id = None;
        Ok(())
    }

    fn server_info(&self) -> Result<ServerInfo, RPCError> {
        Ok(ServerInfo {
            protocol_version: PROTOCOL_VERSION,
            duet_version: built_info::PKG_VERSION.to_string(),
            capabilities: client_capabilities()
                .iter()
                .map(|c| c.to_string())
                .collect(),
        })
    }

    fn begin_detail_stream(
        &mut self,
        signatures: Vec<SignatureWithPath>,
        max_chunk_bytes: u32,
    ) -> Result<DetailStreamId, RPCError> {
        let id = self.next_detail_stream_id();
        let max_chunk_bytes = clamp_rpc_limit(max_chunk_bytes, self.tuning.detail_chunk_bytes());
        sync::validate_actions(&self.actions)
            .map_err(|e| rpc_report_error("validate detail stream actions", Some(&self.base), e))?;
        let producer = sync::DetailProducer::new(
            self.base.clone(),
            self.actions.clone(),
            signatures,
            max_chunk_bytes,
        );
        self.detail_streams.insert(id, producer);
        Ok(id)
    }

    fn next_detail_chunk(
        &mut self,
        stream_id: DetailStreamId,
    ) -> Result<Option<DetailFrame>, RPCError> {
        let producer = self
            .detail_streams
            .get_mut(&stream_id)
            .ok_or_else(|| RPCError::new(RPCErrorKind::Other, "detail stream does not exist"))?;
        match producer.next_frame() {
            Ok(frame) => {
                if frame.is_none() {
                    self.detail_streams.remove(&stream_id);
                }
                Ok(frame)
            }
            Err(e) => Err(rpc_report_error("read detail stream", Some(&self.base), e)),
        }
    }

    fn end_detail_stream(&mut self, stream_id: DetailStreamId) -> Result<(), RPCError> {
        self.detail_streams.remove(&stream_id);
        Ok(())
    }

    fn begin_apply_stream(&mut self) -> Result<ApplyStreamId, RPCError> {
        let remote_state = self.initialized_remote_state("begin apply stream")?;
        self.accepted_actions("begin apply stream")?;
        sync::preflight_apply_with_policy(
            &self.base,
            &self.actions,
            self.scan_policy.as_ref(),
            self.apply_options,
        )
        .map_err(|e| rpc_report_error("preflight apply stream", Some(&self.base), e))?;
        sync::start_apply_attempt(
            "remote",
            &remote_state,
            &self.base,
            &self.actions,
            self.apply_attempt_id(),
        )
        .map_err(|e| rpc_report_error("start apply recovery", Some(&remote_state), e))?;
        let id = self.next_apply_stream_id();
        let applier = sync::DetailApplier::new_with_attempt_and_policy(
            self.base.clone(),
            self.actions.clone(),
            self.all_old.clone(),
            Some(remote_state.clone()),
            self.scan_policy.clone(),
            self.apply_options,
        );
        self.apply_streams.insert(id, ApplyStream::Legacy(applier));
        Ok(id)
    }

    fn apply_detail_chunk(
        &mut self,
        stream_id: ApplyStreamId,
        frame: DetailFrame,
    ) -> Result<(), RPCError> {
        let base = self.base.clone();
        let applier = self
            .apply_streams
            .get_mut(&stream_id)
            .ok_or_else(|| RPCError::new(RPCErrorKind::Other, "apply stream does not exist"))?;
        applier
            .applier_mut()
            .apply_frame(frame)
            .map_err(|e| rpc_report_error("apply detail stream", Some(&base), e))
    }

    fn finish_apply_stream(&mut self, stream_id: ApplyStreamId) -> Result<(), RPCError> {
        let start = Instant::now();
        if matches!(
            self.apply_streams.get(&stream_id),
            Some(ApplyStream::Staged(_))
        ) {
            return Err(RPCError::new(
                RPCErrorKind::Other,
                "staged apply stream must use finish_staged_prepare",
            ));
        }
        let applier = self
            .apply_streams
            .remove(&stream_id)
            .ok_or_else(|| RPCError::new(RPCErrorKind::Other, "apply stream does not exist"))?;
        let ApplyStream::Legacy(applier) = applier else {
            unreachable!();
        };
        self.all_old = applier
            .finish()
            .map_err(|e| rpc_report_error("finish apply stream", Some(&self.base), e))?;
        let remote_state = profile::remote_state_in(&self.remote_state_dir, &self.remote_id);
        sync::mark_apply_attempt_state_save(
            "remote",
            &remote_state,
            &self.base,
            &self.actions,
            self.apply_attempt_id(),
        )
        .map_err(|e| rpc_report_error("mark apply recovery state-save", Some(&remote_state), e))?;
        self.stream_performance.apply_finish_ms += duration_ms(start.elapsed());
        Ok(())
    }

    fn next_detail_chunks(
        &mut self,
        stream_id: DetailStreamId,
        max_frames: u32,
        max_payload_bytes: u32,
    ) -> Result<Vec<DetailFrame>, RPCError> {
        let start = Instant::now();
        let max_frames = clamp_rpc_limit(max_frames, self.tuning.detail_batch_frames());
        let max_payload_bytes =
            clamp_rpc_limit(max_payload_bytes, self.tuning.detail_batch_payload_bytes());
        let result = {
            let producer = self.detail_streams.get_mut(&stream_id).ok_or_else(|| {
                RPCError::new(RPCErrorKind::Other, "detail stream does not exist")
            })?;
            producer.next_frames(max_frames, max_payload_bytes)
        };
        match result {
            Ok(frames) => {
                self.stream_performance.detail_generate_ms += duration_ms(start.elapsed());
                self.stream_performance.detail_batches += 1;
                self.stream_performance
                    .detail_transfer
                    .record_batch(&frames);
                if frames.is_empty() {
                    self.detail_streams.remove(&stream_id);
                }
                Ok(frames)
            }
            Err(e) => Err(rpc_report_error("read detail stream", Some(&self.base), e)),
        }
    }

    fn apply_detail_chunks(
        &mut self,
        stream_id: ApplyStreamId,
        frames: Vec<DetailFrame>,
    ) -> Result<(), RPCError> {
        let base = self.base.clone();
        self.stream_performance.apply_batches += 1;
        self.stream_performance.apply_transfer.record_batch(&frames);
        let start = Instant::now();
        let applier = self
            .apply_streams
            .get_mut(&stream_id)
            .ok_or_else(|| RPCError::new(RPCErrorKind::Other, "apply stream does not exist"))?;
        for frame in frames {
            applier
                .applier_mut()
                .apply_frame(frame)
                .map_err(|e| rpc_report_error("apply detail stream", Some(&base), e))?;
        }
        self.stream_performance.apply_frames_ms += duration_ms(start.elapsed());
        Ok(())
    }

    fn prepare_apply_attempt(&mut self) -> Result<(), RPCError> {
        let remote_state = self.initialized_remote_state("prepare apply recovery")?;
        self.accepted_actions("prepare apply recovery")?;
        sync::start_apply_attempt("remote", &remote_state, &self.base, &self.actions, None)
            .map_err(|e| rpc_report_error("prepare apply recovery", Some(&remote_state), e))?;
        self.apply_attempt_id = None;
        Ok(())
    }

    fn prepare_apply_attempt_with_id(&mut self, attempt_id: String) -> Result<(), RPCError> {
        if attempt_id.is_empty() {
            return Err(rpc_error(
                "prepare apply recovery",
                None,
                "apply attempt id is empty",
            ));
        }
        let remote_state = self.initialized_remote_state("prepare apply recovery")?;
        self.accepted_actions("prepare apply recovery")?;
        sync::start_apply_attempt(
            "remote",
            &remote_state,
            &self.base,
            &self.actions,
            Some(attempt_id.as_str()),
        )
        .map_err(|e| rpc_report_error("prepare apply recovery", Some(&remote_state), e))?;
        self.apply_attempt_id = Some(attempt_id);
        Ok(())
    }

    fn negotiate_sync_tuning(
        &mut self,
        request: sync::SyncTuningRequest,
    ) -> Result<sync::SyncTuning, RPCError> {
        let tuning = sync::SyncTuning::preferred_with_env().negotiate(request.preferred);
        self.tuning = tuning;
        Ok(tuning)
    }

    fn stream_performance(&self) -> Result<RemoteStreamProfile, RPCError> {
        Ok(self.stream_performance.clone())
    }

    fn apply_file_byte_chunk(
        &mut self,
        stream_id: ApplyStreamId,
        chunk: sync::FileByteChunk,
    ) -> Result<(), RPCError> {
        let base = self.base.clone();
        self.stream_performance.apply_batches += 1;
        self.stream_performance
            .apply_transfer
            .record_file_byte_chunk(chunk.len() as u64);
        let start = Instant::now();
        let applier = self
            .apply_streams
            .get_mut(&stream_id)
            .ok_or_else(|| RPCError::new(RPCErrorKind::Other, "apply stream does not exist"))?;
        applier
            .applier_mut()
            .apply_file_byte_chunk(chunk)
            .map_err(|e| rpc_report_error("apply file byte stream", Some(&base), e))?;
        self.stream_performance.apply_frames_ms += duration_ms(start.elapsed());
        Ok(())
    }

    fn select_remote_state_id(
        &self,
        stable_id: String,
        legacy_id: Option<String>,
    ) -> Result<String, RPCError> {
        profile::validate_remote_state_id(&stable_id)
            .map_err(|e| RPCError::new(RPCErrorKind::Other, e.to_string()))?;
        if let Some(legacy_id) = legacy_id {
            profile::validate_remote_state_id(&legacy_id)
                .map_err(|e| RPCError::new(RPCErrorKind::Other, e.to_string()))?;
            let stable_state = profile::remote_state_in(&self.remote_state_dir, &stable_id);
            let legacy_state = profile::remote_state_in(&self.remote_state_dir, &legacy_id);
            let state_exists = |path: &Path| {
                path.try_exists()
                    .map_err(|e| rpc_error("select remote state", Some(path), e))
            };
            if !state_exists(&stable_state)? && state_exists(&legacy_state)? {
                return Ok(legacy_id);
            }
        }
        Ok(stable_id)
    }

    fn set_apply_options(&mut self, options: sync::ApplyOptions) -> Result<(), RPCError> {
        self.apply_options = options;
        Ok(())
    }

    fn set_prune_patterns(&mut self, prune: profile::Prune) -> Result<(), RPCError> {
        self.prune = prune;
        if let Some(scan_policy) = &mut self.scan_policy {
            scan_policy.prune = self.prune.clone();
        }
        Ok(())
    }

    fn preflight_apply_report(
        &self,
        actions: LegacyActions,
        options: sync::ApplyOptions,
    ) -> Result<sync::ApplyPreflightReport, RPCError> {
        let actions = actions::from_legacy(actions);
        let remote_state = self.initialized_remote_state("preflight report")?;
        sync::preflight_state_save(&remote_state)
            .map_err(|e| rpc_report_error("preflight state save", Some(&remote_state), e))?;
        sync::validate_actions(&actions)
            .map_err(|e| rpc_report_error("validate actions", Some(&self.base), e))?;
        sync::preflight_apply_report(&self.base, &actions, self.scan_policy.as_ref(), options)
            .map_err(|e| rpc_report_error("preflight report", Some(&self.base), e))
    }

    fn preflight_apply(
        &self,
        actions: LegacyActions,
        options: sync::ApplyOptions,
    ) -> Result<(), RPCError> {
        let actions = actions::from_legacy(actions);
        let remote_state = self.initialized_remote_state("preflight apply")?;
        sync::preflight_state_save(&remote_state)
            .map_err(|e| rpc_report_error("preflight state save", Some(&remote_state), e))?;
        sync::validate_actions(&actions)
            .map_err(|e| rpc_report_error("validate actions", Some(&self.base), e))?;
        sync::preflight_apply_with_policy(&self.base, &actions, self.scan_policy.as_ref(), options)
            .map_err(|e| rpc_report_error("preflight apply", Some(&self.base), e))
    }

    fn describe_apply_attempt(&mut self, remote_id: String) -> Result<Option<String>, RPCError> {
        let remote_state = self.remote_state_for_id(&remote_id)?;
        let _lock = self.lock_for_recovery(&remote_state)?;
        sync::describe_apply_attempt(&remote_state)
            .map_err(|e| rpc_report_error("describe recovery marker", Some(&remote_state), e))
    }

    fn clear_apply_attempt(&mut self, remote_id: String) -> Result<(), RPCError> {
        let remote_state = self.remote_state_for_id(&remote_id)?;
        let _lock = self.lock_for_recovery(&remote_state)?;
        sync::clear_apply_attempt(&remote_state)
            .map_err(|e| rpc_report_error("clear recovery marker", Some(&remote_state), e))
    }

    fn removal_blocker_report(
        &self,
        actions: LegacyActions,
        options: sync::ApplyOptions,
    ) -> Result<sync::ApplyPreflightReport, RPCError> {
        let actions = actions::from_legacy(actions);
        self.initialized_remote_state("removal blocker report")?;
        sync::validate_actions(&actions)
            .map_err(|e| rpc_report_error("validate actions", Some(&self.base), e))?;
        sync::preflight_apply_report(&self.base, &actions, self.scan_policy.as_ref(), options)
            .map_err(|e| rpc_report_error("removal blocker report", Some(&self.base), e))
    }

    fn changes_v2(
        &mut self,
        path: PathBuf,
        locations: Locations,
        ignore: profile::Ignore,
        remote_id: String,
    ) -> Result<ChangesV2, RPCError> {
        self.scan_changes(
            crate::scan::ScanScope::new(path, Vec::new()),
            locations,
            ignore,
            remote_id,
            true,
        )
        .map(|scan| scan.changes)
    }

    fn set_actions_v2(&mut self, actions: Actions) -> Result<(), RPCError> {
        sync::validate_strong_actions(&actions)
            .map_err(|e| rpc_report_error("validate strong actions", Some(&self.base), e))?;
        self.set_actions_internal(actions)
    }

    fn preflight_apply_report_v2(
        &self,
        actions: Actions,
        options: sync::ApplyOptions,
    ) -> Result<sync::ApplyPreflightReport, RPCError> {
        sync::validate_strong_actions(&actions)
            .map_err(|e| rpc_report_error("validate strong actions", Some(&self.base), e))?;
        let remote_state = self.initialized_remote_state("preflight report")?;
        sync::preflight_state_save(&remote_state)
            .map_err(|e| rpc_report_error("preflight state save", Some(&remote_state), e))?;
        sync::validate_actions(&actions)
            .map_err(|e| rpc_report_error("validate actions", Some(&self.base), e))?;
        sync::preflight_apply_report(&self.base, &actions, self.scan_policy.as_ref(), options)
            .map_err(|e| rpc_report_error("preflight report", Some(&self.base), e))
    }

    fn preflight_apply_v2(
        &self,
        actions: Actions,
        options: sync::ApplyOptions,
    ) -> Result<(), RPCError> {
        sync::validate_strong_actions(&actions)
            .map_err(|e| rpc_report_error("validate strong actions", Some(&self.base), e))?;
        let remote_state = self.initialized_remote_state("preflight apply")?;
        sync::preflight_state_save(&remote_state)
            .map_err(|e| rpc_report_error("preflight state save", Some(&remote_state), e))?;
        sync::validate_actions(&actions)
            .map_err(|e| rpc_report_error("validate actions", Some(&self.base), e))?;
        sync::preflight_apply_with_policy(&self.base, &actions, self.scan_policy.as_ref(), options)
            .map_err(|e| rpc_report_error("preflight apply", Some(&self.base), e))
    }

    fn removal_blocker_report_v2(
        &self,
        actions: Actions,
        options: sync::ApplyOptions,
    ) -> Result<sync::ApplyPreflightReport, RPCError> {
        sync::validate_strong_actions(&actions)
            .map_err(|e| rpc_report_error("validate strong actions", Some(&self.base), e))?;
        self.initialized_remote_state("removal blocker report")?;
        sync::validate_actions(&actions)
            .map_err(|e| rpc_report_error("validate actions", Some(&self.base), e))?;
        sync::preflight_apply_report(&self.base, &actions, self.scan_policy.as_ref(), options)
            .map_err(|e| rpc_report_error("removal blocker report", Some(&self.base), e))
    }

    fn save_state_v2(&self) -> Result<(), RPCError> {
        self.save_state_as(true, true)
    }

    fn prepare_migration_v2(&mut self) -> Result<(), RPCError> {
        self.initialized_remote_state("prepare strong digest migration")?;
        crate::state::replace_scope(&mut self.all_old, &self.scope, &self.current_scan);
        Ok(())
    }

    fn save_state_pending(&self, strong: bool) -> Result<(), RPCError> {
        self.save_state_as(strong, false)
    }

    fn begin_staged_apply(&mut self, attempt_id: String) -> Result<ApplyStreamId, RPCError> {
        if attempt_id.is_empty() || attempt_id.contains(['\n', '\r']) {
            return Err(rpc_error(
                "begin staged apply",
                None,
                "staged apply attempt ID must be non-empty and single-line",
            ));
        }
        let remote_state = self.initialized_remote_state("begin staged apply")?;
        self.accepted_actions("begin staged apply")?;
        self.check_no_staged_apply("begin staged apply")?;
        sync::validate_actions(&self.actions)
            .map_err(|e| rpc_report_error("validate staged actions", Some(&self.base), e))?;
        sync::preflight_apply_with_policy(
            &self.base,
            &self.actions,
            self.scan_policy.as_ref(),
            self.apply_options,
        )
        .map_err(|e| rpc_report_error("preflight staged apply", Some(&self.base), e))?;
        sync::start_staged_apply_attempt(
            "remote",
            &remote_state,
            &self.base,
            &self.actions,
            &attempt_id,
        )
        .map_err(|e| rpc_report_error("start staged apply", Some(&remote_state), e))?;

        let id = self.next_apply_stream_id();
        let applier = if let Some(staging_policy) = self.staging_policy {
            sync::DetailApplier::new_capacity_aware_staged_with_attempt_and_policy(
                self.base.clone(),
                self.actions.clone(),
                self.all_old.clone(),
                remote_state.clone(),
                attempt_id.clone(),
                self.scan_policy.clone(),
                self.apply_options,
                staging_policy,
                self.planned_hard_links.clone(),
            )
        } else {
            // Existing staged-apply clients predate policy negotiation. Preserve their
            // behavior rather than silently imposing this version's default reserve.
            sync::DetailApplier::new_staged_with_attempt_and_policy(
                self.base.clone(),
                self.actions.clone(),
                self.all_old.clone(),
                remote_state.clone(),
                attempt_id.clone(),
                self.scan_policy.clone(),
                self.apply_options,
            )
        };
        self.apply_streams.insert(id, ApplyStream::Staged(applier));
        self.staged_apply = Some(StagedApplyState::Preparing {
            attempt_id,
            state_path: remote_state,
            stream_id: Some(id),
        });
        Ok(id)
    }

    fn finish_staged_prepare(
        &mut self,
        stream_id: ApplyStreamId,
        attempt_id: String,
    ) -> Result<sync::PreparedApplyReport, RPCError> {
        self.finish_staged_prepare_inner(stream_id, attempt_id)
            .map(|(report, _)| report)
    }

    fn abort_staged_apply(&mut self, attempt_id: String) -> Result<(), RPCError> {
        let state = self.staged_apply.take().ok_or_else(|| {
            rpc_error(
                "abort staged apply",
                None,
                "no staged apply attempt is active",
            )
        })?;
        match state {
            StagedApplyState::Preparing {
                attempt_id: active_id,
                state_path,
                stream_id,
            } if active_id == attempt_id => {
                if let Some(stream_id) = stream_id {
                    self.apply_streams.remove(&stream_id);
                }
                if let Err(error) = sync::abort_staged_apply_attempt(&state_path, &attempt_id) {
                    self.staged_apply = Some(StagedApplyState::Preparing {
                        attempt_id,
                        state_path: state_path.clone(),
                        stream_id: None,
                    });
                    return Err(rpc_report_error(
                        "abort staged apply",
                        Some(&state_path),
                        error,
                    ));
                }
                self.staged_apply = Some(StagedApplyState::Aborted {
                    attempt_id,
                    state_path,
                });
                Ok(())
            }
            StagedApplyState::Prepared {
                attempt_id: active_id,
                state_path,
                prepared,
            } if active_id == attempt_id => {
                if let Err(error) = prepared.abort() {
                    self.staged_apply = Some(StagedApplyState::Preparing {
                        attempt_id,
                        state_path: state_path.clone(),
                        stream_id: None,
                    });
                    return Err(rpc_report_error(
                        "abort staged apply",
                        Some(&state_path),
                        error,
                    ));
                }
                self.staged_apply = Some(StagedApplyState::Aborted {
                    attempt_id,
                    state_path,
                });
                Ok(())
            }
            StagedApplyState::Aborted {
                attempt_id: active_id,
                state_path,
            } if active_id == attempt_id => {
                let marker = sync::describe_apply_attempt(&state_path).map_err(|e| {
                    rpc_report_error("check aborted staged apply", Some(&state_path), e)
                })?;
                self.staged_apply = Some(StagedApplyState::Aborted {
                    attempt_id,
                    state_path: state_path.clone(),
                });
                if marker.is_some() {
                    Err(rpc_error(
                        "abort staged apply",
                        Some(&state_path),
                        "aborted staged apply still has a recovery marker",
                    ))
                } else {
                    Ok(())
                }
            }
            StagedApplyState::Committing {
                attempt_id: active_id,
                state_path,
            } => {
                self.staged_apply = Some(StagedApplyState::Committing {
                    attempt_id: active_id,
                    state_path: state_path.clone(),
                });
                Err(rpc_error(
                    "abort staged apply",
                    Some(&state_path),
                    "cannot abort a staged apply after commit starts",
                ))
            }
            other => {
                self.staged_apply = Some(other);
                Err(rpc_error(
                    "abort staged apply",
                    None,
                    "staged apply attempt ID mismatch or commit has started",
                ))
            }
        }
    }

    fn commit_staged_apply(&mut self, attempt_id: String) -> Result<(), RPCError> {
        self.commit_staged_apply_inner(attempt_id).map(|_| ())
    }

    fn validate_staged_apply(&self, attempt_id: String) -> Result<(), RPCError> {
        let (state_path, prepared) = match &self.staged_apply {
            Some(StagedApplyState::Prepared {
                attempt_id: active_id,
                state_path,
                prepared,
            }) if active_id == &attempt_id => (state_path, prepared),
            _ => {
                return Err(rpc_error(
                    "validate staged apply",
                    None,
                    "staged apply attempt ID mismatch or attempt is not prepared",
                ));
            }
        };
        prepared
            .validate_commit()
            .map_err(|e| rpc_report_error("validate staged apply", Some(state_path), e))
    }

    fn validate_staged_apply_receipted(&mut self, attempt_id: String) -> Result<(), RPCError> {
        let (state_path, prepared) = match &mut self.staged_apply {
            Some(StagedApplyState::Prepared {
                attempt_id: active_id,
                state_path,
                prepared,
            }) if active_id == &attempt_id => (state_path, prepared),
            _ => {
                return Err(rpc_error(
                    "validate staged apply",
                    None,
                    "staged apply attempt ID mismatch or attempt is not prepared",
                ));
            }
        };
        prepared
            .validate_commit_receipted()
            .map_err(|e| rpc_report_error("validate staged apply", Some(state_path), e))
    }

    fn commit_staged_apply_profiled(
        &mut self,
        attempt_id: String,
    ) -> Result<sync::StagedCommitProfile, RPCError> {
        self.commit_staged_apply_inner(attempt_id)
    }

    fn save_staged_state_pending(
        &mut self,
        attempt_id: String,
        strong: bool,
    ) -> Result<(), RPCError> {
        self.save_staged_state_pending_inner(attempt_id, strong)
            .map(|_| ())
    }

    fn complete_staged_apply(&mut self, attempt_id: String) -> Result<(), RPCError> {
        self.complete_staged_apply_inner(attempt_id).map(|_| ())
    }

    fn staging_filesystem_info(&self) -> Result<sync::StagingFilesystemInfo, RPCError> {
        if self.base.as_os_str().is_empty() {
            return Err(rpc_error(
                "report staging filesystem capacity",
                None,
                "synchronization base is not initialized",
            ));
        }
        sync::staging_filesystem_info_with_clone_probe(&self.base).map_err(|error| {
            rpc_report_error(
                "report staging filesystem capacity",
                Some(&self.base),
                error,
            )
        })
    }

    fn set_staging_policy(&mut self, policy: sync::StagingPolicy) -> Result<(), RPCError> {
        self.staging_policy = Some(policy);
        Ok(())
    }

    fn changes_scope(
        &mut self,
        scope: crate::scan::ScanScope,
        locations: Locations,
        ignore: profile::Ignore,
        remote_id: String,
        strong: bool,
    ) -> Result<ChangesV2, RPCError> {
        self.scan_changes(scope, locations, ignore, remote_id, strong)
            .map(|scan| scan.changes)
    }

    fn finish_staged_prepare_profiled(
        &mut self,
        stream_id: ApplyStreamId,
        attempt_id: String,
    ) -> Result<
        (
            sync::PreparedApplyReport,
            sync::StagedMarkerLifecycleProfile,
        ),
        RPCError,
    > {
        self.finish_staged_prepare_inner(stream_id, attempt_id)
    }

    fn save_staged_state_pending_profiled(
        &mut self,
        attempt_id: String,
        strong: bool,
    ) -> Result<sync::StagedMarkerLifecycleProfile, RPCError> {
        self.save_staged_state_pending_inner(attempt_id, strong)
    }

    fn complete_staged_apply_profiled(
        &mut self,
        attempt_id: String,
    ) -> Result<sync::StagedMarkerLifecycleProfile, RPCError> {
        self.complete_staged_apply_inner(attempt_id)
    }

    fn begin_state_session(
        &mut self,
        remote_id: String,
        mountpoints: Vec<PathBuf>,
    ) -> Result<StateSession, RPCError> {
        self.check_no_staged_apply("begin state session")?;
        self.reset_changes_context();
        self.session_id = None;
        let remote_state = self.remote_state_for_id(&remote_id)?;
        self.lock_state(&remote_state)?;
        sync::check_apply_attempt_clear(&remote_state)
            .map_err(|e| rpc_report_error("check apply recovery", Some(&remote_state), e))?;
        let session = StateSession::open(&remote_state, &self.base, &mountpoints)
            .map_err(|e| rpc_report_error("open remote state", Some(&remote_state), e))?;
        self.session_id = Some(remote_id);
        Ok(session)
    }

    fn session_changes(
        &mut self,
        scope: crate::scan::ScanScope,
        locations: Locations,
        ignore: profile::Ignore,
    ) -> Result<SessionChanges, RPCError> {
        let remote_id = self
            .session_id
            .clone()
            .ok_or_else(|| rpc_error("scan changes", None, "no state session has been started"))?;
        self.scan_changes(scope, locations, ignore, remote_id, true)
    }

    fn set_state_generation(&mut self, generation: PairGeneration) -> Result<(), RPCError> {
        self.initialized_remote_state("set snapshot generation")?;
        self.generation = Some(generation);
        Ok(())
    }

    fn save_unchanged_state(&mut self) -> Result<(), RPCError> {
        let remote_state = self.initialized_remote_state("save unchanged state")?;
        self.check_no_staged_apply("save unchanged state")?;
        if self.actions_ready {
            return Err(rpc_error(
                "save unchanged state",
                Some(&remote_state),
                "changes are being applied",
            ));
        }
        self.save_locked_snapshot("save unchanged state", &remote_state, true)
    }

    fn preflight_state_save(&self) -> Result<(), RPCError> {
        let remote_state = self.initialized_remote_state("preflight state save")?;
        sync::preflight_state_save(&remote_state)
            .map_err(|e| rpc_report_error("preflight state save", Some(&remote_state), e))
    }

    fn hard_linked_files(&mut self, paths: Vec<PathBuf>) -> Result<HashSet<PathBuf>, RPCError> {
        if self.base.as_os_str().is_empty() {
            return Err(rpc_error(
                "find hard-linked files",
                None,
                "synchronization base is not initialized",
            ));
        }
        let linked = sync::hard_linked_files(&self.base, paths)
            .map_err(|e| rpc_report_error("find hard-linked files", Some(&self.base), e))?;
        self.planned_hard_links = Some(linked.clone());
        Ok(linked)
    }
}

fn acquire_state_lock(state: &Path) -> Result<StateLock, RPCError> {
    StateLock::acquire(state).map_err(|e| rpc_report_error("lock remote state", Some(state), e))
}

pub async fn server() -> Result<()> {
    let log_path = if let Some(path) = std::env::var_os(SERVER_LOG_ENV) {
        PathBuf::from(path)
    } else {
        let default_log = "~/.config/duet/remote.log".to_string();
        crate::full(&default_log).map_err(|e| {
            eyre!(
                "{}",
                sync_error::render_report(
                    "setup",
                    "resolve remote server log",
                    Some(PathBuf::from(default_log)),
                    e,
                )
            )
        })?
    };
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            eyre!(
                "{}",
                sync_error::render_error(
                    "setup",
                    "create remote server log directory",
                    Some(parent.to_path_buf()),
                    e,
                )
            )
        })?;
    }
    use log::LevelFilter;
    simple_logging::log_to_file(&log_path, LevelFilter::Debug).map_err(|e| {
        eyre!(
            "{}",
            sync_error::render_error("setup", "open remote server log", Some(log_path.clone()), e,)
        )
    })?;

    let stdin = io::stdin();
    let stdout = io::stdout();

    let stdio = ReadWrite::new(stdin, stdout);

    log::debug!("in server()");

    let server_impl = DuetServerImpl::new().map_err(|e| {
        eyre!(
            "{}",
            sync_error::render_report("setup", "initialize remote server", None, e)
        )
    })?;

    tokio::task::spawn_blocking(move || {
        let mut serve = DuetServerRPCServer::new(server_impl, BincodeTransport::new(stdio));
        if let Err(e) = serve.serve() {
            if e.kind != RPCErrorKind::TransportEOF {
                log::error!("RPC server stopped with error: {:?}", e);
            }
        }
    })
    .await
    .map_err(|e| {
        eyre!(
            "{}",
            sync_error::render_error("setup", "run remote server task", None, e)
        )
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Action;
    use crate::scan::location::Location;
    use crate::scan::{self, Change};
    use crate::state::SnapshotFormat;
    use essrpc::RPCClient;
    use std::sync::{Arc, Mutex};

    struct RecordingTransport {
        calls: Arc<Mutex<Vec<(&'static str, u32)>>>,
    }

    impl RecordingTransport {
        fn new(calls: Arc<Mutex<Vec<(&'static str, u32)>>>) -> Self {
            Self { calls }
        }
    }

    impl essrpc::ClientTransport for RecordingTransport {
        type TXState = ();
        type FinalState = ();

        fn tx_begin_call(
            &mut self,
            method: essrpc::MethodId,
        ) -> std::result::Result<Self::TXState, RPCError> {
            self.calls.lock().unwrap().push((method.name, method.num));
            Ok(())
        }

        fn tx_add_param(
            &mut self,
            _name: &'static str,
            _value: impl serde::Serialize,
            _state: &mut Self::TXState,
        ) -> std::result::Result<(), RPCError> {
            Ok(())
        }

        fn tx_finalize(
            &mut self,
            _state: Self::TXState,
        ) -> std::result::Result<Self::FinalState, RPCError> {
            Ok(())
        }

        fn rx_response<T>(&mut self, _state: Self::FinalState) -> std::result::Result<T, RPCError>
        where
            for<'de> T: serde::Deserialize<'de>,
        {
            Err(RPCError::new(RPCErrorKind::Other, "recorded call"))
        }
    }

    fn test_generation() -> PairGeneration {
        PairGeneration {
            pair_id: "0123456789abcdef0123456789abcdef".to_string(),
            generation: 1,
        }
    }

    #[test]
    fn generated_rpc_method_ids_append_new_methods() {
        let calls = Arc::new(Mutex::new(Vec::new()));
        let mut client = DuetServerRPCClient::new(RecordingTransport::new(calls.clone()));

        assert!(client.prepare_apply_attempt().is_err());
        assert!(client
            .prepare_apply_attempt_with_id("attempt".to_string())
            .is_err());
        assert!(client
            .negotiate_sync_tuning(sync::SyncTuningRequest::preferred())
            .is_err());
        assert!(client.stream_performance().is_err());
        assert!(client
            .apply_file_byte_chunk(ApplyStreamId(1), sync::FileByteChunk::new(0, Vec::new()))
            .is_err());
        assert!(client
            .select_remote_state_id("stable".to_string(), Some("legacy".to_string()))
            .is_err());
        assert!(client
            .set_apply_options(sync::ApplyOptions::default())
            .is_err());
        assert!(client.set_prune_patterns(Vec::new()).is_err());
        assert!(client
            .preflight_apply_report(Vec::new(), sync::ApplyOptions::default())
            .is_err());
        assert!(client.describe_apply_attempt("remote".to_string()).is_err());
        assert!(client.clear_apply_attempt("remote".to_string()).is_err());
        assert!(client
            .preflight_apply(Vec::new(), sync::ApplyOptions::default())
            .is_err());
        assert!(client
            .removal_blocker_report(Vec::new(), sync::ApplyOptions::default())
            .is_err());
        assert!(client
            .changes_v2(PathBuf::new(), Vec::new(), Vec::new(), "id".into())
            .is_err());
        assert!(client.set_actions_v2(Vec::new()).is_err());
        assert!(client
            .preflight_apply_report_v2(Vec::new(), sync::ApplyOptions::default())
            .is_err());
        assert!(client
            .preflight_apply_v2(Vec::new(), sync::ApplyOptions::default())
            .is_err());
        assert!(client
            .removal_blocker_report_v2(Vec::new(), sync::ApplyOptions::default())
            .is_err());
        assert!(client.save_state_v2().is_err());
        assert!(client.prepare_migration_v2().is_err());
        assert!(client.save_state_pending(true).is_err());
        assert!(client.begin_staged_apply("attempt".to_string()).is_err());
        assert!(client
            .finish_staged_prepare(ApplyStreamId(1), "attempt".to_string())
            .is_err());
        assert!(client.abort_staged_apply("attempt".to_string()).is_err());
        assert!(client.commit_staged_apply("attempt".to_string()).is_err());
        assert!(client
            .save_staged_state_pending("attempt".to_string(), true)
            .is_err());
        assert!(client.complete_staged_apply("attempt".to_string()).is_err());
        assert!(client.validate_staged_apply("attempt".to_string()).is_err());
        assert!(client.staging_filesystem_info().is_err());
        assert!(client
            .set_staging_policy(sync::StagingPolicy::default())
            .is_err());
        assert!(client
            .changes_scope(
                crate::scan::ScanScope::default(),
                Vec::new(),
                Vec::new(),
                "id".into(),
                true,
            )
            .is_err());
        assert!(client
            .commit_staged_apply_profiled("attempt".to_string())
            .is_err());
        assert!(client
            .validate_staged_apply_receipted("attempt".to_string())
            .is_err());
        assert!(client
            .finish_staged_prepare_profiled(ApplyStreamId(1), "attempt".to_string())
            .is_err());
        assert!(client
            .save_staged_state_pending_profiled("attempt".to_string(), true)
            .is_err());
        assert!(client
            .complete_staged_apply_profiled("attempt".to_string())
            .is_err());
        assert!(client
            .begin_state_session("id".to_string(), Vec::new())
            .is_err());
        assert!(client
            .session_changes(crate::scan::ScanScope::default(), Vec::new(), Vec::new())
            .is_err());
        assert!(client.set_state_generation(test_generation()).is_err());
        assert!(client.save_unchanged_state().is_err());
        assert!(client.preflight_state_save().is_err());
        assert!(client.hard_linked_files(Vec::new()).is_err());

        assert_eq!(
            calls.lock().unwrap().as_slice(),
            &[
                ("prepare_apply_attempt", 17),
                ("prepare_apply_attempt_with_id", 18),
                ("negotiate_sync_tuning", 19),
                ("stream_performance", 20),
                ("apply_file_byte_chunk", 21),
                ("select_remote_state_id", 22),
                ("set_apply_options", 23),
                ("set_prune_patterns", 24),
                ("preflight_apply_report", 25),
                ("describe_apply_attempt", 26),
                ("clear_apply_attempt", 27),
                ("preflight_apply", 28),
                ("removal_blocker_report", 29),
                ("changes_v2", 30),
                ("set_actions_v2", 31),
                ("preflight_apply_report_v2", 32),
                ("preflight_apply_v2", 33),
                ("removal_blocker_report_v2", 34),
                ("save_state_v2", 35),
                ("prepare_migration_v2", 36),
                ("save_state_pending", 37),
                ("begin_staged_apply", 38),
                ("finish_staged_prepare", 39),
                ("abort_staged_apply", 40),
                ("commit_staged_apply", 41),
                ("save_staged_state_pending", 42),
                ("complete_staged_apply", 43),
                ("validate_staged_apply", 44),
                ("staging_filesystem_info", 45),
                ("set_staging_policy", 46),
                ("changes_scope", 47),
                ("commit_staged_apply_profiled", 48),
                ("validate_staged_apply_receipted", 49),
                ("finish_staged_prepare_profiled", 50),
                ("save_staged_state_pending_profiled", 51),
                ("complete_staged_apply_profiled", 52),
                ("begin_state_session", 53),
                ("session_changes", 54),
                ("set_state_generation", 55),
                ("save_unchanged_state", 56),
                ("preflight_state_save", 57),
                ("hard_linked_files", 58),
            ]
        );
    }

    #[test]
    fn rpc_size_limits_are_clamped() {
        assert_eq!(clamp_rpc_limit(0, 1024), 1);
        assert_eq!(clamp_rpc_limit(512, 1024), 512);
        assert_eq!(clamp_rpc_limit(u32::MAX, 1024), 1024);
    }

    #[test]
    fn server_finds_hard_linked_files_below_its_root() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        for name in ["linked", "single"] {
            std::fs::write(server.base.join(name), name).unwrap();
        }
        std::fs::hard_link(server.base.join("linked"), dir.path().join("alias")).unwrap();

        let linked = server
            .hard_linked_files(vec!["linked".into(), "single".into()])
            .unwrap();

        assert_eq!(linked, HashSet::from([PathBuf::from("linked")]));
        for path in ["missing", "../alias"] {
            assert!(server.hard_linked_files(vec![path.into()]).is_err());
        }

        // Applies know what was planned until the next scan.
        let old = scan::DirEntryWithMeta::test_file_with_size("single".into(), 6, 1);
        let mut new = old.clone();
        new.set_mode(0o100600);
        server.actions = vec![Action::Local(Change::Modified(old, new))];
        server
            .set_staging_policy(sync::StagingPolicy::default())
            .unwrap();
        std::fs::hard_link(server.base.join("single"), dir.path().join("late")).unwrap();
        let stream = server.begin_staged_apply("attempt".to_string()).unwrap();
        let error = server
            .finish_staged_prepare(stream, "attempt".to_string())
            .unwrap_err();
        assert!(error.to_string().contains("staging space"), "{}", error);
        server.abort_staged_apply("attempt".to_string()).unwrap();
        server.reset_changes_context();
        assert_eq!(server.planned_hard_links, None);
    }

    #[test]
    fn server_info_advertises_protocol_and_capabilities() {
        let info = DuetServerImpl::new().unwrap().server_info().unwrap();

        assert_eq!(info.protocol_version, PROTOCOL_VERSION);
        assert_eq!(info.duet_version, built_info::PKG_VERSION);
        assert_eq!(
            info.capabilities,
            vec![
                CAPABILITY_PROFILE_FILE_STATE_DIR.to_string(),
                CAPABILITY_STREAMED_DETAILS.to_string(),
                CAPABILITY_STREAMED_DETAIL_BATCHES.to_string(),
                CAPABILITY_APPLY_ATTEMPT_PREPARE.to_string(),
                CAPABILITY_APPLY_ATTEMPT_ID.to_string(),
                CAPABILITY_CREATABLE_ADDED_PARENTS.to_string(),
                CAPABILITY_SYNC_TUNING.to_string(),
                CAPABILITY_STREAM_PERFORMANCE.to_string(),
                CAPABILITY_FILE_BYTE_CHUNKS.to_string(),
                CAPABILITY_REMOTE_STATE_ID_SELECTION.to_string(),
                CAPABILITY_APPLY_OPTIONS.to_string(),
                CAPABILITY_PRUNE_PATTERNS.to_string(),
                CAPABILITY_PREFLIGHT_REPORT.to_string(),
                CAPABILITY_RECOVERY.to_string(),
                CAPABILITY_PREFLIGHT_APPLY.to_string(),
                CAPABILITY_REMOVAL_BLOCKER_REPORT.to_string(),
                CAPABILITY_CONTENT_DIGEST_BLAKE2B256.to_string(),
                CAPABILITY_COORDINATED_MARKER_CLEANUP.to_string(),
                CAPABILITY_STAGED_APPLY.to_string(),
                CAPABILITY_STAGING_CAPACITY.to_string(),
                CAPABILITY_CHECKPOINTED_STAGING.to_string(),
                CAPABILITY_STAGING_RESERVE_ENFORCEMENT.to_string(),
                CAPABILITY_STAGING_INODE_CAPACITY.to_string(),
                CAPABILITY_SCAN_EXCLUDES.to_string(),
                CAPABILITY_STAGED_COMMIT_PROFILE.to_string(),
                CAPABILITY_STAGED_VALIDATION_RECEIPT.to_string(),
                CAPABILITY_STAGED_MARKER_PROFILE.to_string(),
                CAPABILITY_STATE_SESSION.to_string(),
                CAPABILITY_STAGED_DIRECTORY_TO_FILE.to_string(),
                CAPABILITY_HARD_LINK_ISOLATION.to_string(),
            ]
        );
    }

    #[test]
    fn scope_changes_validate_paths_and_hard_exclude_remote_entries() {
        use std::os::unix::net::UnixListener;

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime_guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(base.join("excluded")).unwrap();
        let _listener = UnixListener::bind(base.join("excluded/socket")).unwrap();
        std::fs::write(base.join("included"), b"data").unwrap();
        let mut server = DuetServerImpl::new().unwrap();
        server
            .set_base(base.to_string_lossy().into_owned())
            .unwrap();
        server.remote_state_dir = dir.path().join("state");
        let remote_state = profile::remote_state_in(&server.remote_state_dir, "peer");
        crate::state::save_snapshot(
            &remote_state,
            &vec![scan::DirEntryWithMeta::test_file(
                PathBuf::from("excluded/old"),
                7,
            )],
            None,
        )
        .unwrap();
        let locations = vec![Location::Include(PathBuf::new())];

        let changes = server
            .changes_scope(
                crate::scan::ScanScope::new(PathBuf::new(), vec![PathBuf::from("excluded")]),
                locations.clone(),
                Vec::new(),
                "peer".to_string(),
                true,
            )
            .unwrap();
        assert!(changes.migration_needed);
        assert!(changes
            .changes
            .iter()
            .any(|change| change.path() == Path::new("included")));
        assert!(changes
            .changes
            .iter()
            .all(|change| !change.path().starts_with("excluded")));
        assert_eq!(server.scope.excludes, vec![PathBuf::from("excluded")]);
        assert!(server
            .all_old
            .iter()
            .any(|entry| entry.path() == Path::new("excluded/old") && entry.digest().is_none()));
        assert_eq!(
            server.scan_policy.as_ref().unwrap().excludes,
            server.scope.excludes
        );

        assert!(server
            .changes_scope(
                crate::scan::ScanScope::new(PathBuf::new(), vec![PathBuf::from("../escape")]),
                locations,
                Vec::new(),
                "peer".to_string(),
                true,
            )
            .is_err());
        assert!(!server.changes_ready);
        assert!(server.scope.excludes.is_empty());
    }

    #[test]
    fn staging_capacity_requires_an_initialized_base() {
        let server = DuetServerImpl::new().unwrap();
        let error = server.staging_filesystem_info().unwrap_err();

        assert!(error.to_string().contains("base is not initialized"));
    }

    #[test]
    fn staging_capacity_reports_the_server_base_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServerImpl::new().unwrap();
        server
            .set_base(dir.path().to_string_lossy().into_owned())
            .unwrap();

        let info = server.staging_filesystem_info().unwrap();
        assert!(info.total_bytes > 0);
        assert!(info.block_size > 0);
        assert!(info.available_bytes <= info.total_bytes);
    }

    #[test]
    fn staging_policy_is_host_local_and_survives_wave_action_changes() {
        let mut server = DuetServerImpl::new().unwrap();
        let policy = sync::StagingPolicy {
            limit_bytes: Some(123),
            reserve: sync::StagingReserve::Bytes(456),
        };

        server.set_staging_policy(policy).unwrap();
        server.reset_actions_context();
        assert_eq!(server.staging_policy, Some(policy));

        server.reset_changes_context();
        assert_eq!(server.staging_policy, None);
    }

    fn staged_server(dir: &tempfile::TempDir) -> DuetServerImpl {
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();
        let mut server = DuetServerImpl::new().unwrap();
        server.base = base;
        server.remote_id = "peer".to_string();
        server.remote_state_dir = dir.path().join("state");
        server.lock_state(&dir.path().join("state/peer")).unwrap();
        server.changes_ready = true;
        server.actions_ready = true;
        server.generation = Some(test_generation());
        server
    }

    #[test]
    fn staged_prepare_rejects_wrong_ids_and_does_not_mutate_targets() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        std::fs::write(server.base.join("sentinel"), b"unchanged").unwrap();

        assert!(server.begin_staged_apply(String::new()).is_err());
        let stream = server.begin_staged_apply("attempt-1".to_string()).unwrap();
        assert!(server
            .finish_staged_prepare(stream, "wrong-attempt".to_string())
            .is_err());
        assert!(server
            .abort_staged_apply("wrong-attempt".to_string())
            .is_err());
        let report = server
            .finish_staged_prepare(stream, "attempt-1".to_string())
            .unwrap();

        assert_eq!(report.action_count, 0);
        assert!(server
            .validate_staged_apply("wrong-attempt".to_string())
            .is_err());
        assert!(server
            .validate_staged_apply_receipted("wrong-attempt".to_string())
            .is_err());
        server
            .validate_staged_apply("attempt-1".to_string())
            .unwrap();
        server
            .validate_staged_apply_receipted("attempt-1".to_string())
            .unwrap();
        assert_eq!(
            std::fs::read(server.base.join("sentinel")).unwrap(),
            b"unchanged"
        );
        let state = server.remote_state_for_id("peer").unwrap();
        let marker = sync::describe_apply_attempt(&state).unwrap().unwrap();
        assert!(
            marker.lines().any(|line| {
                line.starts_with("phase-slot-v3: ")
                    && line.contains(" applied ")
                    && line.ends_with(" prepared")
            }),
            "{}",
            marker
        );

        server.abort_staged_apply("attempt-1".to_string()).unwrap();
        assert!(server
            .validate_staged_apply_receipted("attempt-1".to_string())
            .is_err());
    }

    #[test]
    fn staged_abort_cleans_marker_and_is_safely_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        let contents = b"staged payload";
        let checksum = adler32::adler32(&contents[..]).unwrap();
        server.actions = vec![Action::Local(Change::Added(
            scan::DirEntryWithMeta::test_file_with_size(
                PathBuf::from("staged.txt"),
                contents.len() as u64,
                checksum,
            ),
        ))];
        let stream = server.begin_staged_apply("attempt-1".to_string()).unwrap();
        server
            .apply_detail_chunk(
                stream,
                DetailFrame {
                    action_index: 0,
                    payload: sync::DetailPayload::FileBegin,
                },
            )
            .unwrap();
        server
            .apply_file_byte_chunk(stream, sync::FileByteChunk::new(0, contents.to_vec()))
            .unwrap();
        server
            .apply_detail_chunks(
                stream,
                vec![DetailFrame {
                    action_index: 0,
                    payload: sync::DetailPayload::FileEnd,
                }],
            )
            .unwrap();
        server
            .finish_staged_prepare(stream, "attempt-1".to_string())
            .unwrap();
        let state = server.remote_state_for_id("peer").unwrap();
        assert!(!server.base.join("staged.txt").exists());
        assert!(std::fs::read_dir(&server.base).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".duet-stage-")));

        std::fs::write(server.base.join("staged.txt"), b"race").unwrap();
        assert!(server
            .validate_staged_apply("attempt-1".to_string())
            .is_err());
        std::fs::remove_file(server.base.join("staged.txt")).unwrap();
        server
            .validate_staged_apply("attempt-1".to_string())
            .unwrap();

        server.abort_staged_apply("attempt-1".to_string()).unwrap();
        assert!(sync::describe_apply_attempt(&state).unwrap().is_none());
        assert!(!std::fs::read_dir(&server.base).unwrap().any(|entry| entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".duet-stage-")));
        server.abort_staged_apply("attempt-1".to_string()).unwrap();
        assert!(server
            .abort_staged_apply("wrong-attempt".to_string())
            .is_err());
    }

    #[test]
    fn staged_commit_saves_state_and_requires_completion_preconditions() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        let retained = scan::DirEntryWithMeta::test_file(PathBuf::from("retained"), 7);
        server.all_old = vec![retained.clone()];
        let stream = server.begin_staged_apply("attempt-1".to_string()).unwrap();
        server
            .finish_staged_prepare(stream, "attempt-1".to_string())
            .unwrap();
        server.reset_actions_context();
        server.all_old.clear();

        assert!(server
            .commit_staged_apply("wrong-attempt".to_string())
            .is_err());
        server.commit_staged_apply("attempt-1".to_string()).unwrap();
        assert_eq!(server.all_old, vec![retained]);
        assert!(server.abort_staged_apply("attempt-1".to_string()).is_err());
        assert!(server
            .complete_staged_apply("attempt-1".to_string())
            .is_err());

        server
            .save_staged_state_pending("attempt-1".to_string(), true)
            .unwrap();
        let state = server.remote_state_for_id("peer").unwrap();
        assert!(sync::describe_apply_attempt(&state).unwrap().is_some());
        assert_eq!(
            crate::state::load_entries_with_format(&state)
                .unwrap()
                .format,
            SnapshotFormat::V3
        );
        assert!(server
            .complete_staged_apply("wrong-attempt".to_string())
            .is_err());
        server
            .complete_staged_apply("attempt-1".to_string())
            .unwrap();
        assert!(sync::describe_apply_attempt(&state).unwrap().is_none());
        assert!(server.staged_apply.is_none());
    }

    #[test]
    fn active_staged_apply_keeps_its_context_and_state_lock() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime_guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        let base = server.base.clone();
        let state_dir = server.remote_state_dir.clone();
        let other_base = dir.path().join("other-base");
        std::fs::create_dir(&other_base).unwrap();
        let retained = scan::DirEntryWithMeta::test_file(PathBuf::from("retained"), 7);
        server.all_old = vec![retained.clone()];
        server.session_id = Some("peer".to_string());

        let assert_switches_refused = |server: &mut DuetServerImpl| {
            let locations = || vec![Location::Include(PathBuf::new())];
            let scope = crate::scan::ScanScope::default;
            let results = [
                server.set_base(other_base.to_string_lossy().into_owned()),
                server.set_remote_state_dir(dir.path().join("other-state")),
                server
                    .begin_state_session("other".to_string(), Vec::new())
                    .map(|_| ()),
                server
                    .begin_state_session("peer".to_string(), Vec::new())
                    .map(|_| ()),
                server
                    .session_changes(scope(), locations(), Vec::new())
                    .map(|_| ()),
                server
                    .changes(PathBuf::new(), locations(), Vec::new(), "other".to_string())
                    .map(|_| ()),
                server
                    .changes_v2(PathBuf::new(), locations(), Vec::new(), "peer".to_string())
                    .map(|_| ()),
                server
                    .changes_scope(scope(), locations(), Vec::new(), "other".to_string(), true)
                    .map(|_| ()),
            ];
            for result in results {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("already active"), "{}", error);
            }
            assert_eq!(server.base, base);
            assert_eq!(server.remote_state_dir, state_dir);
            assert_eq!(server.remote_id, "peer");
            assert_eq!(server.session_id.as_deref(), Some("peer"));
            assert!(server.changes_ready);
            assert_eq!(server.all_old, vec![retained.clone()]);
            assert!(StateLock::acquire(&state_dir.join("peer")).is_err());
            // Nothing took a lock on the other state either.
            StateLock::acquire(&state_dir.join("other")).unwrap();
        };

        let attempt = || "attempt-1".to_string();
        let stream = server.begin_staged_apply(attempt()).unwrap();
        assert_switches_refused(&mut server);
        server.finish_staged_prepare(stream, attempt()).unwrap();
        assert_switches_refused(&mut server);
        server.commit_staged_apply(attempt()).unwrap();
        assert_switches_refused(&mut server);
        server.save_staged_state_pending(attempt(), true).unwrap();
        assert_switches_refused(&mut server);
        server.complete_staged_apply(attempt()).unwrap();

        let saved = crate::state::load_entries_with_format(&state_dir.join("peer")).unwrap();
        assert_eq!(saved.entries.len(), 1);
        assert_eq!(saved.header.unwrap().canonical_root, Some(base.clone()));

        // A finished or aborted attempt no longer needs them.
        let aborted_dir = tempfile::tempdir().unwrap();
        let mut aborted = staged_server(&aborted_dir);
        aborted.begin_staged_apply(attempt()).unwrap();
        aborted.abort_staged_apply(attempt()).unwrap();
        for mut server in [server, aborted] {
            server
                .set_base(other_base.to_string_lossy().into_owned())
                .unwrap();
            server
                .begin_state_session("other".to_string(), Vec::new())
                .unwrap();
        }
        StateLock::acquire(&state_dir.join("peer")).unwrap();
    }

    #[test]
    fn profiled_staged_marker_rpcs_preserve_state_transitions_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        let stream = server.begin_staged_apply("attempt-1".to_string()).unwrap();

        let (report, prepare_profile) = server
            .finish_staged_prepare_profiled(stream, "attempt-1".to_string())
            .unwrap();
        assert_eq!(report.action_count, 0);
        assert!(prepare_profile.preparing_to_prepared_us > 0);
        server.commit_staged_apply("attempt-1".to_string()).unwrap();

        let save_profile = server
            .save_staged_state_pending_profiled("attempt-1".to_string(), true)
            .unwrap();
        assert!(save_profile.committed_to_state_save_us > 0);
        let repeated = server
            .save_staged_state_pending_profiled("attempt-1".to_string(), true)
            .unwrap();
        assert_eq!(repeated, sync::StagedMarkerLifecycleProfile::default());

        let state = server.remote_state_for_id("peer").unwrap();
        let finish_profile = server
            .complete_staged_apply_profiled("attempt-1".to_string())
            .unwrap();
        assert!(finish_profile.state_save_to_finished_us > 0);
        assert!(finish_profile.marker_unlink_us > 0);
        assert!(finish_profile.marker_parent_sync_us > 0);
        assert!(sync::describe_apply_attempt(&state).unwrap().is_none());
        assert!(server.staged_apply.is_none());
    }

    #[test]
    fn remote_recovery_methods_use_selected_state_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServerImpl::new().unwrap();
        server.remote_state_dir = dir.path().to_path_buf();
        let state = dir.path().join("remote-peer");
        let marker = dir.path().join(".remote-peer.duet-apply");
        std::fs::write(
            &marker,
            "duet-apply-attempt-v1\nside: remote\nphase: apply\npath-count: 0\noperation-count: 0\nunstaged-operation-count: 0\n",
        )
        .unwrap();

        let description = server
            .describe_apply_attempt("remote-peer".to_string())
            .unwrap()
            .unwrap();
        assert!(
            description.contains(&state.display().to_string()),
            "{}",
            description
        );

        server
            .clear_apply_attempt("remote-peer".to_string())
            .unwrap();

        assert!(!marker.exists());
    }

    #[test]
    fn select_remote_state_id_preserves_existing_legacy_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServerImpl::new().unwrap();
        server.remote_state_dir = dir.path().to_path_buf();
        std::fs::write(dir.path().join("legacy"), b"state").unwrap();

        assert_eq!(
            server
                .select_remote_state_id("stable".to_string(), Some("legacy".to_string()))
                .unwrap(),
            "legacy"
        );
    }

    #[test]
    fn select_remote_state_id_reports_filesystem_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServerImpl::new().unwrap();
        // Looking up a name below a regular file fails with ENOTDIR.
        server.remote_state_dir = dir.path().join("file");
        std::fs::write(&server.remote_state_dir, b"").unwrap();

        let error = server
            .select_remote_state_id("stable".to_string(), Some("legacy".to_string()))
            .unwrap_err()
            .to_string();

        assert!(error.contains("select remote state"), "{}", error);
        assert!(error.contains("kind: not_directory"), "{}", error);
    }

    #[test]
    fn select_remote_state_id_prefers_stable_for_new_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServerImpl::new().unwrap();
        server.remote_state_dir = dir.path().to_path_buf();

        assert_eq!(
            server
                .select_remote_state_id("stable".to_string(), Some("legacy".to_string()))
                .unwrap(),
            "stable"
        );
    }

    #[test]
    fn legacy_and_v2_save_methods_write_negotiated_snapshot_formats() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServerImpl::new().unwrap();
        server.remote_state_dir = dir.path().to_path_buf();
        server.remote_id = "peer".to_string();
        server.changes_ready = true;
        server.actions_ready = true;
        server.generation = Some(test_generation());
        let mut entry = scan::DirEntryWithMeta::test_file(PathBuf::from("a"), 7);
        entry.set_digest(Some(scan::ContentDigest([3; 32])));
        server.all_old = vec![entry.clone()];
        let path = dir.path().join("peer");

        let error = server.save_state().unwrap_err().to_string();
        assert!(error.contains("not locked"), "{}", error);
        assert!(!path.exists());
        server.lock_state(&path).unwrap();
        server.save_state().unwrap();
        let legacy = crate::state::load_entries_with_format(&path).unwrap();
        assert_eq!(legacy.format, SnapshotFormat::LegacyV1);
        assert_eq!(legacy.entries[0].digest(), None);

        server.save_state_v2().unwrap();
        let strong = crate::state::load_entries_with_format(&path).unwrap();
        assert_eq!(strong.format, SnapshotFormat::V3);
        assert_eq!(strong.entries[0].digest(), entry.digest());
    }

    #[test]
    fn pending_save_preserves_marker_until_coordinated_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServerImpl::new().unwrap();
        server.remote_state_dir = dir.path().to_path_buf();
        server.remote_id = "peer".to_string();
        server.changes_ready = true;
        server.actions_ready = true;
        server.generation = Some(test_generation());
        let remote_state = dir.path().join("peer");
        sync::start_apply_attempt("remote", &remote_state, dir.path(), &[], None).unwrap();
        let marker = dir.path().join(".peer.duet-apply");
        server.lock_state(&remote_state).unwrap();

        server.save_state_pending(true).unwrap();

        assert!(marker.exists());
        assert_eq!(
            crate::state::load_entries_with_format(&remote_state)
                .unwrap()
                .format,
            SnapshotFormat::V3
        );
        server.clear_apply_attempt("peer".to_string()).unwrap();
        assert!(!marker.exists());
    }

    #[test]
    fn state_stays_locked_from_the_first_call_until_the_server_exits() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime_guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();
        let new_server = || {
            let mut server = DuetServerImpl::new().unwrap();
            server
                .set_base(base.to_string_lossy().into_owned())
                .unwrap();
            server.remote_state_dir = dir.path().join("state");
            server
        };
        let locations = || vec![Location::Include(PathBuf::new())];
        let refused = |result: Result<(), RPCError>| {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("already running"), "{}", error);
        };

        let mut current = new_server();
        current
            .begin_state_session("peer".to_string(), Vec::new())
            .unwrap();
        // Released clients scan, or inspect recovery markers, without a session.
        let mut released = new_server();
        refused(
            released
                .changes(PathBuf::new(), locations(), Vec::new(), "peer".to_string())
                .map(|_| ()),
        );
        refused(
            released
                .describe_apply_attempt("peer".to_string())
                .map(|_| ()),
        );
        released
            .changes(PathBuf::new(), locations(), Vec::new(), "other".to_string())
            .unwrap();

        // The session itself can go on.
        current
            .session_changes(crate::scan::ScanScope::default(), locations(), Vec::new())
            .unwrap();
        current.describe_apply_attempt("peer".to_string()).unwrap();
        // Recovering another state neither takes over nor gives up the session's lock.
        refused(
            current
                .describe_apply_attempt("other".to_string())
                .map(|_| ()),
        );
        current.describe_apply_attempt("third".to_string()).unwrap();
        current
            .clear_apply_attempt("third".to_string())
            .unwrap_err();
        new_server()
            .describe_apply_attempt("third".to_string())
            .unwrap();
        refused(
            new_server()
                .describe_apply_attempt("peer".to_string())
                .map(|_| ()),
        );
        drop(current);
        released
            .changes(PathBuf::new(), locations(), Vec::new(), "peer".to_string())
            .unwrap();
        refused(
            new_server()
                .begin_state_session("peer".to_string(), Vec::new())
                .map(|_| ()),
        );
    }

    #[test]
    fn strong_saves_need_a_generation_and_unchanged_saves_no_actions() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServerImpl::new().unwrap();
        server.base = dir.path().join("base");
        server.remote_state_dir = dir.path().to_path_buf();
        server.remote_id = "peer".to_string();
        assert!(server.set_state_generation(test_generation()).is_err());
        server.changes_ready = true;
        server.scan_started = 1234;
        assert!(server.save_unchanged_state().is_err());
        assert!(!dir.path().join("peer").exists());

        server.set_state_generation(test_generation()).unwrap();
        assert!(server.save_unchanged_state().is_err());
        server.lock_state(&dir.path().join("peer")).unwrap();
        server.save_unchanged_state().unwrap();
        let summary = crate::state::load_summary(&dir.path().join("peer"))
            .unwrap()
            .unwrap();
        let header = summary.header.unwrap();
        assert_eq!(header.generation, 1);
        assert_eq!(header.pair_id, test_generation().pair_id);
        assert_eq!(header.canonical_root, Some(server.base.clone()));
        assert_eq!(header.saved_at, 1234);

        server.actions_ready = true;
        assert!(server.save_unchanged_state().is_err());
    }

    #[test]
    fn negotiate_sync_tuning_stores_clamped_intersection() {
        let mut server = DuetServerImpl::new().unwrap();
        let request = sync::SyncTuningRequest {
            preferred: sync::SyncTuning {
                signature_window_min: 4096,
                signature_window_max: 8 * 1024 * 1024,
                detail_chunk_bytes: 128 * 1024 * 1024,
                detail_batch_frames: 512,
                detail_batch_payload_bytes: 128 * 1024 * 1024,
            },
        };

        let tuning = server.negotiate_sync_tuning(request).unwrap();

        assert_eq!(tuning.signature_window_min, 4096);
        assert_eq!(
            tuning.signature_window_max,
            sync::DEFAULT_SIGNATURE_WINDOW_MAX as u32
        );
        assert_eq!(
            tuning.detail_chunk_bytes,
            sync::DEFAULT_DETAIL_CHUNK_BYTES as u32
        );
        assert_eq!(
            tuning.detail_batch_frames,
            sync::DEFAULT_DETAIL_BATCH_FRAMES as u32
        );
        assert_eq!(
            tuning.detail_batch_payload_bytes,
            sync::DEFAULT_DETAIL_BATCH_PAYLOAD_BYTES as u32
        );
        assert_eq!(server.tuning, tuning);
    }

    #[test]
    fn apply_entrypoints_require_successful_changes_call() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();

        let mut server = DuetServerImpl::new().unwrap();
        server.base = base;
        server.remote_id = "remote-peer".to_string();
        server.remote_state_dir = dir.path().join("state");

        let actions = vec![Action::Local(Change::Added(
            scan::DirEntryWithMeta::test_file(PathBuf::from("a.txt"), 0),
        ))];
        let error = server
            .set_actions(actions::to_legacy(actions))
            .unwrap_err()
            .to_string();
        assert!(error.contains("changes must be requested"), "{}", error);
        assert!(server.actions.is_empty());

        let error = server
            .prepare_apply_attempt_with_id("attempt-1".to_string())
            .unwrap_err()
            .to_string();
        assert!(error.contains("changes must be requested"), "{}", error);
        assert!(server.apply_attempt_id.is_none());

        let error = server
            .apply_detailed_changes(Vec::new())
            .unwrap_err()
            .to_string();
        assert!(error.contains("changes must be requested"), "{}", error);

        let error = server.begin_apply_stream().unwrap_err().to_string();
        assert!(error.contains("changes must be requested"), "{}", error);

        let error = server.save_state().unwrap_err().to_string();
        assert!(error.contains("changes must be requested"), "{}", error);
    }

    #[test]
    fn base_and_state_dir_changes_invalidate_scan_context() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let other_base = dir.path().join("other-base");
        std::fs::create_dir(&base).unwrap();
        std::fs::create_dir(&other_base).unwrap();

        let mut server = DuetServerImpl::new().unwrap();
        server.base = base;
        server.remote_id = "remote-peer".to_string();
        server.changes_ready = true;
        server.all_old = vec![scan::DirEntryWithMeta::test_file(PathBuf::from("a.txt"), 0)];
        server.actions = vec![Action::Local(Change::Removed(
            scan::DirEntryWithMeta::test_file(PathBuf::from("a.txt"), 0),
        ))];

        server
            .set_base(other_base.to_string_lossy().into())
            .unwrap();

        assert!(!server.changes_ready);
        assert!(!server.actions_ready);
        assert!(server.all_old.is_empty());
        assert!(server.actions.is_empty());

        server.changes_ready = true;
        server.all_old = vec![scan::DirEntryWithMeta::test_file(PathBuf::from("b.txt"), 0)];
        server.actions = vec![Action::Local(Change::Removed(
            scan::DirEntryWithMeta::test_file(PathBuf::from("b.txt"), 0),
        ))];

        server
            .set_remote_state_dir(dir.path().join("state"))
            .unwrap();

        assert!(!server.changes_ready);
        assert!(!server.actions_ready);
        assert!(server.all_old.is_empty());
        assert!(server.actions.is_empty());
    }

    #[test]
    fn apply_entrypoints_require_actions_for_current_changes() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();

        let mut server = DuetServerImpl::new().unwrap();
        server.base = base;
        server.remote_id = "remote-peer".to_string();
        server.changes_ready = true;
        server.remote_state_dir = dir.path().join("state");

        let error = server
            .apply_detailed_changes(Vec::new())
            .unwrap_err()
            .to_string();
        assert!(error.contains("actions must be set"), "{}", error);

        let error = server.begin_apply_stream().unwrap_err().to_string();
        assert!(error.contains("actions must be set"), "{}", error);

        let error = server.save_state().unwrap_err().to_string();
        assert!(error.contains("actions must be set"), "{}", error);
    }

    #[test]
    fn set_actions_does_not_store_actions_when_preflight_fails() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let state_file = dir.path().join("not-a-directory");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(&state_file, b"file").unwrap();

        let mut server = DuetServerImpl::new().unwrap();
        server.base = base;
        server.remote_id = "remote-peer".to_string();
        server.changes_ready = true;
        server.remote_state_dir = state_file;
        server.actions = vec![Action::Local(Change::Removed(
            scan::DirEntryWithMeta::test_file(PathBuf::from("old.txt"), 0),
        ))];
        server.actions_ready = true;
        let actions = vec![Action::Local(Change::Added(
            scan::DirEntryWithMeta::test_file(PathBuf::from("a.txt"), 0),
        ))];

        assert!(server.set_actions(actions::to_legacy(actions)).is_err());
        assert!(server.actions.is_empty());
        assert!(!server.actions_ready);
    }

    #[test]
    fn preflight_report_uses_remote_prune_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(base.join("removed/__pycache__")).unwrap();

        let mut server = DuetServerImpl::new().unwrap();
        server.base = base;
        server.remote_id = "remote-peer".to_string();
        server.remote_state_dir = dir.path().join("state");
        server.changes_ready = true;
        server.scan_policy = Some(sync::ScanPolicy::with_prune(
            vec![
                Location::Exclude(PathBuf::from(".")),
                Location::Include(PathBuf::from("removed")),
            ],
            Vec::new(),
            Vec::new(),
        ));
        server
            .set_prune_patterns(vec!["__pycache__".to_string()])
            .unwrap();

        let actions = vec![Action::Local(Change::Removed(
            scan::DirEntryWithMeta::test_dir(PathBuf::from("removed")),
        ))];
        let report = server
            .preflight_apply_report(actions::to_legacy(actions), sync::ApplyOptions::default())
            .unwrap();

        assert_eq!(report.blockers.len(), 1);
        assert_eq!(report.blockers[0].kind, sync::RemovalBlockerType::Prune);
        assert_eq!(report.blockers[0].pattern.as_deref(), Some("__pycache__"));
        assert!(report.blockers[0].prunable);
    }

    #[test]
    fn prepare_apply_attempt_with_id_writes_marker_id() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();

        let mut server = DuetServerImpl::new().unwrap();
        server.base = base;
        server.remote_id = "remote-peer".to_string();
        server.changes_ready = true;
        server.remote_state_dir = dir.path().join("state");
        server.actions = Vec::<Action>::new();
        server.actions_ready = true;

        server
            .prepare_apply_attempt_with_id("attempt-1".to_string())
            .unwrap();
        let remote_state = profile::remote_state_in(&server.remote_state_dir, &server.remote_id);
        let marker = remote_state.with_file_name(format!(
            ".{}.duet-apply",
            remote_state.file_name().unwrap().to_string_lossy()
        ));
        let marker_contents = std::fs::read_to_string(&marker).unwrap();
        assert!(marker_contents.contains("attempt-id: attempt-1"));

        server.begin_apply_stream().unwrap();
    }
}
