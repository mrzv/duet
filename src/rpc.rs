//! The calls a client makes on the server that `duet --server` runs next to the
//! remote files.

use std::collections::HashSet;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;

use color_eyre::eyre::{eyre, Report, Result, WrapErr};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::actions::Actions;
use crate::baseline::BaselineUse;
use crate::journal::{self, NewJournal};
use crate::performance::{duration_ms, RemoteStreamProfile};
use crate::profile;
use crate::recovery;
use crate::root::SyncRoot;
use crate::scan::location::Locations;
use crate::scan::{ContentDigest, ScanFilter, ScanScope};
use crate::session::{self, PairGeneration, StateLock, StateSession};
use crate::state::{Changes, Entries, RemoteScan};
use crate::sync::{
    self, ApplyStreamId, DetailFrame, DetailProducer, DetailStreamId, SignatureWithPath,
};
use crate::sync_error::{self, StructuredSyncError};
use crate::transport::Transport;
pub(crate) use crate::transport::{RpcError, RpcErrorKind, RpcResult, PROTOCOL_VERSION};

pub(crate) const SERVER_LOG_ENV: &str = "DUET_SERVER_LOG";

mod built_info {
    include!(concat!(env!("OUT_DIR"), "/built.rs"));
}

/// Define the messages, the client's calls, and the server's dispatch from one list of
/// methods, which `DuetServer` implements. Changing any of them in a way that alters
/// the messages needs a new `PROTOCOL_VERSION`.
macro_rules! rpc_methods {
    ($(
        $(#[$doc:meta])*
        fn $name:ident($($arg:ident: $type:ty),* $(,)?) -> $result:ty;
    )*) => {
        #[allow(non_camel_case_types)]
        #[derive(Serialize, Deserialize)]
        enum Request {
            $($name { $($arg: $type),* },)*
        }

        impl Client {
            $(
                $(#[$doc])*
                pub async fn $name(&self, $($arg: $type),*) -> RpcResult<$result> {
                    self.call(Request::$name { $($arg),* }).await
                }
            )*
        }

        /// Answer a request with the encoded `RpcResult` its caller expects.
        fn dispatch(
            server: &mut DuetServer,
            transport: &Transport,
            request: Request,
        ) -> RpcResult<Vec<u8>> {
            match request {
                $(Request::$name { $($arg),* } => {
                    let result: RpcResult<$result> = server.$name($($arg),*);
                    transport.encode(&result)
                })*
            }
        }
    };
}

rpc_methods! {
    fn set_base(base: String) -> ();
    fn set_remote_state_dir(remote_state_dir: PathBuf) -> ();
    fn server_info() -> ServerInfo;
    /// Choose between the current name of a state file and one from an older release.
    fn select_remote_state_id(stable_id: String, legacy_id: Option<String>) -> String;
    fn set_prune_patterns(prune: profile::Prune) -> ();
    /// Lock the state file until the server exits, and report what must be checked
    /// before scanning.
    fn begin_state_session(remote_id: String, mountpoints: Vec<PathBuf>) -> StateSession;
    /// Clean up after interrupted syncs. With `reconcile`, both sides have to be compared
    /// before the snapshot is used again.
    fn settle_interrupted(reconcile: bool) -> ();
    /// `full_digest` asks for one of everything that the snapshot lists.
    fn scan_changes(
        scope: ScanScope,
        locations: Locations,
        ignore: profile::Ignore,
        baseline: BaselineUse,
        full_digest: bool,
    ) -> RemoteScan;
    /// The content digests that the snapshot records for files in the scope of the last
    /// scan, or for all that the profile includes. Only needed if some have none.
    fn baseline_contents(everything: bool) -> Vec<Option<ContentDigest>>;
    /// Return everything that the last scan found. Both sides compare this to give up a
    /// V1 snapshot, whose checksums cannot prove contents equal.
    fn prepare_migration() -> Entries;
    /// The same, but first read all files again. Their digests may come from a snapshot
    /// that turned out to be wrong.
    fn reconcile_scope() -> Entries;
    /// Replace the baseline with the last scan, apart from the changes, seen from either
    /// side, that are yet to be applied.
    fn set_migration_baseline(pending: Changes) -> ();
    fn negotiate_sync_tuning(request: sync::SyncTuningRequest) -> sync::SyncTuning;
    /// Choose the generation that the following snapshot saves record.
    fn set_state_generation(generation: PairGeneration) -> ();
    /// Check that the snapshot can be saved, without changing it.
    fn preflight_state_save() -> ();
    /// Save the snapshot although nothing was applied.
    fn save_unchanged_state() -> ();
    fn set_apply_options(options: sync::ApplyOptions) -> ();
    fn removal_blocker_report(
        actions: Actions,
        options: sync::ApplyOptions,
    ) -> sync::ApplyPreflightReport;
    fn preflight_apply(actions: Actions, options: sync::ApplyOptions) -> ();
    fn set_staging_policy(policy: sync::StagingPolicy) -> ();
    /// Finding out whether files can be cloned creates some in the sync root.
    fn staging_filesystem_info(probe_clones: bool) -> sync::StagingFilesystemInfo;
    /// Find the files among `paths` that have other hard links. The client plans staging
    /// space for these, so later applies refuse to copy any others.
    fn hard_linked_files(paths: Vec<PathBuf>) -> HashSet<PathBuf>;
    /// Choose the actions of the next wave, as seen from the server.
    fn set_actions(actions: Actions) -> ();
    fn get_signatures() -> Vec<SignatureWithPath>;
    fn begin_detail_stream(
        signatures: Vec<SignatureWithPath>,
        max_chunk_bytes: u32,
    ) -> DetailStreamId;
    /// Returns no frames at the end of the stream.
    fn next_detail_chunks(
        stream_id: DetailStreamId,
        max_frames: u32,
        max_payload_bytes: u32,
    ) -> Vec<DetailFrame>;
    fn end_detail_stream(stream_id: DetailStreamId) -> ();
    fn begin_staged_apply(attempt_id: String) -> ApplyStreamId;
    fn apply_detail_chunks(stream_id: ApplyStreamId, frames: Vec<DetailFrame>) -> ();
    fn apply_file_byte_chunk(stream_id: ApplyStreamId, chunk: sync::FileByteChunk) -> ();
    fn finish_staged_prepare(
        stream_id: ApplyStreamId,
        attempt_id: String,
    ) -> (sync::PreparedApplyReport, sync::StagedMarkerLifecycleProfile);
    fn abort_staged_apply(attempt_id: String) -> ();
    fn validate_staged_apply(attempt_id: String) -> ();
    fn commit_staged_apply(attempt_id: String) -> sync::StagedCommitProfile;
    /// Save the snapshot after a commit, keeping the recovery marker.
    fn save_staged_state(attempt_id: String) -> sync::StagedMarkerLifecycleProfile;
    fn complete_staged_apply(attempt_id: String) -> sync::StagedMarkerLifecycleProfile;
    fn stream_performance() -> RemoteStreamProfile;
    fn recovery_status(remote_id: String) -> recovery::Status;
    /// Give up on interrupted syncs. Returns what is left to do.
    fn clear_interrupted(remote_id: String) -> recovery::Status;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub duet_version: String,
}

pub(crate) fn duet_version() -> &'static str {
    built_info::PKG_VERSION
}

/// The client's end of the connection. Calls are answered one at a time.
pub struct Client {
    transport: tokio::sync::Mutex<Transport>,
}

impl Client {
    pub(crate) fn new(transport: Transport) -> Self {
        Self {
            transport: tokio::sync::Mutex::new(transport),
        }
    }

    async fn call<T: DeserializeOwned>(&self, request: Request) -> RpcResult<T> {
        let mut transport = self.transport.lock().await;
        let message = transport.encode(&request)?;
        drop(request);
        transport.send(&message).await?;
        drop(message);
        match transport.receive::<RpcResult<T>>().await? {
            Some(result) => result,
            None => Err(RpcError::new(
                RpcErrorKind::Disconnected,
                "the duet server closed the connection without answering",
            )),
        }
    }
}

/// Answer requests until the client disconnects.
fn serve(server: &mut DuetServer, mut transport: Transport) -> RpcResult<()> {
    let runtime = tokio::runtime::Handle::current();
    while let Some(request) = runtime.block_on(transport.receive())? {
        let response = match dispatch(server, &transport, request) {
            Ok(response) => response,
            // This does not depend on the type of a successful result.
            Err(error) => transport.encode(&RpcResult::<()>::Err(error))?,
        };
        runtime.block_on(transport.send(&response))?;
    }
    Ok(())
}

enum StagedApplyState {
    Preparing {
        attempt_id: String,
        state_path: PathBuf,
        /// Taken once all of its details have arrived.
        stream: Option<(ApplyStreamId, sync::DetailApplier)>,
    },
    Prepared {
        attempt_id: String,
        state_path: PathBuf,
        prepared: sync::PreparedApply,
    },
    /// The commit has started or failed, or aborting has failed.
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

struct DuetServer {
    /// Opened once, so that nothing can take its place between two requests.
    root: Option<SyncRoot>,
    remote_id: String,
    changes_ready: bool,
    actions_ready: bool,
    remote_state_dir: PathBuf,
    all_old: Entries,
    actions: Actions,
    scan_policy: Option<sync::ScanPolicy>,
    prune: profile::Prune,
    apply_options: sync::ApplyOptions,
    /// A client reads one stream at a time.
    detail_stream: Option<(DetailStreamId, DetailProducer)>,
    /// Holds the only apply stream.
    staged_apply: Option<StagedApplyState>,
    staging_policy: sync::StagingPolicy,
    planned_hard_links: HashSet<PathBuf>,
    next_stream_id: u64,
    tuning: sync::SyncTuning,
    stream_performance: RemoteStreamProfile,
    current_scan: Entries,
    scope: ScanScope,
    state_lock: Option<StateLock>,
    session_id: Option<String>,
    scan_started: i64,
    generation: Option<PairGeneration>,
}

impl DuetServer {
    fn new() -> Result<Self> {
        Ok(DuetServer {
            root: None,
            remote_id: String::new(),
            changes_ready: false,
            actions_ready: false,
            remote_state_dir: profile::remote_state_dir()?,
            all_old: Vec::new(),
            actions: Vec::new(),
            scan_policy: None,
            prune: Vec::new(),
            apply_options: sync::ApplyOptions::default(),
            detail_stream: None,
            staged_apply: None,
            staging_policy: sync::StagingPolicy::default(),
            planned_hard_links: HashSet::new(),
            next_stream_id: 1,
            tuning: sync::SyncTuning::preferred_with_env(),
            stream_performance: RemoteStreamProfile::default(),
            current_scan: Vec::new(),
            scope: ScanScope::default(),
            state_lock: None,
            session_id: None,
            scan_started: 0,
            generation: None,
        })
    }

    fn next_stream_id(&mut self) -> u64 {
        let id = self.next_stream_id;
        self.next_stream_id += 1;
        id
    }

    /// Fail while a staged apply still needs the root, the snapshot, and the state lock
    /// that it started with. Check this before changing any of them.
    fn check_no_staged_apply(&self, operation: &str) -> Result<(), RpcError> {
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
        self.scope = ScanScope::default();
        self.apply_options = sync::ApplyOptions::default();
        self.staging_policy = sync::StagingPolicy::default();
        self.planned_hard_links.clear();
        self.generation = None;
        self.reset_actions_context();
    }

    fn reset_actions_context(&mut self) {
        self.actions_ready = false;
        self.actions.clear();
        self.detail_stream = None;
        self.stream_performance = RemoteStreamProfile::default();
    }

    /// Lock the state file of this session or recovery call, for as long as the server
    /// runs.
    fn lock_state(&mut self, state: &Path) -> Result<(), RpcError> {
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
    fn lock_for_recovery(&mut self, state: &Path) -> Result<Option<StateLock>, RpcError> {
        if self.state_lock.is_some() && !self.holds_lock(state) {
            return acquire_state_lock(state).map(Some);
        }
        self.lock_state(state)?;
        Ok(None)
    }

    /// Save the scanned snapshot over a state file that this server has locked.
    fn save_locked_snapshot(&self, operation: &str, state: &Path) -> Result<(), RpcError> {
        if !self.holds_lock(state) {
            return Err(rpc_error(operation, Some(state), "the state is not locked"));
        }
        let generation = self.generation.as_ref().ok_or_else(|| {
            rpc_error(
                operation,
                None,
                "the snapshot generation must be set before saving",
            )
        })?;
        let root = self.root(operation)?;
        root.verify_in_place()
            .map_err(|e| rpc_report_error(operation, self.base(), e))?;
        let header = generation.header(root.path(), self.scan_started);
        crate::state::save_snapshot(state, &self.all_old, &header)
            .map_err(|e| rpc_report_error(operation, Some(state), e))
    }

    fn initialized_remote_state(&self, operation: &str) -> Result<PathBuf, RpcError> {
        if !self.changes_ready {
            return Err(rpc_error(
                operation,
                self.base(),
                "changes must be requested before applying changes",
            ));
        }
        profile::validate_remote_state_id(&self.remote_id)
            .map_err(|e| RpcError::new(RpcErrorKind::Operation, e.to_string()))?;
        Ok(profile::remote_state_in(
            &self.remote_state_dir,
            &self.remote_id,
        ))
    }

    fn remote_state_for_id(&self, remote_id: &str) -> Result<PathBuf, RpcError> {
        profile::validate_remote_state_id(remote_id)
            .map_err(|e| RpcError::new(RpcErrorKind::Operation, e.to_string()))?;
        Ok(profile::remote_state_in(&self.remote_state_dir, remote_id))
    }

    fn root(&self, operation: &str) -> Result<&SyncRoot, RpcError> {
        self.root
            .as_ref()
            .ok_or_else(|| rpc_error(operation, None, "synchronization base is not initialized"))
    }

    /// The path of the root for errors.
    fn base(&self) -> Option<&Path> {
        self.root.as_ref().map(SyncRoot::path)
    }

    fn accepted_actions(&self, operation: &str) -> Result<(), RpcError> {
        if !self.actions_ready {
            return Err(rpc_error(
                operation,
                self.base(),
                "actions must be set before applying changes",
            ));
        }
        Ok(())
    }

    fn validate_actions(&self, actions: &Actions) -> Result<(), RpcError> {
        sync::validate_strong_actions(actions)
            .map_err(|e| rpc_report_error("validate actions", self.base(), e))
    }

    fn check_apply(&self, actions: &Actions, options: sync::ApplyOptions) -> Result<(), RpcError> {
        let remote_state = self.initialized_remote_state("preflight apply")?;
        sync::preflight_state_save(&remote_state)
            .map_err(|e| rpc_report_error("preflight state save", Some(&remote_state), e))?;
        let root = self.root("preflight apply")?;
        sync::preflight_apply_with_policy(root, actions, self.scan_policy.as_ref(), options)
            .map_err(|e| rpc_report_error("preflight apply", self.base(), e))
    }

    fn preparing_stream(
        &mut self,
        stream_id: ApplyStreamId,
    ) -> Result<&mut sync::DetailApplier, RpcError> {
        match &mut self.staged_apply {
            Some(StagedApplyState::Preparing {
                stream: Some((id, applier)),
                ..
            }) if *id == stream_id => Ok(applier),
            _ => Err(rpc_error(
                "apply detail stream",
                None,
                "apply stream does not exist",
            )),
        }
    }
}

fn rpc_error(operation: &str, path: Option<&Path>, error: impl std::fmt::Debug) -> RpcError {
    RpcError::new(
        RpcErrorKind::Operation,
        StructuredSyncError::remote(operation, path.map(Path::to_path_buf), error).to_string(),
    )
}

fn rpc_report_error(operation: &str, path: Option<&Path>, error: Report) -> RpcError {
    RpcError::new(
        RpcErrorKind::Operation,
        StructuredSyncError::from_report("remote", operation, path.map(Path::to_path_buf), error)
            .to_string(),
    )
}

fn clamp_rpc_limit(requested: u32, max: usize) -> usize {
    requested.clamp(1, max.min(u32::MAX as usize) as u32) as usize
}

fn validate_locations(locations: &Locations) -> Result<(), Report> {
    // Scans look up the rule that covers the root.
    if locations.is_empty() {
        return Err(eyre!("no scan locations were given"));
    }
    for location in locations {
        sync::validate_scan_path(location.path()).wrap_err_with(|| {
            format!("invalid scan location path {}", location.path().display())
        })?;
    }
    Ok(())
}

/// The methods of the protocol.
impl DuetServer {
    fn set_base(&mut self, base: String) -> Result<(), RpcError> {
        self.check_no_staged_apply("set base")?;
        let root = crate::full(&base)
            .and_then(|base| session::open_root(&base))
            .map_err(|e| rpc_report_error("set base", Some(Path::new(&base)), e))?;
        log::debug!("Set base {}", root.path().display());
        self.root = Some(root);
        self.reset_changes_context();
        self.session_id = None;
        Ok(())
    }

    fn set_remote_state_dir(&mut self, remote_state_dir: PathBuf) -> Result<(), RpcError> {
        self.check_no_staged_apply("set remote state dir")?;
        log::debug!("Set remote state dir {}", remote_state_dir.display());
        self.remote_state_dir = remote_state_dir;
        self.reset_changes_context();
        self.session_id = None;
        Ok(())
    }

    fn server_info(&self) -> Result<ServerInfo, RpcError> {
        Ok(ServerInfo {
            duet_version: duet_version().to_string(),
        })
    }

    fn select_remote_state_id(
        &self,
        stable_id: String,
        legacy_id: Option<String>,
    ) -> Result<String, RpcError> {
        profile::validate_remote_state_id(&stable_id)
            .map_err(|e| RpcError::new(RpcErrorKind::Operation, e.to_string()))?;
        if let Some(legacy_id) = legacy_id {
            profile::validate_remote_state_id(&legacy_id)
                .map_err(|e| RpcError::new(RpcErrorKind::Operation, e.to_string()))?;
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

    fn set_prune_patterns(&mut self, prune: profile::Prune) -> Result<(), RpcError> {
        self.prune = prune;
        if let Some(scan_policy) = &mut self.scan_policy {
            scan_policy.prune = self.prune.clone();
        }
        Ok(())
    }

    fn begin_state_session(
        &mut self,
        remote_id: String,
        mountpoints: Vec<PathBuf>,
    ) -> Result<StateSession, RpcError> {
        self.check_no_staged_apply("begin state session")?;
        self.reset_changes_context();
        self.session_id = None;
        let remote_state = self.remote_state_for_id(&remote_id)?;
        self.lock_state(&remote_state)?;
        let session =
            StateSession::open(&remote_state, self.root("open remote state")?, &mountpoints)
                .map_err(|e| rpc_report_error("open remote state", Some(&remote_state), e))?;
        self.session_id = Some(remote_id);
        Ok(session)
    }

    fn settle_interrupted(&mut self, reconcile: bool) -> Result<(), RpcError> {
        self.check_no_staged_apply("recover")?;
        let remote_id = self
            .session_id
            .as_ref()
            .ok_or_else(|| rpc_error("recover", None, "no state session has been started"))?;
        let remote_state = self.remote_state_for_id(remote_id)?;
        recovery::settle(&remote_state, reconcile)
            .map_err(|e| rpc_report_error("recover", Some(&remote_state), e))
    }

    fn scan_changes(
        &mut self,
        scope: ScanScope,
        locations: Locations,
        ignore: profile::Ignore,
        baseline: BaselineUse,
        full_digest: bool,
    ) -> Result<RemoteScan, RpcError> {
        self.check_no_staged_apply("scan changes")?;
        let remote_id = self
            .session_id
            .clone()
            .ok_or_else(|| rpc_error("scan changes", None, "no state session has been started"))?;
        self.reset_changes_context();
        sync::validate_scan_path(&scope.restrict)
            .map_err(|e| rpc_report_error("validate scan path", Some(&scope.restrict), e))?;
        for exclude in &scope.excludes {
            sync::validate_scan_path(exclude)
                .map_err(|e| rpc_report_error("validate scan exclude", Some(exclude), e))?;
        }
        let scope = ScanScope::new(scope.restrict, scope.excludes);
        validate_locations(&locations)
            .map_err(|e| rpc_report_error("validate scan locations", Some(&scope.restrict), e))?;
        let remote_state = self.remote_state_for_id(&remote_id)?;
        self.remote_id = remote_id;
        let root = self.root("scan changes")?.clone();
        let context = tokio::runtime::Handle::current()
            .block_on(crate::state::old_and_changes(
                &root,
                &scope,
                &locations,
                &ignore,
                &remote_state,
                baseline,
                full_digest,
            ))
            .map_err(|e| {
                rpc_report_error("scan changes", Some(&root.path().join(&scope.restrict)), e)
            })?;
        self.all_old = context.all_old;
        self.scan_policy = Some(
            sync::ScanPolicy::with_prune(locations, ignore, self.prune.clone())
                .with_excludes(scope.excludes.clone()),
        );
        self.current_scan = context.current;
        self.scope = scope;
        self.scan_started = context.scan_started;
        self.changes_ready = true;
        Ok(RemoteScan {
            changes: context.changes,
            migration_needed: context.migration_needed,
            tracked: context.tracked,
            needs_save: context.needs_save,
            scope_baseline_digest: context.scope_baseline_digest,
            full_baseline_digest: context.full_baseline_digest,
        })
    }

    fn baseline_contents(&self, everything: bool) -> Result<Vec<Option<ContentDigest>>, RpcError> {
        const OPERATION: &str = "compare snapshots";
        self.initialized_remote_state(OPERATION)?;
        self.check_no_staged_apply(OPERATION)?;
        let policy = self
            .scan_policy
            .as_ref()
            .ok_or_else(|| rpc_error(OPERATION, self.base(), "nothing has been scanned"))?;
        let scope = if everything {
            ScanScope::default()
        } else {
            self.scope.clone()
        };
        let filter = ScanFilter::new(&scope, &policy.locations, &policy.ignore)
            .map_err(|e| rpc_report_error(OPERATION, self.base(), e))?;
        Ok(crate::baseline::contents(&self.all_old, &filter))
    }

    fn prepare_migration(&mut self) -> Result<Entries, RpcError> {
        self.initialized_remote_state("prepare snapshot migration")?;
        self.check_no_staged_apply("prepare snapshot migration")?;
        Ok(self.current_scan.clone())
    }

    fn reconcile_scope(&mut self) -> Result<Entries, RpcError> {
        self.initialized_remote_state("reconcile snapshots")?;
        self.check_no_staged_apply("reconcile snapshots")?;
        let root = self.root("reconcile snapshots")?.clone();
        tokio::runtime::Handle::current()
            .block_on(crate::state::verify_current(
                &root,
                &mut self.current_scan,
                self.scan_started,
            ))
            .map_err(|e| rpc_report_error("reconcile snapshots", self.base(), e))?;
        Ok(self.current_scan.clone())
    }

    fn set_migration_baseline(&mut self, pending: Changes) -> Result<(), RpcError> {
        self.initialized_remote_state("set migration baseline")?;
        self.check_no_staged_apply("set migration baseline")?;
        sync::validate_changes(&pending)
            .and_then(|()| pending.iter().try_for_each(sync::validate_strong_change))
            .map_err(|e| rpc_report_error("set migration baseline", self.base(), e))?;
        crate::state::set_migration_baseline(
            &mut self.all_old,
            &self.scope,
            &self.current_scan,
            &pending,
        )
        .map_err(|e| rpc_report_error("set migration baseline", self.base(), e))
    }

    fn negotiate_sync_tuning(
        &mut self,
        request: sync::SyncTuningRequest,
    ) -> Result<sync::SyncTuning, RpcError> {
        let tuning = sync::SyncTuning::preferred_with_env().negotiate(request.preferred);
        self.tuning = tuning;
        Ok(tuning)
    }

    fn set_state_generation(&mut self, generation: PairGeneration) -> Result<(), RpcError> {
        self.initialized_remote_state("set snapshot generation")?;
        self.generation = Some(generation);
        Ok(())
    }

    fn preflight_state_save(&self) -> Result<(), RpcError> {
        let remote_state = self.initialized_remote_state("preflight state save")?;
        sync::preflight_state_save(&remote_state)
            .map_err(|e| rpc_report_error("preflight state save", Some(&remote_state), e))
    }

    fn save_unchanged_state(&mut self) -> Result<(), RpcError> {
        let remote_state = self.initialized_remote_state("save unchanged state")?;
        self.check_no_staged_apply("save unchanged state")?;
        if self.actions_ready {
            return Err(rpc_error(
                "save unchanged state",
                Some(&remote_state),
                "changes are being applied",
            ));
        }
        self.save_locked_snapshot("save unchanged state", &remote_state)
    }

    fn set_apply_options(&mut self, options: sync::ApplyOptions) -> Result<(), RpcError> {
        self.apply_options = options;
        Ok(())
    }

    fn removal_blocker_report(
        &self,
        actions: Actions,
        options: sync::ApplyOptions,
    ) -> Result<sync::ApplyPreflightReport, RpcError> {
        self.validate_actions(&actions)?;
        self.initialized_remote_state("removal blocker report")?;
        let root = self.root("removal blocker report")?;
        sync::preflight_apply_report(root, &actions, self.scan_policy.as_ref(), options)
            .map_err(|e| rpc_report_error("removal blocker report", self.base(), e))
    }

    fn preflight_apply(
        &self,
        actions: Actions,
        options: sync::ApplyOptions,
    ) -> Result<(), RpcError> {
        self.validate_actions(&actions)?;
        self.check_apply(&actions, options)
    }

    fn set_staging_policy(&mut self, policy: sync::StagingPolicy) -> Result<(), RpcError> {
        self.staging_policy = policy;
        Ok(())
    }

    fn staging_filesystem_info(
        &self,
        probe_clones: bool,
    ) -> Result<sync::StagingFilesystemInfo, RpcError> {
        let root = self.root("report staging filesystem capacity")?;
        let info = if probe_clones {
            sync::staging_filesystem_info_with_clone_probe(root)
        } else {
            sync::staging_filesystem_info(root)
        };
        info.map_err(|error| {
            rpc_report_error("report staging filesystem capacity", self.base(), error)
        })
    }

    fn hard_linked_files(&mut self, paths: Vec<PathBuf>) -> Result<HashSet<PathBuf>, RpcError> {
        let root = self.root("find hard-linked files")?;
        let linked = sync::hard_linked_files(root, paths)
            .map_err(|e| rpc_report_error("find hard-linked files", self.base(), e))?;
        self.planned_hard_links = linked.clone();
        Ok(linked)
    }

    fn set_actions(&mut self, actions: Actions) -> Result<(), RpcError> {
        log::debug!("Setting {} actions", actions.len());
        self.reset_actions_context();
        self.validate_actions(&actions)?;
        self.check_apply(&actions, self.apply_options)?;
        self.actions = actions;
        self.actions_ready = true;
        Ok(())
    }

    fn get_signatures(&self) -> Result<Vec<SignatureWithPath>, RpcError> {
        log::debug!("Getting signatures");
        let result = sync::get_signatures_with_config(
            self.root("read signatures")?,
            &self.actions,
            self.tuning.signature_window_config(),
        );
        match result {
            Ok(signatures) => Ok(signatures),
            Err(e) => Err(rpc_report_error("read signatures", self.base(), e)),
        }
    }

    fn begin_detail_stream(
        &mut self,
        signatures: Vec<SignatureWithPath>,
        max_chunk_bytes: u32,
    ) -> Result<DetailStreamId, RpcError> {
        self.accepted_actions("begin detail stream")?;
        if self.detail_stream.is_some() {
            return Err(rpc_error(
                "begin detail stream",
                None,
                "another detail stream is still open",
            ));
        }
        let max_chunk_bytes = clamp_rpc_limit(max_chunk_bytes, self.tuning.detail_chunk_bytes());
        let id = DetailStreamId(self.next_stream_id());
        let producer = DetailProducer::new(
            self.root("begin detail stream")?.clone(),
            self.actions.clone(),
            signatures,
            max_chunk_bytes,
        );
        self.detail_stream = Some((id, producer));
        Ok(id)
    }

    fn next_detail_chunks(
        &mut self,
        stream_id: DetailStreamId,
        max_frames: u32,
        max_payload_bytes: u32,
    ) -> Result<Vec<DetailFrame>, RpcError> {
        let start = Instant::now();
        let max_frames = clamp_rpc_limit(max_frames, self.tuning.detail_batch_frames());
        let max_payload_bytes =
            clamp_rpc_limit(max_payload_bytes, self.tuning.detail_batch_payload_bytes());
        let producer = match &mut self.detail_stream {
            Some((id, producer)) if *id == stream_id => producer,
            _ => {
                return Err(rpc_error(
                    "read detail stream",
                    None,
                    "detail stream does not exist",
                ))
            }
        };
        let frames = producer
            .next_frames(max_frames, max_payload_bytes)
            .map_err(|e| rpc_report_error("read detail stream", self.base(), e))?;
        self.stream_performance.detail_generate_ms += duration_ms(start.elapsed());
        self.stream_performance.detail_batches += 1;
        self.stream_performance
            .detail_transfer
            .record_batch(&frames);
        Ok(frames)
    }

    fn end_detail_stream(&mut self, stream_id: DetailStreamId) -> Result<(), RpcError> {
        if matches!(&self.detail_stream, Some((id, _)) if *id == stream_id) {
            self.detail_stream = None;
        }
        Ok(())
    }

    fn begin_staged_apply(&mut self, attempt_id: String) -> Result<ApplyStreamId, RpcError> {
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
            .map_err(|e| rpc_report_error("validate staged actions", self.base(), e))?;
        let root = self.root("begin staged apply")?.clone();
        sync::preflight_apply_with_policy(
            &root,
            &self.actions,
            self.scan_policy.as_ref(),
            self.apply_options,
        )
        .map_err(|e| rpc_report_error("preflight staged apply", self.base(), e))?;
        let generation = self.generation.as_ref().ok_or_else(|| {
            rpc_error(
                "begin staged apply",
                None,
                "the snapshot generation must be set before applying changes",
            )
        })?;
        let applier = sync::DetailApplier::new(
            root.clone(),
            self.actions.clone(),
            self.all_old.clone(),
            remote_state.clone(),
            attempt_id.clone(),
            self.scan_policy.clone(),
            self.apply_options,
            self.staging_policy,
            self.planned_hard_links.clone(),
        );
        NewJournal {
            side: "remote",
            root: &root,
            state: &remote_state,
            attempt_id: &attempt_id,
            pair: generation,
            actions: &self.actions,
        }
        .create()
        .map_err(|e| rpc_report_error("start staged apply", Some(&remote_state), e))?;

        let id = ApplyStreamId(self.next_stream_id());
        self.staged_apply = Some(StagedApplyState::Preparing {
            attempt_id,
            state_path: remote_state,
            stream: Some((id, applier)),
        });
        Ok(id)
    }

    fn apply_detail_chunks(
        &mut self,
        stream_id: ApplyStreamId,
        frames: Vec<DetailFrame>,
    ) -> Result<(), RpcError> {
        self.stream_performance.apply_batches += 1;
        self.stream_performance.apply_transfer.record_batch(&frames);
        let start = Instant::now();
        let applier = self.preparing_stream(stream_id)?;
        let result = frames
            .into_iter()
            .try_for_each(|frame| applier.apply_frame(frame));
        result.map_err(|e| rpc_report_error("apply detail stream", self.base(), e))?;
        self.stream_performance.apply_frames_ms += duration_ms(start.elapsed());
        Ok(())
    }

    fn apply_file_byte_chunk(
        &mut self,
        stream_id: ApplyStreamId,
        chunk: sync::FileByteChunk,
    ) -> Result<(), RpcError> {
        self.stream_performance.apply_batches += 1;
        self.stream_performance
            .apply_transfer
            .record_file_byte_chunk(chunk.len() as u64);
        let start = Instant::now();
        let result = self
            .preparing_stream(stream_id)?
            .apply_file_byte_chunk(chunk);
        result.map_err(|e| rpc_report_error("apply file byte stream", self.base(), e))?;
        self.stream_performance.apply_frames_ms += duration_ms(start.elapsed());
        Ok(())
    }

    fn finish_staged_prepare(
        &mut self,
        stream_id: ApplyStreamId,
        attempt_id: String,
    ) -> Result<
        (
            sync::PreparedApplyReport,
            sync::StagedMarkerLifecycleProfile,
        ),
        RpcError,
    > {
        let (state_path, applier) = match &mut self.staged_apply {
            Some(StagedApplyState::Preparing {
                attempt_id: active_id,
                state_path,
                stream,
            }) if *active_id == attempt_id
                && matches!(&*stream, Some((active_stream, _)) if *active_stream == stream_id) =>
            {
                let (_, applier) = stream.take().expect("the stream was just matched");
                (state_path.clone(), applier)
            }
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
        let start = Instant::now();
        let (prepared, profile) = applier
            .finish_preparation()
            .map_err(|e| rpc_report_error("finish staged preparation", Some(&state_path), e))?;
        self.stream_performance.apply_finish_ms += duration_ms(start.elapsed());
        let report = prepared.report();
        self.staged_apply = Some(StagedApplyState::Prepared {
            attempt_id,
            state_path,
            prepared,
        });
        Ok((report, profile))
    }

    /// Discard whatever was staged. This even succeeds after a commit has failed, as long
    /// as it did not get to change any files.
    fn abort_staged_apply(&mut self, attempt_id: String) -> Result<(), RpcError> {
        let (active_id, state_path) = match &self.staged_apply {
            Some(
                StagedApplyState::Preparing {
                    attempt_id,
                    state_path,
                    ..
                }
                | StagedApplyState::Prepared {
                    attempt_id,
                    state_path,
                    ..
                }
                | StagedApplyState::Committing {
                    attempt_id,
                    state_path,
                }
                | StagedApplyState::Aborted {
                    attempt_id,
                    state_path,
                },
            ) => (attempt_id, state_path.clone()),
            Some(StagedApplyState::Committed { state_path, .. }) => {
                return Err(rpc_error(
                    "abort staged apply",
                    Some(state_path),
                    "the changes have already been applied",
                ));
            }
            None => {
                return Err(rpc_error(
                    "abort staged apply",
                    None,
                    "no staged apply attempt is active",
                ));
            }
        };
        if *active_id != attempt_id {
            return Err(rpc_error(
                "abort staged apply",
                Some(&state_path),
                "staged apply attempt ID mismatch",
            ));
        }
        if matches!(self.staged_apply, Some(StagedApplyState::Aborted { .. })) {
            return Ok(());
        }
        // Nobody reads the other half of an abandoned exchange.
        self.detail_stream = None;
        // This closes the staged files. From now on, it can only be aborted.
        self.staged_apply = Some(StagedApplyState::Committing {
            attempt_id: attempt_id.clone(),
            state_path: state_path.clone(),
        });
        recovery::abort(&state_path, &attempt_id)
            .map_err(|e| rpc_report_error("abort staged apply", Some(&state_path), e))?;
        self.staged_apply = Some(StagedApplyState::Aborted {
            attempt_id,
            state_path,
        });
        Ok(())
    }

    fn validate_staged_apply(&mut self, attempt_id: String) -> Result<(), RpcError> {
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
            .validate_commit()
            .map_err(|e| rpc_report_error("validate staged apply", Some(state_path), e))
    }

    fn commit_staged_apply(
        &mut self,
        attempt_id: String,
    ) -> Result<sync::StagedCommitProfile, RpcError> {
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
        match prepared.commit() {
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

    fn save_staged_state(
        &mut self,
        attempt_id: String,
    ) -> Result<sync::StagedMarkerLifecycleProfile, RpcError> {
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
            profile = journal::start_state_save(&state_path, &attempt_id)
                .map_err(|e| rpc_report_error("mark staged state save", Some(&state_path), e))?;
            if let Some(StagedApplyState::Committed {
                state_save_started, ..
            }) = &mut self.staged_apply
            {
                *state_save_started = true;
            }
        }
        self.save_locked_snapshot("save staged state", &state_path)?;
        if let Some(StagedApplyState::Committed { state_saved, .. }) = &mut self.staged_apply {
            *state_saved = true;
        }
        Ok(profile)
    }

    fn complete_staged_apply(
        &mut self,
        attempt_id: String,
    ) -> Result<sync::StagedMarkerLifecycleProfile, RpcError> {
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
        let profile = journal::finish(&state_path, &attempt_id)
            .map_err(|e| rpc_report_error("complete staged apply", Some(&state_path), e))?;
        self.staged_apply = None;
        Ok(profile)
    }

    fn stream_performance(&self) -> Result<RemoteStreamProfile, RpcError> {
        Ok(self.stream_performance.clone())
    }

    fn recovery_status(&mut self, remote_id: String) -> Result<recovery::Status, RpcError> {
        let remote_state = self.remote_state_for_id(&remote_id)?;
        let _lock = self.lock_for_recovery(&remote_state)?;
        recovery::Status::read(&remote_state)
            .map_err(|e| rpc_report_error("inspect recovery", Some(&remote_state), e))
    }

    fn clear_interrupted(&mut self, remote_id: String) -> Result<recovery::Status, RpcError> {
        self.check_no_staged_apply("clear recovery")?;
        let remote_state = self.remote_state_for_id(&remote_id)?;
        let _lock = self.lock_for_recovery(&remote_state)?;
        recovery::clear(&remote_state)
            .map_err(|e| rpc_report_error("clear recovery", Some(&remote_state), e))
    }
}

fn acquire_state_lock(state: &Path) -> Result<StateLock, RpcError> {
    StateLock::acquire(state).map_err(|e| rpc_report_error("lock remote state", Some(state), e))
}

/// Start an empty log that only its owner can read, because it names synchronized files.
fn create_log(path: &Path) -> std::io::Result<std::fs::File> {
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(path)?;
    // Logs of earlier releases exist with other modes. The path may also be a device.
    if file.metadata()?.is_file() {
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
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
    let log = create_log(&log_path).map_err(|e| {
        eyre!(
            "{}",
            sync_error::render_error("setup", "open remote server log", Some(log_path.clone()), e,)
        )
    })?;
    simple_logging::log_to(log, log::LevelFilter::Debug);

    log::debug!("in server()");

    let transport = match Transport::accept(tokio::io::stdin(), tokio::io::stdout()).await {
        Ok(transport) => transport,
        Err(error) => {
            log::error!("unable to start the duet protocol: {error}");
            return Err(eyre!("unable to start the duet protocol: {error}"));
        }
    };
    let mut server = DuetServer::new().map_err(|e| {
        eyre!(
            "{}",
            sync_error::render_report("setup", "initialize remote server", None, e)
        )
    })?;

    let result = tokio::task::spawn_blocking(move || serve(&mut server, transport))
        .await
        .map_err(|e| {
            eyre!(
                "{}",
                sync_error::render_error("setup", "run remote server task", None, e)
            )
        })?;
    // The client reports why it stopped, or knows that the connection broke.
    if let Err(error) = result {
        log::error!("RPC server stopped with error: {error}");
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::Action;
    use crate::journal::Phase;
    use crate::scan::location::Location;
    use crate::scan::{self, Change};
    use crate::state::SnapshotFormat;

    fn test_generation() -> PairGeneration {
        PairGeneration {
            pair_id: "0123456789abcdef0123456789abcdef".to_string(),
            generation: 1,
        }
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
            std::fs::write(server.base().unwrap().join(name), name).unwrap();
        }
        std::fs::hard_link(
            server.base().unwrap().join("linked"),
            dir.path().join("alias"),
        )
        .unwrap();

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
        std::fs::hard_link(
            server.base().unwrap().join("single"),
            dir.path().join("late"),
        )
        .unwrap();
        let stream = server.begin_staged_apply("attempt".to_string()).unwrap();
        let error = server
            .finish_staged_prepare(stream, "attempt".to_string())
            .unwrap_err();
        assert!(error.to_string().contains("staging space"), "{}", error);
        server.abort_staged_apply("attempt".to_string()).unwrap();
        server.reset_changes_context();
        assert!(server.planned_hard_links.is_empty());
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
        let mut server = DuetServer::new().unwrap();
        server
            .set_base(base.to_string_lossy().into_owned())
            .unwrap();
        server.remote_state_dir = dir.path().join("state");
        let remote_state = profile::remote_state_in(&server.remote_state_dir, "peer");
        let old = vec![scan::DirEntryWithMeta::test_file("excluded/old".into(), 7)];
        std::fs::create_dir(&server.remote_state_dir).unwrap();
        std::fs::write(&remote_state, crate::state::encode_v1(&old)).unwrap();
        let locations = vec![Location::Include(PathBuf::new())];
        let begin = |server: &mut DuetServer| {
            server
                .begin_state_session("peer".to_string(), Vec::new())
                .unwrap()
        };
        begin(&mut server);

        let changes = server
            .scan_changes(
                ScanScope::new(PathBuf::new(), vec![PathBuf::from("excluded")]),
                locations.clone(),
                Vec::new(),
                BaselineUse::Compare,
                false,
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

        let escaping = PathBuf::from("../escape");
        for (scope, locations) in [
            (
                ScanScope::new(PathBuf::new(), vec![escaping.clone()]),
                locations.clone(),
            ),
            (
                ScanScope::new(escaping.clone(), Vec::new()),
                locations.clone(),
            ),
            (ScanScope::default(), vec![Location::Include(escaping)]),
            // Looking up the rule for the root would panic.
            (ScanScope::default(), Vec::new()),
        ] {
            assert!(server
                .scan_changes(scope, locations, Vec::new(), BaselineUse::Compare, false)
                .is_err());
        }
        assert!(!server.changes_ready);
        assert!(server.scope.excludes.is_empty());
    }

    #[test]
    fn staging_capacity_requires_an_initialized_base() {
        let server = DuetServer::new().unwrap();
        let error = server.staging_filesystem_info(true).unwrap_err();

        assert!(error.to_string().contains("base is not initialized"));
    }

    #[test]
    fn staging_capacity_reports_the_server_base_filesystem() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServer::new().unwrap();
        server
            .set_base(dir.path().to_string_lossy().into_owned())
            .unwrap();

        let info = server.staging_filesystem_info(true).unwrap();
        assert!(info.total_bytes > 0);
        assert!(info.block_size > 0);
        assert!(info.available_bytes <= info.total_bytes);
    }

    #[test]
    fn staging_policy_is_host_local_and_survives_wave_action_changes() {
        let mut server = DuetServer::new().unwrap();
        let policy = sync::StagingPolicy {
            limit_bytes: Some(123),
            reserve: sync::StagingReserve::Bytes(456),
        };

        server.set_staging_policy(policy).unwrap();
        server.reset_actions_context();
        assert_eq!(server.staging_policy, policy);

        server.reset_changes_context();
        assert_eq!(server.staging_policy, sync::StagingPolicy::default());
    }

    fn added_file(path: &str, contents: &[u8]) -> scan::DirEntryWithMeta {
        let checksum = adler32::adler32(contents).unwrap();
        let size = contents.len() as u64;
        let mut entry = scan::DirEntryWithMeta::test_file_with_size(path.into(), size, checksum);
        entry.set_digest(Some(sync::content_digest(contents)));
        entry
    }

    /// The phase of the only journal, if there is one.
    fn phase_of(state: &Path) -> Option<Phase> {
        let mut interrupted = recovery::inspect(state).unwrap();
        assert!(interrupted.len() <= 1);
        interrupted.pop().map(|journal| journal.phase)
    }

    fn staged_server(dir: &tempfile::TempDir) -> DuetServer {
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();
        let mut server = DuetServer::new().unwrap();
        server.root = Some(SyncRoot::open(&base).unwrap());
        server.remote_id = "peer".to_string();
        server.remote_state_dir = dir.path().join("state");
        server.lock_state(&dir.path().join("state/peer")).unwrap();
        server.changes_ready = true;
        server.actions_ready = true;
        server.generation = Some(test_generation());
        server
    }

    #[test]
    fn baselines_only_change_in_the_scope_of_the_scan() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime_guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        server.actions_ready = false;
        server.session_id = Some("peer".to_string());
        let base = server.base().unwrap().to_path_buf();
        std::fs::create_dir_all(base.join("scope/skip")).unwrap();
        for path in ["other", "scope/in", "scope/skip/a"] {
            std::fs::write(base.join(path), b"contents").unwrap();
        }
        let state = server.remote_state_for_id("peer").unwrap();
        let recorded: Entries = ["other", "scope/in", "scope/skip/a"]
            .map(|path| added_file(path, b"old"))
            .into();
        crate::state::save_entries(&state, &recorded).unwrap();
        let before = std::fs::read(&state).unwrap();

        for (scope, outside) in [
            (
                ScanScope::new(PathBuf::from("scope"), Vec::new()),
                &["other", "scoped"][..],
            ),
            (
                ScanScope::new(PathBuf::new(), vec![PathBuf::from("scope/skip")]),
                &["scope/skip/a", "scope/skip"],
            ),
        ] {
            let locations = vec![Location::Include(PathBuf::new())];
            server
                .scan_changes(
                    scope,
                    locations,
                    Vec::new(),
                    BaselineUse::OutsideScope,
                    false,
                )
                .unwrap();
            let digest = |server: &DuetServer| crate::baseline::digest(&server.all_old);
            let unchanged = digest(&server);
            for path in outside {
                let mut pending = vec![
                    Change::Removed(added_file("scope/in", b"old")),
                    Change::Removed(added_file(path, b"wrong")),
                ];
                pending.sort();
                let error = server.set_migration_baseline(pending).unwrap_err();
                let error = error.to_string();
                assert!(error.contains("outside the scope"), "{}", error);
                assert_eq!(digest(&server), unchanged);
                assert_eq!(std::fs::read(&state).unwrap(), before);
            }
            let pending = vec![Change::Removed(added_file("scope/in", b"older"))];
            server.set_migration_baseline(pending).unwrap();
            assert_ne!(digest(&server), unchanged);
        }
    }

    #[test]
    fn staged_prepare_rejects_wrong_ids_and_does_not_mutate_targets() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        std::fs::write(server.base().unwrap().join("sentinel"), b"unchanged").unwrap();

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

        assert_eq!(report.0.action_count, 0);
        assert!(server
            .validate_staged_apply("wrong-attempt".to_string())
            .is_err());
        server
            .validate_staged_apply("attempt-1".to_string())
            .unwrap();
        assert_eq!(
            std::fs::read(server.base().unwrap().join("sentinel")).unwrap(),
            b"unchanged"
        );
        let state = server.remote_state_for_id("peer").unwrap();
        assert_eq!(phase_of(&state), Some(Phase::Prepared));

        server.abort_staged_apply("attempt-1".to_string()).unwrap();
        assert!(server
            .validate_staged_apply("attempt-1".to_string())
            .is_err());
    }

    #[test]
    fn staged_abort_cleans_marker_and_is_safely_idempotent() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        let contents = b"staged payload";
        server.actions = vec![Action::Local(Change::Added(added_file(
            "staged.txt",
            contents,
        )))];
        let stream = server.begin_staged_apply("attempt-1".to_string()).unwrap();
        server
            .apply_detail_chunks(
                stream,
                vec![DetailFrame {
                    action_index: 0,
                    payload: sync::DetailPayload::FileBegin,
                }],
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
        assert!(!server.base().unwrap().join("staged.txt").exists());
        assert!(std::fs::read_dir(server.base().unwrap())
            .unwrap()
            .any(|entry| entry
                .unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with(".duet-stage-")));

        std::fs::write(server.base().unwrap().join("staged.txt"), b"race").unwrap();
        assert!(server
            .validate_staged_apply("attempt-1".to_string())
            .is_err());
        std::fs::remove_file(server.base().unwrap().join("staged.txt")).unwrap();
        server
            .validate_staged_apply("attempt-1".to_string())
            .unwrap();

        server.abort_staged_apply("attempt-1".to_string()).unwrap();
        assert_eq!(phase_of(&state), None);
        assert!(!std::fs::read_dir(server.base().unwrap())
            .unwrap()
            .any(|entry| entry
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

        server.save_staged_state("attempt-1".to_string()).unwrap();
        let state = server.remote_state_for_id("peer").unwrap();
        assert_eq!(phase_of(&state), Some(Phase::StateSave));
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
        assert_eq!(phase_of(&state), None);
        assert!(server.staged_apply.is_none());
    }

    #[test]
    fn active_staged_apply_keeps_its_context_and_state_lock() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime_guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        let base = server.base().unwrap().to_path_buf();
        let state_dir = server.remote_state_dir.clone();
        let other_base = dir.path().join("other-base");
        std::fs::create_dir(&other_base).unwrap();
        let retained = scan::DirEntryWithMeta::test_file(PathBuf::from("retained"), 7);
        server.all_old = vec![retained.clone()];
        server.session_id = Some("peer".to_string());

        let assert_switches_refused = |server: &mut DuetServer| {
            let locations = || vec![Location::Include(PathBuf::new())];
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
                    .scan_changes(
                        ScanScope::default(),
                        locations(),
                        Vec::new(),
                        BaselineUse::Compare,
                        false,
                    )
                    .map(|_| ()),
                server.prepare_migration().map(|_| ()),
                server.reconcile_scope().map(|_| ()),
                server.baseline_contents(false).map(|_| ()),
                server.set_migration_baseline(Vec::new()),
                server.save_unchanged_state(),
                server.settle_interrupted(true),
            ];
            for result in results {
                let error = result.unwrap_err().to_string();
                assert!(error.contains("already active"), "{}", error);
            }
            assert_eq!(server.base().unwrap(), base);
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
        server.save_staged_state(attempt()).unwrap();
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
    fn staged_marker_calls_preserve_state_transitions_and_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        let stream = server.begin_staged_apply("attempt-1".to_string()).unwrap();

        let (report, prepare_profile) = server
            .finish_staged_prepare(stream, "attempt-1".to_string())
            .unwrap();
        assert_eq!(report.action_count, 0);
        assert!(prepare_profile.preparing_to_prepared_us > 0);
        server.commit_staged_apply("attempt-1".to_string()).unwrap();

        let save_profile = server.save_staged_state("attempt-1".to_string()).unwrap();
        assert!(save_profile.committed_to_state_save_us > 0);
        let repeated = server.save_staged_state("attempt-1".to_string()).unwrap();
        assert_eq!(repeated, sync::StagedMarkerLifecycleProfile::default());

        let state = server.remote_state_for_id("peer").unwrap();
        let finish_profile = server
            .complete_staged_apply("attempt-1".to_string())
            .unwrap();
        assert!(finish_profile.state_save_to_finished_us > 0);
        assert!(finish_profile.marker_unlink_us > 0);
        assert!(finish_profile.marker_parent_sync_us > 0);
        assert_eq!(phase_of(&state), None);
        assert!(server.staged_apply.is_none());
    }

    #[test]
    fn interrupted_syncs_are_settled_or_cleared_by_state_file() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime_guard = runtime.enter();
        for (clear, commit) in [(false, false), (false, true), (true, false), (true, true)] {
            let dir = tempfile::tempdir().unwrap();
            let mut crashed = staged_server(&dir);
            let stream = crashed.begin_staged_apply("attempt".to_string()).unwrap();
            crashed
                .finish_staged_prepare(stream, "attempt".to_string())
                .unwrap();
            if commit {
                crashed.commit_staged_apply("attempt".to_string()).unwrap();
            }
            drop(crashed);

            let mut server = DuetServer::new().unwrap();
            server.remote_state_dir = dir.path().join("state");
            let state = server.remote_state_for_id("peer").unwrap();
            let other = server.recovery_status("other".to_string()).unwrap();
            assert_eq!(other, recovery::Status::default());
            let status = server.recovery_status("peer".to_string()).unwrap();
            assert_eq!(status.interrupted.len(), 1);
            assert_eq!(status.interrupted[0].phase.may_have_changed_files(), commit);
            if clear {
                let cleared = server.clear_interrupted("peer".to_string()).unwrap();
                assert!(!cleared.has_journals());
                assert_eq!(cleared.needs_reconciliation, commit);
            } else {
                assert!(server.settle_interrupted(commit).is_err());
                let base = dir.path().join("base").to_string_lossy().into_owned();
                server.set_base(base).unwrap();
                let session = server
                    .begin_state_session("peer".to_string(), Vec::new())
                    .unwrap();
                assert_eq!(session.interrupted, status.interrupted);
                server.settle_interrupted(commit).unwrap();
            }

            assert_eq!(phase_of(&state), None);
            let summary = crate::state::load_summary(&state).unwrap();
            assert_eq!(
                summary
                    .and_then(|summary| summary.header)
                    .map_or(false, |header| header.needs_reconciliation()),
                commit
            );
        }
    }

    #[test]
    fn select_remote_state_id_preserves_existing_legacy_state() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServer::new().unwrap();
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
        let mut server = DuetServer::new().unwrap();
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
        let mut server = DuetServer::new().unwrap();
        server.remote_state_dir = dir.path().to_path_buf();

        assert_eq!(
            server
                .select_remote_state_id("stable".to_string(), Some("legacy".to_string()))
                .unwrap(),
            "stable"
        );
    }

    #[test]
    fn state_stays_locked_from_the_first_call_until_the_server_exits() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime_guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();
        let new_server = || {
            let mut server = DuetServer::new().unwrap();
            server
                .set_base(base.to_string_lossy().into_owned())
                .unwrap();
            server.remote_state_dir = dir.path().join("state");
            server
        };
        let locations = || vec![Location::Include(PathBuf::new())];
        let refused = |result: Result<(), RpcError>| {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("already running"), "{}", error);
        };

        let mut current = new_server();
        current
            .begin_state_session("peer".to_string(), Vec::new())
            .unwrap();
        let mut other = new_server();
        let begin = |server: &mut DuetServer, name: &str| {
            server
                .begin_state_session(name.to_string(), Vec::new())
                .map(|_| ())
        };
        refused(begin(&mut other, "peer"));
        refused(other.recovery_status("peer".to_string()).map(|_| ()));
        begin(&mut other, "other").unwrap();

        // The session itself can go on.
        current
            .scan_changes(
                ScanScope::default(),
                locations(),
                Vec::new(),
                BaselineUse::Compare,
                false,
            )
            .unwrap();
        current.recovery_status("peer".to_string()).unwrap();
        // Recovering another state neither takes over nor gives up the session's lock.
        refused(current.recovery_status("other".to_string()).map(|_| ()));
        current.recovery_status("third".to_string()).unwrap();
        current.clear_interrupted("third".to_string()).unwrap();
        new_server().recovery_status("third".to_string()).unwrap();
        refused(new_server().recovery_status("peer".to_string()).map(|_| ()));
        drop(current);
        begin(&mut other, "peer").unwrap();
        refused(begin(&mut new_server(), "peer"));
    }

    #[test]
    fn saves_need_a_generation_and_unchanged_saves_no_actions() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = DuetServer::new().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();
        server.root = Some(SyncRoot::open(&base).unwrap());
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
        assert_eq!(
            header.canonical_root,
            Some(server.base().unwrap().to_path_buf())
        );
        assert_eq!(header.saved_at, 1234);

        server.actions_ready = true;
        assert!(server.save_unchanged_state().is_err());
    }

    #[test]
    fn negotiate_sync_tuning_stores_clamped_intersection() {
        let mut server = DuetServer::new().unwrap();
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

        let mut server = DuetServer::new().unwrap();
        server.root = Some(SyncRoot::open(&base).unwrap());
        server.remote_id = "remote-peer".to_string();
        server.remote_state_dir = dir.path().join("state");

        let actions = || vec![Action::Local(Change::Added(added_file("a.txt", b"")))];
        let options = sync::ApplyOptions::default;
        let results = [
            server.set_actions(actions()),
            server.preflight_apply(actions(), options()),
            server
                .removal_blocker_report(actions(), options())
                .map(|_| ()),
            server
                .begin_staged_apply("attempt-1".to_string())
                .map(|_| ()),
            server.preflight_state_save(),
            server.save_unchanged_state(),
            server.set_state_generation(test_generation()),
            server.prepare_migration().map(|_| ()),
            server.reconcile_scope().map(|_| ()),
            server.baseline_contents(false).map(|_| ()),
            server.set_migration_baseline(Vec::new()),
        ];
        for result in results {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("changes must be requested"), "{}", error);
        }
        assert!(server.actions.is_empty());
        assert!(server.staged_apply.is_none());
        let error = server
            .scan_changes(
                ScanScope::default(),
                vec![Location::Include(PathBuf::new())],
                Vec::new(),
                BaselineUse::Compare,
                false,
            )
            .map(|_| ())
            .unwrap_err()
            .to_string();
        assert!(error.contains("no state session"), "{}", error);
    }

    #[test]
    fn base_and_state_dir_changes_invalidate_scan_context() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let other_base = dir.path().join("other-base");
        std::fs::create_dir(&base).unwrap();
        std::fs::create_dir(&other_base).unwrap();

        let mut server = DuetServer::new().unwrap();
        server.root = Some(SyncRoot::open(&base).unwrap());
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

        let mut server = DuetServer::new().unwrap();
        server.root = Some(SyncRoot::open(&base).unwrap());
        server.remote_id = "remote-peer".to_string();
        server.changes_ready = true;
        server.remote_state_dir = dir.path().join("state");

        let results = [
            server
                .begin_staged_apply("attempt-1".to_string())
                .map(|_| ()),
            server.begin_detail_stream(Vec::new(), 1024).map(|_| ()),
        ];
        for result in results {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("actions must be set"), "{}", error);
        }
    }

    #[test]
    fn set_actions_does_not_store_actions_when_preflight_fails() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let state_file = dir.path().join("not-a-directory");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(&state_file, b"file").unwrap();

        let mut server = DuetServer::new().unwrap();
        server.root = Some(SyncRoot::open(&base).unwrap());
        server.remote_id = "remote-peer".to_string();
        server.changes_ready = true;
        server.remote_state_dir = state_file;
        server.actions = vec![Action::Local(Change::Removed(
            scan::DirEntryWithMeta::test_file(PathBuf::from("old.txt"), 0),
        ))];
        server.actions_ready = true;
        let actions = vec![Action::Local(Change::Added(added_file("a.txt", b"")))];

        assert!(server.set_actions(actions).is_err());
        assert!(server.actions.is_empty());
        assert!(!server.actions_ready);
    }

    #[test]
    fn preflight_report_uses_remote_prune_patterns() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(base.join("removed/__pycache__")).unwrap();

        let mut server = DuetServer::new().unwrap();
        server.root = Some(SyncRoot::open(&base).unwrap());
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
            .removal_blocker_report(actions, sync::ApplyOptions::default())
            .unwrap();

        assert_eq!(report.blockers.len(), 1);
        assert_eq!(report.blockers[0].kind, sync::RemovalBlockerType::Prune);
        assert_eq!(report.blockers[0].pattern.as_deref(), Some("__pycache__"));
        assert!(report.blockers[0].prunable);
    }

    #[test]
    fn only_one_detail_stream_can_be_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        std::fs::write(server.base().unwrap().join("file"), b"contents").unwrap();
        server.actions = vec![Action::Remote(Change::Added(added_file(
            "file",
            b"contents",
        )))];

        let first = server.begin_detail_stream(Vec::new(), 1024).unwrap();
        let error = server.begin_detail_stream(Vec::new(), 1024).unwrap_err();
        assert!(error.to_string().contains("still open"), "{}", error);
        assert!(!server
            .next_detail_chunks(first, 1024, 1024)
            .unwrap()
            .is_empty());

        // Other streams are not affected, and closing one twice is harmless.
        server
            .end_detail_stream(DetailStreamId(first.0 + 1))
            .unwrap();
        server.next_detail_chunks(first, 1024, 1024).unwrap();
        server.end_detail_stream(first).unwrap();
        server.end_detail_stream(first).unwrap();
        assert!(server.next_detail_chunks(first, 1024, 1024).is_err());

        // An abandoned attempt gives up its stream, too.
        let second = server.begin_detail_stream(Vec::new(), 1024).unwrap();
        assert_ne!(first, second);
        server.begin_staged_apply("attempt-1".to_string()).unwrap();
        assert!(server.begin_staged_apply("attempt-2".to_string()).is_err());
        server.abort_staged_apply("attempt-1".to_string()).unwrap();
        server.begin_detail_stream(Vec::new(), 1024).unwrap();
    }

    #[test]
    fn logs_are_readable_by_their_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("remote.log");
        for existing in [false, true] {
            if existing {
                std::fs::write(&path, b"old").unwrap();
                std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            drop(create_log(&path).unwrap());
            let metadata = std::fs::metadata(&path).unwrap();
            assert_eq!(metadata.permissions().mode() & 0o7777, 0o600);
            assert_eq!(metadata.len(), 0);
        }
        create_log(Path::new("/dev/null")).unwrap();
    }

    /// Run a server in this process, as `duet --server` does.
    async fn connected_client() -> (Client, tokio::task::JoinHandle<RpcResult<()>>) {
        let (client, server) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let serving = tokio::spawn(async move {
            let transport = Transport::accept(reader, writer).await?;
            let mut server = DuetServer::new().unwrap();
            tokio::task::spawn_blocking(move || serve(&mut server, transport))
                .await
                .unwrap()
        });
        let (reader, writer) = tokio::io::split(client);
        let timeout = std::time::Duration::from_secs(20);
        let transport = Transport::connect(reader, writer, timeout).await.unwrap();
        (Client::new(transport), serving)
    }

    #[tokio::test]
    async fn clients_get_results_and_errors_from_the_server() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("file"), b"contents").unwrap();
        let (client, serving) = connected_client().await;

        let info = client.server_info().await.unwrap();
        assert_eq!(info.duet_version, built_info::PKG_VERSION);
        let error = client.staging_filesystem_info(false).await.unwrap_err();
        assert_eq!(error.kind, RpcErrorKind::Operation);
        assert!(error.to_string().contains("not initialized"), "{}", error);

        // A failed call leaves the connection usable.
        let base = dir.path().to_string_lossy().into_owned();
        client.set_base(base).await.unwrap();
        client
            .set_remote_state_dir(dir.path().join("state"))
            .await
            .unwrap();
        client
            .begin_state_session("peer".to_string(), Vec::new())
            .await
            .unwrap();
        let scan = client
            .scan_changes(
                ScanScope::default(),
                vec![Location::Include(PathBuf::new())],
                Vec::new(),
                BaselineUse::Compare,
                false,
            )
            .await
            .unwrap();
        assert!(!scan.migration_needed);
        assert!(scan
            .changes
            .iter()
            .any(|change| change.path() == Path::new("file")));

        drop(client);
        serving.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn clients_report_a_server_that_disappears() {
        let (client, server) = tokio::io::duplex(4096);
        let (reader, writer) = tokio::io::split(server);
        let accept = Transport::accept(reader, writer);
        let (reader, writer) = tokio::io::split(client);
        let timeout = std::time::Duration::from_secs(20);
        let connect = Transport::connect(reader, writer, timeout);
        let (transport, server) = tokio::join!(connect, accept);
        let client = Client::new(transport.unwrap());
        let mut server = server.unwrap();

        let receive = async {
            server.receive::<Request>().await.unwrap().unwrap();
            drop(server);
        };
        let (result, ()) = tokio::join!(client.server_info(), receive);

        assert_eq!(result.unwrap_err().kind, RpcErrorKind::Disconnected);
        assert!(client.server_info().await.is_err());
    }

    #[test]
    fn only_aborting_the_active_attempt_ends_the_detail_stream() {
        let dir = tempfile::tempdir().unwrap();
        let mut server = staged_server(&dir);
        for prepare in [false, true] {
            let stream = server.begin_staged_apply("attempt".to_string()).unwrap();
            let details = server.begin_detail_stream(Vec::new(), 1024).unwrap();
            if prepare {
                server
                    .finish_staged_prepare(stream, "attempt".to_string())
                    .unwrap();
            }

            assert!(server.abort_staged_apply("other".to_string()).is_err());
            assert!(server.next_detail_chunks(details, 1, 1024).is_ok());

            server.abort_staged_apply("attempt".to_string()).unwrap();
            assert!(server.next_detail_chunks(details, 1, 1024).is_err());
        }
    }

    #[test]
    fn requests_use_the_base_that_was_opened_first() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let _runtime_guard = runtime.enter();
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("original"), b"original").unwrap();
        let mut server = DuetServer::new().unwrap();
        server
            .set_base(base.to_string_lossy().into_owned())
            .unwrap();
        server.remote_state_dir = dir.path().join("state");

        std::fs::rename(&base, dir.path().join("moved")).unwrap();
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("replacement"), b"replacement").unwrap();

        server
            .begin_state_session("peer".to_string(), Vec::new())
            .unwrap();
        let scanned = server
            .scan_changes(
                ScanScope::default(),
                vec![Location::Include(PathBuf::new())],
                Vec::new(),
                BaselineUse::Compare,
                false,
            )
            .unwrap();
        let [Change::Added(entry)] = &scanned.changes[..] else {
            panic!("unexpected changes {:?}", scanned.changes);
        };
        assert_eq!(entry.path(), Path::new("original"));
        assert_eq!(entry.digest(), Some(sync::content_digest(b"original")));
        // The snapshot would describe the directory that is there now.
        server.set_state_generation(test_generation()).unwrap();
        let error = server.save_unchanged_state().unwrap_err().to_string();
        assert!(error.contains("was replaced during the sync"), "{}", error);
        assert!(!server.remote_state_for_id("peer").unwrap().exists());
    }
}
