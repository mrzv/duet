use std::cell::Cell;
use std::collections::{hash_map::DefaultHasher, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Component, Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use color_eyre::eyre::{eyre, Result, WrapErr};
use colored::*;
use openssh::{ControlPersist, KnownHosts, Session, SessionBuilder};

use crate::actions::{num_identical, num_unresolved_conflicts, reverse, Action, Actions};
use crate::baseline::{self, BaselineDigest, BaselineUse};
use crate::cli::SyncOptions;
use crate::inbound;
use crate::journal::{self, NewJournal};
use crate::performance::{
    DetailTransferStats, PerformanceProfile, StagingProfile, StreamingProfile,
};
use crate::profile::{self, ProfileSource};
use crate::progress;
use crate::recovery;
use crate::remote;
use crate::resolution::{self, AllResolution};
use crate::root::SyncRoot;
use crate::rpc::{self, RpcError};
use crate::scan::{self, Change};
use crate::session::{
    self, EntryCounts, PairGeneration, PlannedDeletions, StateLock, StateSession,
};
use crate::state;
use crate::sync as sync_ops;
use crate::sync_error;
use crate::utils;

const PROFILE_ERROR_CODE: u8 = 2;
const SSH_ERROR_CODE: u8 = 3;
const SERVER_ERROR_CODE: u8 = 4;
const CTRLC_CODE: u8 = 6;
const TEST_PAUSE_AFTER_STAGED_PREPARE_MS: &str = "DUET_TEST_PAUSE_AFTER_STAGED_PREPARE_MS";
const TEST_PAUSE_AFTER_STAGED_COMMIT_MS: &str = "DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS";
const TEST_PAUSE_BEFORE_UNCHANGED_SAVE_MS: &str = "DUET_TEST_PAUSE_BEFORE_UNCHANGED_SAVE_MS";
const NOTHING_MODIFIED: &str = "Sync stopped before modifying any files.";
const FILE_BYTE_CHUNK_RPC_THRESHOLD: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SyncOutcome {
    Success,
    UserAbort,
    Interrupted,
}

#[repr(u8)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptPhase {
    PreCommit = 0,
    CancelRequested = 1,
    Committed = 2,
    CommittedInterrupted = 3,
    Complete = 4,
    CompleteInterrupted = 5,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InterruptRequest {
    Cancel,
    Deferred,
    Force,
}

#[derive(Clone)]
struct InterruptState {
    phase: Arc<AtomicU8>,
    local_server_process_group: Arc<AtomicI32>,
}

impl InterruptState {
    fn new() -> Self {
        Self {
            phase: Arc::new(AtomicU8::new(InterruptPhase::PreCommit as u8)),
            local_server_process_group: Arc::new(AtomicI32::new(0)),
        }
    }

    fn request_interrupt(&self) -> InterruptRequest {
        loop {
            let phase = self.phase.load(Ordering::SeqCst);
            let (next, result) = match phase {
                x if x == InterruptPhase::PreCommit as u8 => {
                    (InterruptPhase::CancelRequested, InterruptRequest::Cancel)
                }
                x if x == InterruptPhase::Committed as u8 => (
                    InterruptPhase::CommittedInterrupted,
                    InterruptRequest::Deferred,
                ),
                x if x == InterruptPhase::Complete as u8 => (
                    InterruptPhase::CompleteInterrupted,
                    InterruptRequest::Deferred,
                ),
                x if x == InterruptPhase::CancelRequested as u8
                    || x == InterruptPhase::CommittedInterrupted as u8
                    || x == InterruptPhase::CompleteInterrupted as u8 =>
                {
                    return InterruptRequest::Force;
                }
                _ => unreachable!("invalid interrupt phase"),
            };
            if self
                .phase
                .compare_exchange(phase, next as u8, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return result;
            }
        }
    }

    fn is_cancel_requested(&self) -> bool {
        self.phase.load(Ordering::SeqCst) == InterruptPhase::CancelRequested as u8
    }

    fn try_begin_commit(&self) -> bool {
        self.phase
            .compare_exchange(
                InterruptPhase::PreCommit as u8,
                InterruptPhase::Committed as u8,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_ok()
    }

    fn try_reset_after_checkpoint(&self) -> bool {
        match self.phase.compare_exchange(
            InterruptPhase::Committed as u8,
            InterruptPhase::PreCommit as u8,
            Ordering::SeqCst,
            Ordering::SeqCst,
        ) {
            Ok(_) => !self.is_cancel_requested(),
            Err(phase) if phase == InterruptPhase::CommittedInterrupted as u8 => false,
            Err(phase) if phase == InterruptPhase::CancelRequested as u8 => false,
            Err(phase) => unreachable!("invalid interrupt phase at checkpoint: {}", phase),
        }
    }

    fn complete(&self) -> bool {
        loop {
            let phase = self.phase.load(Ordering::SeqCst);
            let next = match phase {
                x if x == InterruptPhase::PreCommit as u8
                    || x == InterruptPhase::Committed as u8 =>
                {
                    InterruptPhase::Complete
                }
                x if x == InterruptPhase::CommittedInterrupted as u8 => {
                    InterruptPhase::CompleteInterrupted
                }
                x if x == InterruptPhase::CancelRequested as u8 => return true,
                _ => return false,
            };
            if self
                .phase
                .compare_exchange(phase, next as u8, Ordering::SeqCst, Ordering::SeqCst)
                .is_ok()
            {
                return false;
            }
        }
    }

    #[cfg(unix)]
    fn register_local_server(&self, server: &remote::Server<'_>) {
        self.local_server_process_group
            .store(server.local_process_group().unwrap_or(0), Ordering::SeqCst);
    }

    #[cfg(not(unix))]
    fn register_local_server(&self, _server: &remote::Server<'_>) {}

    fn clear_local_server(&self) {
        self.local_server_process_group.store(0, Ordering::SeqCst);
    }

    #[cfg(unix)]
    fn force_stop_local_server(&self) {
        let process_group = self.local_server_process_group.load(Ordering::SeqCst);
        if process_group > 0 {
            unsafe {
                libc::kill(-process_group, libc::SIGKILL);
            }
        }
    }

    #[cfg(not(unix))]
    fn force_stop_local_server(&self) {}
}

struct SyncContext {
    profile: profile::Profile,
    local_id: String,
    legacy_local_id: Option<String>,
    local_base: PathBuf,
    remote_base: String,
    remote_server: Option<String>,
    remote_cmd: String,
    scope: scan::ScanScope,
    local_state: PathBuf,
    remote_state_dir: Option<PathBuf>,
    server_log: PathBuf,
}

struct LocalIds {
    stable: String,
    legacy: Option<String>,
}

fn apply_profile_staging_reserve(
    options: &mut SyncOptions,
    profile_reserve: Option<sync_ops::StagingReserve>,
) {
    if options.staging_reserve_explicit {
        return;
    }
    if let Some(reserve) = profile_reserve {
        options.staging_policy.reserve = reserve;
        options.staging_policy_explicit = true;
    }
}

/// How far a sync got, which decides what to tell the user if it stops.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SyncProgress {
    /// Errors speak for themselves.
    Planning,
    /// No files are being changed, but earlier waves may be complete.
    Preparing {
        completed_waves: usize,
    },
    Committing,
}

impl SyncProgress {
    /// Wrap an error with what this means for the synchronized files. `command` repeats the sync.
    fn wrap_error(
        self,
        error: color_eyre::eyre::Report,
        command: Option<&str>,
    ) -> color_eyre::eyre::Report {
        match self {
            Self::Planning => error,
            Self::Preparing { completed_waves: 0 } => error.wrap_err(NOTHING_MODIFIED),
            Self::Preparing { .. } => {
                let advice = match command {
                    Some(cmd) => sync_error::Advice::next("continue with:", [cmd.to_string()]),
                    None => sync_error::Advice::hint("Run duet again on this profile to continue."),
                };
                sync_error::wrap_with_advice(
                    error,
                    "Sync stopped early. Everything applied so far is complete and saved.",
                    advice,
                )
            }
            Self::Committing => {
                let advice = match command {
                    Some(cmd) => sync_error::Advice::next(
                        "recover and reconcile automatically with:",
                        [cmd.to_string()],
                    ),
                    None => sync_error::Advice::hint(
                        "Run duet again on this profile to automatically recover and reconcile \
                         any remaining differences.",
                    ),
                };
                sync_error::wrap_with_advice(
                    error,
                    "Sync was interrupted while applying changes.",
                    advice,
                )
            }
        }
    }

    /// Explain an interrupt printed to stdout. `command` repeats the sync.
    fn explain_interrupt(self, command: Option<&str>) -> String {
        match self {
            Self::Planning | Self::Preparing { completed_waves: 0 } => NOTHING_MODIFIED.to_string(),
            Self::Preparing { .. } => match command {
                Some(cmd) => format!(
                    "Sync stopped early. Everything applied so far is complete and saved.\n\n\
                     Next: continue with:\n  {cmd}"
                ),
                None => "Sync stopped early. Everything applied so far is complete and saved. \
                         Run duet again on this profile to continue."
                    .to_string(),
            },
            Self::Committing => match command {
                Some(cmd) => format!(
                    "Sync was interrupted while applying changes.\n\n\
                     Next: recover and reconcile automatically with:\n  {cmd}"
                ),
                None => "Sync was interrupted while applying changes. Run duet again on this \
                         profile to automatically recover and reconcile any remaining differences."
                    .to_string(),
            },
        }
    }
}

/// The runnable command that syncs a profile in full, if it can be quoted safely.
fn sync_command(source: &ProfileSource) -> Option<String> {
    match source {
        ProfileSource::Named(name) => {
            sync_error::shell_quote(name).map(|quoted| format!("duet {quoted}"))
        }
        ProfileSource::File(path) => {
            sync_error::shell_quote_path(path).map(|quoted| format!("duet --profile-file {quoted}"))
        }
    }
}

/// Profile-aware recovery commands for `duet recover` / `duet recover --clear`.
fn recovery_advice(
    source: &ProfileSource,
    state: Option<&Path>,
    remote: bool,
) -> sync_error::Advice {
    let commands = match source {
        ProfileSource::Named(name) => sync_error::shell_quote(name).map(|quoted| {
            if remote {
                vec![
                    format!("duet recover --remote {quoted}"),
                    format!("duet recover --clear --remote {quoted}"),
                ]
            } else {
                vec![
                    format!("duet recover {quoted}"),
                    format!("duet recover --clear {quoted}"),
                ]
            }
        }),
        ProfileSource::File(_) => state.and_then(sync_error::shell_quote_path).map(|quoted| {
            vec![
                format!("duet recover {quoted}"),
                format!("duet recover --clear {quoted}"),
            ]
        }),
    };
    match commands {
        Some(cmds) => sync_error::Advice::next("inspect or clear the recovery state with:", cmds),
        None => sync_error::Advice::next(
            "inspect or clear the recovery state with duet recover for this profile.",
            [],
        ),
    }
}

/// Replace any generic or server-local recovery `Next` advice with profile-aware
/// commands (or a prose `Next` fallback that still suppresses server-local paths).
fn wrap_recovery_error(
    error: color_eyre::eyre::Report,
    context: &str,
    source: &ProfileSource,
    state: Option<&Path>,
    remote: bool,
) -> color_eyre::eyre::Report {
    let is_recovery = sync_error::has_next_advice(&error)
        || error.chain().any(|cause| {
            cause
                .to_string()
                .contains("cannot recover from an interrupted sync")
        });
    if is_recovery {
        sync_error::wrap_with_advice(error, context, recovery_advice(source, state, remote))
    } else {
        error
    }
}

pub async fn sync(
    source: ProfileSource,
    path: Option<PathBuf>,
    options: SyncOptions,
) -> Result<SyncOutcome> {
    let command = sync_command(&source);
    let progress = Cell::new(SyncProgress::Planning);
    let result = run_sync(source, path, options, command.as_deref(), &progress).await;
    match result {
        Ok(SyncOutcome::Interrupted) => {
            println!("{}", progress.get().explain_interrupt(command.as_deref()));
            Ok(SyncOutcome::Interrupted)
        }
        Ok(outcome) => Ok(outcome),
        Err(error) => Err(progress.get().wrap_error(error, command.as_deref())),
    }
}

async fn run_sync(
    source: ProfileSource,
    path: Option<PathBuf>,
    mut options: SyncOptions,
    command: Option<&str>,
    progress: &Cell<SyncProgress>,
) -> Result<SyncOutcome> {
    let interrupt = InterruptState::new();
    install_ctrlc_handler(interrupt.clone())?;
    let total_start = Instant::now();
    let profiling_enabled =
        options.profile_performance || options.profile_performance_json.is_some();
    let mut performance = PerformanceProfile::default();

    let setup_start = Instant::now();
    env_logger::init();

    let context = prepare_context(source.clone(), path, &options.excludes)?;
    let _state_lock = StateLock::acquire(&context.local_state)?;
    let local_root = session::open_root(&context.local_base)?;
    let local_session = StateSession::open(
        &context.local_state,
        &local_root,
        &context.profile.mountpoints,
    )
    .map_err(|error| {
        wrap_recovery_error(
            error,
            "Couldn't open local state",
            &source,
            Some(&context.local_state),
            false,
        )
    })?;
    local_session.check_root("local", options.allow_root_change)?;
    performance.record_phase("setup", setup_start.elapsed());
    if interrupt.is_cancel_requested() {
        return Ok(SyncOutcome::Interrupted);
    }

    let SyncContext {
        profile: prf,
        local_id,
        legacy_local_id,
        local_base: _,
        remote_base,
        remote_server,
        remote_cmd,
        scope,
        local_state,
        remote_state_dir,
        server_log,
    } = context;
    apply_profile_staging_reserve(&mut options, prf.staging_reserve);
    let apply_attempt_id = new_apply_attempt_id(&local_id);
    let locations = outbound_scan_locations(&prf.locations);
    let scan_ignore = prf.scan_ignore();
    let scan_policy =
        sync_ops::ScanPolicy::with_prune(locations.clone(), prf.ignore.clone(), prf.prune.clone())
            .with_excludes(scope.excludes.clone());
    let mut apply_options = sync_ops::ApplyOptions {
        prune_ignored: options.prune_ignored,
    };

    let remote_setup_start = Instant::now();
    let remote_session = open_remote_session(remote_server).await;
    if interrupt.is_cancel_requested() {
        return Ok(SyncOutcome::Interrupted);
    }
    let server = remote::launch_server(&remote_session, remote_cmd, &server_log)
        .await
        .unwrap_or_else(|e| {
            let diagnostic =
                sync_error::render_report("setup", "launch server", Some(server_log.clone()), e);
            sync_error::print_cli_error(eyre!("{}", diagnostic));
            quit::with_code(SERVER_ERROR_CODE);
        });
    interrupt.register_local_server(&server);
    let (remote, server) = match remote::connect(server).await {
        Ok(connected) => connected,
        Err(error) => {
            interrupt.clear_local_server();
            if interrupt.is_cancel_requested() {
                return Ok(SyncOutcome::Interrupted);
            }
            return Err(error);
        }
    };
    let sync_result = async {
        if interrupt.is_cancel_requested() {
            return Ok(SyncOutcome::Interrupted);
        }
        remote
        .set_base(remote_base)
        .await
        .map_err(|e| remote_rpc_error("Couldn't set server base", e))?;
    let remote_info = remote
        .server_info()
        .await
        .map_err(|e| remote_rpc_error("Couldn't get remote server info", e))?;
    if !prf.prune.is_empty() {
        remote.set_prune_patterns(prf.prune.clone()).await
            .map_err(|e| remote_rpc_error("Couldn't set remote prune patterns", e))?;
    }
    if let Some(ref remote_state_dir) = remote_state_dir {
        remote
            .set_remote_state_dir(remote_state_dir.clone())
            .await
            .map_err(|e| remote_rpc_error("Couldn't set remote state dir", e))?;
    }
    let remote_id = remote
        .select_remote_state_id(local_id, legacy_local_id)
        .await
        .map_err(|e| remote_rpc_error("Couldn't select remote state id", e))?;
    // Neither side may be scanned before the state of both is locked and checked.
    let remote_state_path = remote_state_dir
        .as_deref()
        .map(|dir| dir.join(&remote_id));
    let remote_session = remote
        .begin_state_session(remote_id, prf.mountpoints.clone())
        .await
        .map_err(|e| {
            wrap_recovery_error(
                remote_rpc_error("Couldn't open remote state", e),
                "Couldn't open remote state",
                &source,
                remote_state_path.as_deref(),
                true,
            )
        })?;
    remote_session.check_root("remote", options.allow_root_change)?;
    let session = SyncSession {
        pair: PairGeneration::agree(&local_session, &remote_session)?,
        local: local_session,
        remote: remote_session,
    };
    let recovery_plan = recovery::plan(&session.local, &session.remote)?;
    let recovering = recovery_plan == recovery::Plan::Reconcile;
    let reason = if session.was_interrupted() {
        "the previous sync was interrupted"
    } else {
        "the saved snapshots do not match each other"
    };
    if recovering && !scope.is_unrestricted() {
        let advice = match command {
            Some(cmd) => sync_error::Advice::next(
                "run without a path or --exclude first:",
                [cmd.to_string()],
            ),
            None => sync_error::Advice::hint(
                "Run duet on this profile without a path or --exclude first.",
            ),
        };
        return Err(sync_error::advised_error(
            format!("{reason}, so both sides have to be compared in full."),
            advice,
        ));
    }
    if recovery_plan != recovery::Plan::Nothing && !options.dry_run {
        // Everything that could prevent the recovery has been checked on both sides.
        recovery::settle(&local_state, recovering).map_err(|error| {
            wrap_recovery_error(
                error,
                "Couldn't recover the local side",
                &source,
                Some(&local_state),
                false,
            )
        })?;
        remote
            .settle_interrupted(recovering)
            .await
            .map_err(|e| {
                wrap_recovery_error(
                    remote_rpc_error("Couldn't recover the remote side", e),
                    "Couldn't recover the remote side",
                    &source,
                    remote_state_path.as_deref(),
                    true,
                )
            })?;
    }
    if let Some(notice) = recovery_notice(recovery_plan, &session, options.dry_run) {
        println!("{notice}");
    }
    let mut reconciliation = if recovering {
        Some(Reconciliation::Recovery { reason, command })
    } else if options.reconcile {
        Some(Reconciliation::Requested)
    } else {
        None
    };
    if let Some(notice) = reconciliation.as_ref().and_then(|r| r.notice(&scope)) {
        println!("{notice}");
    }
    let baseline = match reconciliation {
        Some(Reconciliation::Recovery { .. }) => BaselineUse::Ignore,
        Some(_) => BaselineUse::OutsideScope,
        None => BaselineUse::Compare,
    };
    // Releases before the V3 format did not check whether both snapshots agree. Saving one
    // in that format makes them look as if they did, whatever they say about other paths.
    let full_digest = session.local.header().is_none() || session.remote.header().is_none();
    performance.record_phase("remote_setup", remote_setup_start.elapsed());
    if interrupt.is_cancel_requested() {
        return Ok(SyncOutcome::Interrupted);
    }

    let local_fut = async {
        let start = Instant::now();
        let result = state::old_and_changes(
            &local_root,
            &scope,
            &locations,
            &scan_ignore,
            &local_state,
            baseline,
            full_digest,
        )
        .await;
        (result, start.elapsed())
    };
    let remote_scope = scope.clone();
    let remote_locations = locations.clone();
    let remote_ignore = scan_ignore.clone();
    let remote_fut = async {
        let start = Instant::now();
        let result = remote
            .scan_changes(remote_scope, remote_locations, remote_ignore, baseline, full_digest)
            .await
            .map_err(|e| remote_rpc_error("Couldn't get remote changes", e));
        (result, start.elapsed())
    };

    let (local_result, remote_result) = tokio::join!(local_fut, remote_fut);
    let (local_result, local_scan_duration) = local_result;
    let (remote_result, remote_scan_duration) = remote_result;
    performance.record_phase("local_scan", local_scan_duration);
    performance.record_phase("remote_scan_rpc", remote_scan_duration);
    let local_context = local_result?;
    let remote_context = remote_result?;
    let mut local_tracked = local_context.tracked;
    let mut remote_tracked = remote_context.tracked;
    let local_needs_save = local_context.needs_save;
    let remote_needs_save = remote_context.needs_save;
    let local_scan_started = local_context.scan_started;
    if interrupt.is_cancel_requested() {
        return Ok(SyncOutcome::Interrupted);
    }
    let mut local_all_old = local_context.all_old;
    let mut local_changes = local_context.changes;
    let mut remote_changes = remote_context.changes;
    // The server decides what to report, so check that it kept to what was asked for.
    let filter = scan::ScanFilter::new(&scope, &locations, &scan_ignore)?;
    inbound::validate_changes(&filter, &remote_changes)
        .wrap_err("the remote reported invalid changes")?;
    let migration_needed = local_context.migration_needed || remote_context.migration_needed;
    let scope_agrees = baselines_agree(
        &remote,
        [
            local_context.scope_baseline_digest,
            remote_context.scope_baseline_digest,
        ],
        &local_all_old,
        &filter,
        false,
    )
    .await?;
    // Most files were not read, but got their digests from these baselines. A migration
    // only reads those of the side that needs it, and relies on what the baselines list.
    let verify_current = reconciliation.is_none() && !scope_agrees;
    if verify_current {
        let disagreement = Reconciliation::Disagreement;
        if let Some(notice) = disagreement.notice(&scope) {
            println!("{notice}");
        }
        reconciliation = Some(disagreement);
    }
    if scope_agrees {
        if let (Some(local), Some(remote_digest)) = (
            local_context.full_baseline_digest,
            remote_context.full_baseline_digest,
        ) {
            let everything =
                scan::ScanFilter::new(&scan::ScanScope::default(), &locations, &scan_ignore)?;
            let digests = [local, remote_digest];
            if !baselines_agree(&remote, digests, &local_all_old, &everything, true).await? {
                match command {
                    Some(cmd) => println!(
                        "Note: the saved snapshots, at least one of them from an older release of duet, \
                         also disagree outside of {}. This does not affect this sync. Sync those paths, or run \
                         `{cmd}` without a path or --exclude, to reconcile them.",
                        describe_scope(&scope)
                    ),
                    None => println!(
                        "Note: the saved snapshots, at least one of them from an older release of duet, \
                         also disagree outside of {}. This does not affect this sync. Sync those paths, or run \
                         an unrestricted sync, to reconcile them.",
                        describe_scope(&scope)
                    ),
                }
            }
        }
    }
    let reconcile = reconciliation.is_some();
    if reconcile {
        // Without a common baseline, there is no telling which side changed.
        local_changes.clear();
        remote_changes.clear();
    }

    performance.counters.local_entries = local_all_old.len();
    performance.counters.local_changes = local_changes.len();
    performance.counters.remote_changes = remote_changes.len();
    performance.counters.local_changed_bytes = state::changed_bytes(&local_changes);
    performance.counters.remote_changed_bytes = state::changed_bytes(&remote_changes);

    let tuning_start = Instant::now();
    let tuning = remote
        .negotiate_sync_tuning(sync_ops::SyncTuningRequest::preferred())
        .await
        .map_err(|e| remote_rpc_error("Couldn't negotiate sync tuning", e))?;
    performance.record_phase("sync_tuning", tuning_start.elapsed());
    performance.sync_tuning = Some(tuning.normalized());
    if interrupt.is_cancel_requested() {
        return Ok(SyncOutcome::Interrupted);
    }

    let resolve_start = Instant::now();
    // Both replace the baseline with what the sides have now.
    let migration = reconcile || migration_needed;
    let mut local_current = local_context.current;
    let mut actions = if migration {
        let remote_current = if verify_current {
            let start = Instant::now();
            let (local_result, remote_current) = tokio::join!(
                state::verify_current(&local_root, &mut local_current, local_scan_started),
                remote.reconcile_scope(),
            );
            performance.record_phase("verify_current", start.elapsed());
            if interrupt.is_cancel_requested() {
                return Ok(SyncOutcome::Interrupted);
            }
            local_result?;
            remote_current
        } else {
            remote.prepare_migration().await
        }
        .map_err(|e| remote_rpc_error("Couldn't replace the remote baseline", e))?;
        inbound::validate_entries(&filter, &remote_current)
            .wrap_err("the remote reported invalid entries")?;
        if reconcile {
            // What the snapshots tracked says nothing about what a side would lose.
            local_tracked = EntryCounts::of(&local_current);
            remote_tracked = EntryCounts::of(&remote_current);
        }
        build_migration_actions(
            &local_changes,
            &remote_changes,
            &local_current,
            &remote_current,
        )
    } else {
        build_actions(&local_changes, &remote_changes)
    };
    if options.debug_info {
        show_debug_info(&remote_info, tuning);
    }
    performance.counters.total_actions = actions.len();
    // Plans that nobody confirms must not wipe out a side whose files went missing.
    let unattended = options.batch
        || (options.yes && num_unresolved_conflicts(actions.iter()) == 0);
    let (resolution, skipped_paths) = if options.dry_run {
        show_dry_run_actions(&actions, options.verbose, options.depth, &scope.restrict);
        (AllResolution::Proceed, HashSet::new())
    } else if reconcile && actions.is_empty() {
        if options.depth == Some(0) {
            resolution::show_actions(&actions, options.verbose, options.depth, &scope.restrict);
        }
        (AllResolution::Proceed, HashSet::new())
    } else if migration && actions.is_empty() {
        if options.depth == Some(0) {
            resolution::show_actions(&actions, options.verbose, options.depth, &scope.restrict);
        }
        println!("Migrating synchronized state to strong content digests");
        (AllResolution::Proceed, HashSet::new())
    } else {
        resolve_actions(&mut actions, options.clone(), &scope.restrict, !migration)?
    };
    performance.counters.unresolved_conflicts = num_unresolved_conflicts(
        actions
            .iter()
            .filter(|action| !skipped_paths.contains(action.path())),
    );
    performance.counters.identical_actions = num_identical(
        actions
            .iter()
            .filter(|action| !skipped_paths.contains(action.path())),
    );
    performance.record_phase("resolve_actions", resolve_start.elapsed());

    if resolution == AllResolution::Interrupted {
        handle_interrupt_request(&interrupt);
        return Ok(SyncOutcome::Interrupted);
    }
    if interrupt.is_cancel_requested() {
        return Ok(SyncOutcome::Interrupted);
    }

    if let Some(reconciliation) = &reconciliation {
        let (reason, command) = (reconciliation.reason(&scope), reconciliation.command());
        if resolution == AllResolution::Abort {
            if options.batch {
                match command {
                    Some(cmd) => {
                        println!(
                            "Duet cannot tell which versions to keep, because {reason}.\n\n\
                             Next: run without -b to choose:\n  {cmd}"
                        );
                    }
                    None => {
                        println!(
                            "Duet cannot tell which versions to keep, because {reason}. \
                             Run the same command without -b to choose."
                        );
                    }
                }
            }
            println!("Aborting");
            return Ok(SyncOutcome::UserAbort);
        }
        if performance.counters.unresolved_conflicts > 0 && !options.dry_run {
            let advice = match command {
                Some(cmd) => sync_error::Advice::next(
                    "run without -b or -f, and choose which versions to keep:",
                    [cmd.to_string()],
                ),
                None => sync_error::Advice::hint(
                    "Run the same command without -b or -f, and choose which versions to keep.",
                ),
            };
            return Err(sync_error::advised_error(
                format!(
                    "{reason}, so every conflict has to be resolved before syncing again. \
                     Nothing was changed."
                ),
                advice,
            ));
        }
    }
    if migration && performance.counters.unresolved_conflicts > 0 && !options.dry_run {
        return Err(eyre!(
            "strong-digest migration found divergent current files; resolve every conflict before migration can save a shared baseline"
        ));
    }

    if migration && !skipped_paths.is_empty() && !options.dry_run {
        return Err(eyre!(
            "entries cannot be skipped while reconciling or migrating snapshots"
        ));
    }

    if let AllResolution::Abort = resolution {
        println!("Aborting");
        return Ok(SyncOutcome::UserAbort);
    }

    sync_ops::validate_strong_actions(&actions)?;

    if migration && !options.dry_run {
        let pending = state::pending_changes(&actions);
        remote.set_migration_baseline(pending.clone()).await
            .map_err(|e| remote_rpc_error("Couldn't replace the remote baseline", e))?;
        state::set_migration_baseline(
            &mut local_all_old,
            &scope,
            &local_current,
            &pending,
        )?;
    }

    if actions.is_empty() && !options.dry_run {
        let save = if reconcile {
            UnchangedSaves {
                local: true,
                remote: true,
            }
        } else {
            session.unchanged_saves(migration, local_needs_save, remote_needs_save)
        };
        if save
            != (UnchangedSaves {
                local: false,
                remote: false,
            })
        {
            if !interrupt.try_begin_commit() {
                return Ok(SyncOutcome::Interrupted);
            }
            progress.set(SyncProgress::Preparing { completed_waves: 0 });
            let start = Instant::now();
            // Neither snapshot may change unless both can.
            if save.remote {
                remote
                    .preflight_state_save()
                    .await
                    .map_err(|e| remote_rpc_error("Couldn't preflight remote state save", e))?;
            }
            if save.local {
                sync_ops::preflight_state_save(&local_state)?;
                local_root.verify_in_place()?;
            }
            let generation = if reconcile {
                session.pair.next()?
            } else {
                session.pair.unchanged()
            };
            if save.remote {
                remote
                    .set_state_generation(generation.clone())
                    .await
                    .map_err(|e| remote_rpc_error("Couldn't set remote snapshot generation", e))?;
                remote
                    .save_unchanged_state()
                    .await
                    .map_err(|e| remote_rpc_error("Couldn't save remote state", e))?;
            }
            test_pause_until_interrupt(TEST_PAUSE_BEFORE_UNCHANGED_SAVE_MS, &interrupt).await;
            if save.local {
                // The remote calls took time, in which the root may have been replaced.
                local_root.verify_in_place()?;
                let header = generation.header(local_root.path(), local_scan_started);
                state::save_snapshot(&local_state, &local_all_old, &header)?;
            }
            performance.record_phase("unchanged_state_save", start.elapsed());
        }
        if let Some(reconciliation) = &reconciliation {
            println!("{}", reconciliation.confirmation(&scope));
        }
        report_performance(performance, total_start, &options)?;
        return Ok(SyncOutcome::Success);
    }

    if options.dry_run && actions.is_empty() {
        if reconcile {
            println!("Both sides match. Without --dry-run, both would save the same snapshot.");
        }
        performance.counters.active_actions = 0;
        finish_dry_run(
            performance.counters.total_actions,
            performance.counters.active_actions,
            performance.counters.unresolved_conflicts,
        );
        report_performance(performance, total_start, &options)?;
        return Ok(SyncOutcome::Success);
    }

    log::debug!("synchronizing");

    let (actions, conflict_dependent_paths, skipped_dependent_paths) =
        filter_unapplied_dependencies(actions, &skipped_paths);
    for path in conflict_dependent_paths {
        println!(
            "Skipping {} because it is structurally dependent on an unresolved conflict",
            crate::actions::show_path(&path)
        );
    }
    for path in skipped_dependent_paths {
        println!(
            "Skipping {} because it is structurally dependent on a skipped change",
            crate::actions::show_path(&path)
        );
    }
    let actions: Arc<Actions> = Arc::new(actions);
    performance.counters.active_actions = actions.len();
    if unattended && !options.allow_bulk_delete {
        let deletions = [
            (
                "local",
                PlannedDeletions::count(local_tracked, &local_changes, actions.iter()),
            ),
            (
                "remote",
                PlannedDeletions::count(
                    remote_tracked,
                    &remote_changes,
                    reverse(&actions).iter(),
                ),
            ),
        ];
        for (side, deletions) in &deletions {
            let Some(problem) = deletions.bulk_deletion(side) else {
                continue;
            };
            if options.dry_run {
                println!("Note: {problem}; without --allow-bulk-delete, -b and -y refuse to do so");
            } else {
                return Err(sync_error::advised_error(
                    format!("{problem}."),
                    sync_error::Advice::hint(
                        "Check that the other side is mounted and complete, then run without -b \
                         or -y to confirm the changes, or pass --allow-bulk-delete.",
                    ),
                ));
            }
        }
    }

    if actions.is_empty() {
        if options.dry_run {
            finish_dry_run(
                performance.counters.total_actions,
                performance.counters.active_actions,
                performance.counters.unresolved_conflicts,
            );
        } else {
            // Even when every change was skipped or filtered out, persist any required
            // baseline maintenance (such as newly profile-excluded entries) with the
            // unchanged generation while preserving all skipped baselines.
            let save = session.unchanged_saves(migration, local_needs_save, remote_needs_save);
            if save
                != (UnchangedSaves {
                    local: false,
                    remote: false,
                })
            {
                if !interrupt.try_begin_commit() {
                    return Ok(SyncOutcome::Interrupted);
                }
                progress.set(SyncProgress::Preparing { completed_waves: 0 });
                let start = Instant::now();
                if save.remote {
                    remote
                        .preflight_state_save()
                        .await
                        .map_err(|e| remote_rpc_error("Couldn't preflight remote state save", e))?;
                }
                if save.local {
                    sync_ops::preflight_state_save(&local_state)?;
                    local_root.verify_in_place()?;
                }
                let generation = session.pair.unchanged();
                if save.remote {
                    remote
                        .set_state_generation(generation.clone())
                        .await
                        .map_err(|e| {
                            remote_rpc_error("Couldn't set remote snapshot generation", e)
                        })?;
                    remote
                        .save_unchanged_state()
                        .await
                        .map_err(|e| remote_rpc_error("Couldn't save remote state", e))?;
                }
                test_pause_until_interrupt(TEST_PAUSE_BEFORE_UNCHANGED_SAVE_MS, &interrupt).await;
                if save.local {
                    local_root.verify_in_place()?;
                    let header = generation.header(local_root.path(), local_scan_started);
                    state::save_snapshot(&local_state, &local_all_old, &header)?;
                }
                performance.record_phase("unchanged_state_save", start.elapsed());
            }
            println!("No changes applied");
        }
        report_performance(performance, total_start, &options)?;
        return Ok(SyncOutcome::Success);
    }

    progress.set(SyncProgress::Preparing { completed_waves: 0 });
    let preflight_start = Instant::now();
    let remote_actions: Actions = reverse(&actions);
    apply_options = resolve_removal_blockers(
        &remote,
        &local_root,
        actions.as_ref(),
        &remote_actions,
        &scan_policy,
        apply_options,
        options.dry_run,
    )
    .await?;
    sync_ops::preflight_state_save(&local_state)?;
    sync_ops::preflight_apply_with_policy(
        &local_root,
        actions.as_ref(),
        Some(&scan_policy),
        apply_options,
    )?;
    remote
        .set_staging_policy(options.staging_policy)
        .await
        .map_err(|e| remote_rpc_error("Couldn't set remote staging policy", e))?;
    let hard_linked =
        find_hard_linked_targets(&remote, &local_root, &actions, &remote_actions).await?;
    let probe_local = !options.dry_run && sync_ops::can_use_clones(&actions, &hard_linked.local);
    let probe_remote =
        !options.dry_run && sync_ops::can_use_clones(&remote_actions, &hard_linked.remote);
    let mut local_filesystem = if probe_local {
        sync_ops::staging_filesystem_info_with_clone_probe(&local_root)?
    } else {
        sync_ops::staging_filesystem_info(&local_root)?
    };
    let mut remote_filesystem = remote
        .staging_filesystem_info(probe_remote)
        .await
        .map_err(|e| remote_rpc_error("Couldn't get remote staging capacity", e))?;
    if options.dry_run {
        // Finding out would create files. The summary mentions it if it matters.
        local_filesystem.cow_clone_supported = true;
        remote_filesystem.cow_clone_supported = true;
    }
    let local_budget = options.staging_policy.budget(local_filesystem);
    let remote_budget = options.staging_policy.budget(remote_filesystem);
    let plan = sync_ops::plan_staging_waves(
        actions.as_ref(),
        hard_linked,
        local_budget,
        remote_budget,
    )?;
    for (wave_index, wave) in plan.waves.iter().enumerate() {
        validate_wave_capacity(
            wave,
            options.staging_policy,
            local_filesystem,
            remote_filesystem,
            wave_index,
            plan.waves.len(),
        )?;
    }
    performance.counters.staging = Some(StagingProfile {
        wave_count: plan.waves.len(),
        local_reconstructed_bytes: plan.local_reconstructed_bytes,
        remote_reconstructed_bytes: plan.remote_reconstructed_bytes,
        local_staged_regular_outputs: plan.local_staged_regular_outputs,
        remote_staged_regular_outputs: plan.remote_staged_regular_outputs,
        local_budget_bytes: local_budget.budget_bytes,
        remote_budget_bytes: remote_budget.budget_bytes,
        local_usable_bytes: local_budget.usable_bytes,
        remote_usable_bytes: remote_budget.usable_bytes,
        local_reserve_bytes: local_budget.reserve_bytes,
        remote_reserve_bytes: remote_budget.reserve_bytes,
        local_cow_clone_supported: probe_local && local_budget.cow_clone_supported,
        remote_cow_clone_supported: probe_remote && remote_budget.cow_clone_supported,
        local_cow_oversize_waves: plan
            .waves
            .iter()
            .filter(|wave| wave.local_requires_cow_capacity)
            .count(),
        remote_cow_oversize_waves: plan
            .waves
            .iter()
            .filter(|wave| wave.remote_requires_cow_capacity)
            .count(),
    });
    if options.dry_run {
        print_staging_plan_summary(&plan, local_budget, remote_budget);
        remote.preflight_apply(remote_actions, apply_options).await
            .map_err(|e| remote_rpc_error("Failed to preflight remote apply", e))?;
        if interrupt.is_cancel_requested() {
            return Ok(SyncOutcome::Interrupted);
        }
        performance.record_phase("preflight_and_set_actions", preflight_start.elapsed());
        finish_dry_run(
            performance.counters.total_actions,
            performance.counters.active_actions,
            performance.counters.unresolved_conflicts,
        );
        report_performance(performance, total_start, &options)?;
        return Ok(SyncOutcome::Success);
    }
    if apply_options.prune_ignored {
        remote
            .set_apply_options(apply_options)
            .await
            .map_err(|e| remote_rpc_error("Failed to set remote apply options", e))?;
    }
    drop(remote_actions);
    performance.record_phase("preflight_and_set_actions", preflight_start.elapsed());
    if interrupt.is_cancel_requested() {
        return Ok(SyncOutcome::Interrupted);
    }

    // Every checkpoint saves a new generation on both sides.
    let mut pair = session.pair.clone();
    let mut checkpoint_entries = local_all_old;
        for (wave_index, wave) in plan.waves.iter().enumerate() {
            if interrupt.is_cancel_requested() {
                return Ok(SyncOutcome::Interrupted);
            }
            let local_filesystem = sync_ops::staging_filesystem_info(&local_root)?;
            let remote_filesystem = remote
                .staging_filesystem_info(false)
                .await
                .map_err(|e| remote_rpc_error("Couldn't recheck remote staging capacity", e))?;
            validate_wave_capacity(
                wave,
                options.staging_policy,
                local_filesystem,
                remote_filesystem,
                wave_index,
                plan.waves.len(),
            )?;

            let wave_actions: Arc<Actions> = Arc::new(wave.actions(&actions));
            let remote_wave_actions = reverse(&wave_actions);
            let wave_attempt_id = format!(
                "{}-wave-{}-of-{}",
                apply_attempt_id,
                wave_index + 1,
                plan.waves.len()
            );
            let set_actions_start = Instant::now();
            pair = pair.next()?;
            remote
                .set_state_generation(pair.clone())
                .await
                .map_err(|e| remote_rpc_error("Couldn't set remote snapshot generation", e))?;
            let local_header = pair.header(local_root.path(), local_scan_started);
            remote
                .set_actions(remote_wave_actions)
                .await
                .map_err(|e| remote_rpc_error("Failed to set remote actions", e))?;
            record_phase_aggregate(
                &mut performance,
                "remote_set_actions_rpc",
                set_actions_start.elapsed(),
            );

            let local_signatures_fut = {
                let local_root = local_root.clone();
                let wave_actions = wave_actions.clone();
                let window_config = tuning.signature_window_config();
                tokio::task::spawn_blocking(move || {
                    let start = Instant::now();
                    let result = sync_ops::get_signatures_with_config(
                        &local_root,
                        &wave_actions,
                        window_config,
                    );
                    (result, start.elapsed())
                })
            };
            let remote_signatures_fut = async {
                let start = Instant::now();
                let result = remote.get_signatures().await;
                (result, start.elapsed())
            };
            let (local_signatures, remote_signatures) =
                tokio::join!(local_signatures_fut, remote_signatures_fut);
            let (local_signatures, local_signature_duration) =
                local_signatures.wrap_err("local signature task failed")?;
            let local_signatures = local_signatures?;
            let (remote_signatures, remote_signature_duration) = remote_signatures;
            let remote_signatures = remote_signatures
                .map_err(|e| remote_rpc_error("couldn't get remote signatures", e))?;
            record_phase_aggregate(
                &mut performance,
                "local_signatures",
                local_signature_duration,
            );
            record_phase_aggregate(
                &mut performance,
                "remote_signatures_rpc",
                remote_signature_duration,
            );
            performance.counters.local_signatures += local_signatures.len();
            performance.counters.remote_signatures += remote_signatures.len();

            let prepare_start = Instant::now();
            log::debug!(
                "preparing staged detailed changes for wave {}/{}",
                wave_index + 1,
                plan.waves.len()
            );
            let wave = StagedWave {
                attempt_id: &wave_attempt_id,
                local_root: &local_root,
                local_state: &local_state,
                pair: &pair,
                actions: &wave_actions,
                tuning,
                scan_policy: &scan_policy,
                apply_options,
                staging_policy: options.staging_policy,
                planned_hard_links: &plan.hard_linked.local,
                profile_remote: profiling_enabled,
                interrupt: &interrupt,
                progress: WaveProgress {
                    wave_number: wave_index + 1,
                    wave_count: plan.waves.len(),
                },
            };
            let prepared = wave
                .prepare(&remote, checkpoint_entries, local_signatures, remote_signatures)
                .await?;
            let Some(mut wave_preparation) = prepared else {
                return Ok(SyncOutcome::Interrupted);
            };
            record_stream_performance(&mut performance, &mut wave_preparation);
            let PreparedWave {
                mut prepared,
                local_report,
                remote_report,
                local_marker_profile,
                remote_marker_profile,
                ..
            } = wave_preparation;
            record_staged_marker_profile(
                &mut performance,
                "staged_local_marker",
                local_marker_profile,
            );
            record_staged_marker_profile(
                &mut performance,
                "staged_remote_marker",
                remote_marker_profile,
            );
            if let Err(error) = validate_staged_prepare_barrier(
                &local_report,
                wave_actions.len(),
                &remote_report,
                wave_actions.len(),
            ) {
                return Err(wave.abort(&remote).await.explain(error));
            }
            record_phase_aggregate(
                &mut performance,
                "staged_prepare_transfer",
                prepare_start.elapsed(),
            );

            test_pause_until_interrupt(TEST_PAUSE_AFTER_STAGED_PREPARE_MS, &interrupt).await;
            let lifecycle_progress = progress::steady_spinner(staged_lifecycle_message(
                "validating staged files",
                wave_index + 1,
                plan.waves.len(),
            ))?;
            let validation_start = Instant::now();
            let local_validation = tokio::task::spawn_blocking(move || {
                let result = prepared.validate_commit();
                (prepared, result)
            });
            let remote_validation = remote.validate_staged_apply(wave_attempt_id.clone());
            let (local_validation, remote_validation) =
                tokio::join!(local_validation, remote_validation);
            let (prepared, local_validation) = match local_validation {
                Ok(validation) => validation,
                Err(error) => {
                    return Err(wave.abort(&remote).await.explain(eyre!(
                        "local staged validation task failed: {}",
                        error
                    )));
                }
            };
            if let Err(error) = local_validation {
                return Err(wave.abort(&remote).await.explain(error));
            }
            if let Err(error) = remote_validation {
                let error = remote_rpc_error("remote staged validation failed", error);
                return Err(wave.abort(&remote).await.explain(error));
            }
            record_phase_aggregate(
                &mut performance,
                "staged_validation",
                validation_start.elapsed(),
            );

            if !interrupt.try_begin_commit() {
                wave.abort(&remote)
                    .await
                    .result("sync interrupted before staged commit")?;
                return Ok(SyncOutcome::Interrupted);
            }

            progress.set(SyncProgress::Committing);
            lifecycle_progress.set_message(staged_lifecycle_message(
                "committing changes",
                wave_index + 1,
                plan.waves.len(),
            ));
            let commit_start = Instant::now();
            let local_commit = tokio::task::spawn_blocking(move || {
                let start = Instant::now();
                let result = prepared.commit();
                (result, start.elapsed())
            });
            let remote_commit = async {
                let start = Instant::now();
                let result = remote.commit_staged_apply(wave_attempt_id.clone()).await;
                (result, start.elapsed())
            };
            // This join is the bilateral commit barrier. Once entered, both commits must be awaited.
            let (local_commit, remote_commit) = tokio::join!(local_commit, remote_commit);
            let (local_commit, local_commit_profile, local_commit_duration) = match local_commit {
                Ok((Ok((entries, profile)), duration)) => (Ok(entries), profile, duration),
                Ok((Err(error), duration)) => {
                    (Err(error), sync_ops::StagedCommitProfile::default(), duration)
                }
                Err(error) => {
                    let result = Err(eyre!("local staged commit task failed: {}", error));
                    (result, sync_ops::StagedCommitProfile::default(), Duration::default())
                }
            };
            let (remote_commit, remote_commit_duration) = remote_commit;
            let (remote_commit, remote_commit_profile) = match remote_commit {
                Ok(profile) => (Ok(()), profile),
                Err(error) => (Err(error), sync_ops::StagedCommitProfile::default()),
            };
            checkpoint_entries = match finish_staged_commit(local_commit, remote_commit) {
                Ok(entries) => entries,
                Err(error) => {
                    // Both may have failed their last checks, before changing anything.
                    if wave.abort(&remote).await.is_complete() {
                        progress.set(SyncProgress::Preparing { completed_waves: wave_index });
                    }
                    return Err(error);
                }
            };
            record_phase_aggregate(
                &mut performance,
                "staged_local_commit",
                local_commit_duration,
            );
            record_phase_aggregate(
                &mut performance,
                "staged_remote_commit_rpc",
                remote_commit_duration,
            );
            record_phase_aggregate(
                &mut performance,
                "staged_commit",
                commit_start.elapsed(),
            );
            record_staged_commit_profile(
                &mut performance,
                "staged_local_commit",
                local_commit_profile,
            );
            record_staged_commit_profile(
                &mut performance,
                "staged_remote_commit",
                remote_commit_profile,
            );
            test_pause_until_interrupt(TEST_PAUSE_AFTER_STAGED_COMMIT_MS, &interrupt).await;

            lifecycle_progress.set_message(staged_lifecycle_message(
                "saving snapshots",
                wave_index + 1,
                plan.waves.len(),
            ));
            let local_marker_profile = blocking({
                let (local_state, attempt_id) = (local_state.clone(), wave_attempt_id.clone());
                move || journal::start_state_save(&local_state, &attempt_id)
            })
            .await??;
            record_staged_marker_profile(
                &mut performance,
                "staged_local_marker",
                local_marker_profile,
            );
            local_root.verify_in_place()?;
            let state_save_start = Instant::now();
            let local_state_display = local_state.display().to_string();
            let local_state_for_save = local_state.clone();
            let entries_for_save = checkpoint_entries.clone();
            let (remote_result, local_result) = tokio::join!(
                async {
                    let start = Instant::now();
                    let result = remote.save_staged_state(wave_attempt_id.clone()).await;
                    (result, start.elapsed())
                },
                tokio::task::spawn_blocking(move || {
                    let start = Instant::now();
                    let result = state::save_snapshot(
                        &local_state_for_save,
                        &entries_for_save,
                        &local_header,
                    );
                    (result, start.elapsed())
                })
            );
            let (local_result, local_state_save_duration) =
                local_result.wrap_err("local state save task failed")?;
            local_result
                .wrap_err_with(|| format!("failed to save local state {local_state_display}"))?;
            let (remote_result, remote_state_save_duration) = remote_result;
            let remote_marker_profile = remote_result
                .map_err(|e| remote_rpc_error("failed to save remote state", e))?;
            record_staged_marker_profile(
                &mut performance,
                "staged_remote_marker",
                remote_marker_profile,
            );
            lifecycle_progress.set_message(staged_lifecycle_message(
                "finalizing checkpoint",
                wave_index + 1,
                plan.waves.len(),
            ));
            let remote_marker_profile = remote
                .complete_staged_apply(wave_attempt_id.clone())
                .await
                .map_err(|e| remote_rpc_error("failed to complete remote staged apply", e))?;
            let local_marker_profile = blocking({
                let (local_state, attempt_id) = (local_state.clone(), wave_attempt_id.clone());
                move || journal::finish(&local_state, &attempt_id)
            })
            .await??;
            record_staged_marker_profile(
                &mut performance,
                "staged_local_marker",
                local_marker_profile,
            );
            record_staged_marker_profile(
                &mut performance,
                "staged_remote_marker",
                remote_marker_profile,
            );
            drop(lifecycle_progress);
            record_phase_aggregate(
                &mut performance,
                "local_state_save",
                local_state_save_duration,
            );
            record_phase_aggregate(
                &mut performance,
                "remote_state_save_rpc",
                remote_state_save_duration,
            );
            record_phase_aggregate(
                &mut performance,
                "state_save_total",
                state_save_start.elapsed(),
            );

            progress.set(SyncProgress::Preparing { completed_waves: wave_index + 1 });
            if wave_index + 1 < plan.waves.len() && !interrupt.try_reset_after_checkpoint() {
                return Ok(SyncOutcome::Interrupted);
            }
        }
    report_performance(performance, total_start, &options)?;

    Ok(SyncOutcome::Success)
    }
    .await;

    // The server exits once the connection closes.
    drop(remote);
    let server_wait = server.wait().await;
    interrupt.clear_local_server();
    let result = finalize_server(sync_result, server_wait);
    if interrupt.complete() {
        result.map(|_| SyncOutcome::Interrupted)
    } else {
        result
    }
}

/// What both sides' snapshots say about each other.
struct SyncSession {
    pair: PairGeneration,
    local: StateSession,
    remote: StateSession,
}

/// Whether both snapshots record the same about what `filter` reports, which is
/// `everything` in the profile or the scope of the last scan. `digests` are of both sides.
async fn baselines_agree(
    remote: &rpc::Client,
    digests: [BaselineDigest; 2],
    local_all_old: &[scan::DirEntryWithMeta],
    filter: &scan::ScanFilter,
    everything: bool,
) -> Result<bool> {
    if let Some(agree) = digests[0].agrees_with(&digests[1]) {
        return Ok(agree);
    }
    let remote_contents = remote
        .baseline_contents(everything)
        .await
        .map_err(|e| remote_rpc_error("Couldn't compare the snapshots", e))?;
    let local_contents = baseline::contents(local_all_old, filter);
    Ok(baseline::contents_agree(&local_contents, &remote_contents))
}

/// Why a sync compares both sides without relying on their snapshots.
enum Reconciliation<'a> {
    /// The snapshots do not describe the same sync. This always concerns both sides in full.
    Recovery {
        reason: &'a str,
        /// Repeats the sync in full, when directly runnable.
        command: Option<&'a str>,
    },
    /// The snapshots claim to describe the same sync, but differ in the scope of this one.
    Disagreement,
    /// The user wants it.
    Requested,
}

impl Reconciliation<'_> {
    /// What to tell the user before comparing both sides. `recovery_notice` covers the rest.
    fn notice(&self, scope: &scan::ScanScope) -> Option<String> {
        let everything = scope.is_unrestricted();
        let paths = describe_scope(scope);
        match self {
            Self::Recovery { .. } => None,
            Self::Disagreement if everything => Some(
                "The saved snapshots disagree with each other. Comparing both sides in full."
                    .to_string(),
            ),
            Self::Disagreement => Some(format!(
                "The saved snapshots disagree about {paths}. Comparing that on both sides, and \
                 keeping what they say about everything else."
            )),
            Self::Requested if everything => {
                Some("Comparing both sides in full, whatever the saved snapshots say.".to_string())
            }
            Self::Requested => Some(format!(
                "Comparing {paths} on both sides, whatever the saved snapshots say."
            )),
        }
    }

    fn reason(&self, scope: &scan::ScanScope) -> String {
        match self {
            Self::Recovery { reason, .. } => reason.to_string(),
            Self::Disagreement => {
                format!(
                    "the saved snapshots disagree about {}",
                    describe_scope(scope)
                )
            }
            Self::Requested => "--reconcile does not rely on the saved snapshots".to_string(),
        }
    }

    /// What to run again if there are unresolved conflicts.
    fn command(&self) -> Option<&str> {
        match self {
            Self::Recovery { command, .. } => *command,
            Self::Disagreement | Self::Requested => None,
        }
    }

    fn confirmation(&self, scope: &scan::ScanScope) -> String {
        match self {
            Self::Recovery { .. } => {
                "Recovered from interrupted sync; both sides match.".to_string()
            }
            Self::Disagreement | Self::Requested => {
                format!("Reconciled {}; both sides match.", describe_scope(scope))
            }
        }
    }
}

fn describe_scope(scope: &scan::ScanScope) -> String {
    let mut paths = if scope.restrict.as_os_str().is_empty() {
        "everything".to_string()
    } else {
        crate::actions::show_path(&scope.restrict)
    };
    if !scope.excludes.is_empty() {
        let excludes: Vec<_> = scope
            .excludes
            .iter()
            .map(crate::actions::show_path)
            .collect();
        paths = format!("{paths} except {}", excludes.join(", "));
    }
    paths
}

/// Tell the user what recovering from an interrupted sync did, or would do.
fn recovery_notice(
    plan: recovery::Plan,
    session: &SyncSession,
    dry_run: bool,
) -> Option<&'static str> {
    use recovery::Plan;
    match plan {
        Plan::Nothing => None,
        Plan::CleanUp if dry_run => {
            Some("The previous sync was interrupted before it changed any files.")
        }
        Plan::CleanUp => Some("Cleaned up interrupted previous sync (no files were changed)."),
        Plan::FinishCleanUp if dry_run => {
            Some("The previous sync was interrupted after it had finished all changes.")
        }
        Plan::FinishCleanUp => Some("Cleaned up after the previous sync, which was complete."),
        Plan::Reconcile if session.was_interrupted() => {
            Some("The previous sync was interrupted. Comparing both sides in full.")
        }
        Plan::Reconcile => {
            Some("The saved snapshots do not match each other. Comparing both sides in full.")
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UnchangedSaves {
    local: bool,
    remote: bool,
}

impl SyncSession {
    /// Whether an interrupted sync explains why the snapshots cannot be relied on.
    fn was_interrupted(&self) -> bool {
        [&self.local, &self.remote].iter().any(|side| {
            !side.interrupted.is_empty()
                || side
                    .header()
                    .map_or(false, state::SnapshotHeader::needs_reconciliation)
        })
    }

    /// Which snapshots to rewrite after finding nothing to synchronize.
    fn unchanged_saves(
        &self,
        migration: bool,
        local_needs_save: bool,
        remote_needs_save: bool,
    ) -> UnchangedSaves {
        if self.local.snapshot.is_none() || self.remote.snapshot.is_none() {
            // Never synchronized. The first changes will create both snapshots.
            return UnchangedSaves {
                local: false,
                remote: false,
            };
        }
        let pair = self.pair.unchanged();
        let outdated = |side: &StateSession| side.root_changed() || !pair.is_recorded_by(side);
        UnchangedSaves {
            local: migration || local_needs_save || outdated(&self.local),
            remote: migration || remote_needs_save || outdated(&self.remote),
        }
    }
}

fn report_performance(
    mut performance: PerformanceProfile,
    total_start: Instant,
    options: &SyncOptions,
) -> Result<()> {
    if !options.profile_performance && options.profile_performance_json.is_none() {
        return Ok(());
    }
    performance.finish(total_start.elapsed());
    if options.profile_performance {
        performance.print_human();
    }
    if let Some(path) = &options.profile_performance_json {
        performance.write_json(path)?;
    }
    Ok(())
}

fn outbound_scan_locations(
    locations: &crate::scan::location::Locations,
) -> crate::scan::location::Locations {
    crate::scan::location::canonicalize(locations)
}

pub async fn recover_remote(target: PathBuf, clear: bool, yes: bool) -> Result<()> {
    env_logger::init();
    let profile_name = remote_recovery_profile_name(&target)?;
    let context = prepare_context(ProfileSource::Named(profile_name.to_string()), None, &[])?;

    let SyncContext {
        local_id,
        legacy_local_id,
        remote_server,
        remote_cmd,
        remote_state_dir,
        server_log,
        ..
    } = context;

    let remote_session = open_remote_session(remote_server).await;
    let server = remote::launch_server(&remote_session, remote_cmd, &server_log)
        .await
        .unwrap_or_else(|e| {
            let diagnostic =
                sync_error::render_report("setup", "launch server", Some(server_log.clone()), e);
            sync_error::print_cli_error(eyre!("{}", diagnostic));
            quit::with_code(SERVER_ERROR_CODE);
        });
    let (remote, server) = remote::connect(server).await?;
    let result = async {
        if let Some(remote_state_dir) = remote_state_dir {
            remote
                .set_remote_state_dir(remote_state_dir)
                .await
                .map_err(|e| remote_rpc_error("Couldn't set remote state dir", e))?;
        }
        let remote_id = remote
            .select_remote_state_id(local_id, legacy_local_id)
            .await
            .map_err(|e| remote_rpc_error("Couldn't select remote state id", e))?;

        let (command, clear_cmd) = match sync_error::shell_quote(profile_name) {
            Some(quoted) => (
                Some(format!("duet {quoted}")),
                Some(format!("duet recover --clear --remote {quoted}")),
            ),
            None => (None, None),
        };
        let status = remote
            .recovery_status(remote_id.clone())
            .await
            .map_err(|e| remote_rpc_error("Couldn't inspect the remote side", e))?;
        println!(
            "{}",
            sync_error::escape_lines(&status.describe(
                "remote",
                command.as_deref(),
                clear_cmd.as_deref(),
            ))
        );
        if clear && status.has_journals() && crate::commands::confirm_clear_recovery(yes)? {
            let status = remote
                .clear_interrupted(remote_id)
                .await
                .map_err(|e| remote_rpc_error("Couldn't clear the remote side", e))?;
            println!("{}", status.describe_cleared());
        }

        Ok(())
    }
    .await;
    // The server exits once the connection closes.
    drop(remote);
    finalize_server(result, server.wait().await)
}

fn remote_recovery_profile_name(target: &Path) -> Result<&str> {
    let example = sync_error::Advice::hint_with_commands(
        "pass a named profile, for example:",
        ["duet recover --remote cole".to_string()],
    );
    if target.components().count() != 1 {
        return Err(sync_error::advised_error(
            "--remote recovery requires a named profile.",
            example,
        ));
    }
    let name = target.to_str().ok_or_else(|| {
        sync_error::advised_error(
            "--remote recovery requires a UTF-8 named profile.",
            example.clone(),
        )
    })?;
    if name.is_empty() || name == "." || name == ".." || name.contains('\\') {
        return Err(sync_error::advised_error(
            "--remote recovery requires a named profile.",
            example,
        ));
    }
    Ok(name)
}

fn new_apply_attempt_id(local_id: &str) -> String {
    let since_epoch = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}-{}-{}", local_id, std::process::id(), since_epoch)
}

fn print_staging_plan_summary(
    plan: &sync_ops::StagingWavePlan,
    local_budget: sync_ops::StagingBudget,
    remote_budget: sync_ops::StagingBudget,
) {
    println!(
        "Staging: {} wave(s), local {} total / {} per-wave budget, remote {} total / {} per-wave budget",
        plan.waves.len(),
        indicatif::HumanBytes(plan.local_reconstructed_bytes),
        indicatif::HumanBytes(local_budget.budget_bytes),
        indicatif::HumanBytes(plan.remote_reconstructed_bytes),
        indicatif::HumanBytes(remote_budget.budget_bytes),
    );
    for (side, needs_clones) in [
        (
            "local",
            plan.waves
                .iter()
                .any(|wave| wave.local_requires_cow_capacity),
        ),
        (
            "remote",
            plan.waves
                .iter()
                .any(|wave| wave.remote_requires_cow_capacity),
        ),
    ] {
        if needs_clones {
            println!(
                "Note: the {side} side has too little space for a full copy of a modified file. \
                 The sync only works if the filesystem there can clone files, which a dry run \
                 does not test."
            );
        }
    }
}

fn validate_wave_capacity(
    wave: &sync_ops::StagingWave,
    policy: sync_ops::StagingPolicy,
    local_filesystem: sync_ops::StagingFilesystemInfo,
    remote_filesystem: sync_ops::StagingFilesystemInfo,
    wave_index: usize,
    wave_count: usize,
) -> Result<()> {
    validate_wave_side_capacity(
        "local",
        wave.local_reconstructed_bytes,
        wave.local_staged_regular_outputs,
        wave.local_exceeds_budget,
        wave.local_requires_cow_capacity,
        policy.budget(local_filesystem),
        local_filesystem.available_inodes,
        wave_index,
        wave_count,
    )?;
    validate_wave_side_capacity(
        "remote",
        wave.remote_reconstructed_bytes,
        wave.remote_staged_regular_outputs,
        wave.remote_exceeds_budget,
        wave.remote_requires_cow_capacity,
        policy.budget(remote_filesystem),
        remote_filesystem.available_inodes,
        wave_index,
        wave_count,
    )
}

#[allow(clippy::too_many_arguments)]
fn validate_wave_side_capacity(
    side: &str,
    required_bytes: u64,
    required_outputs: usize,
    isolated_oversize: bool,
    requires_cow_capacity: bool,
    budget: sync_ops::StagingBudget,
    available_inodes: u64,
    wave_index: usize,
    wave_count: usize,
) -> Result<()> {
    let wave_number = wave_index + 1;
    if !budget.fits(required_bytes, requires_cow_capacity) {
        return Err(eyre!(
            "staging capacity shrank before wave {wave_number}/{wave_count}: {side} requires {required_bytes} logical output bytes but only {} bytes fit after reserve",
            budget.usable_bytes
        ));
    }
    if required_bytes > budget.usable_bytes {
        log::debug!(
            "wave {wave_number}/{wave_count} {side} COW output has {required_bytes} logical bytes exceeding current usable {}; prepare-time physical-space monitoring will enforce reserve",
            budget.usable_bytes
        );
    }
    if required_bytes > budget.budget_bytes && !isolated_oversize {
        return Err(eyre!(
            "staging capacity shrank before wave {wave_number}/{wave_count}: {side} requires {required_bytes} bytes but the current staging limit is {} bytes",
            budget.budget_bytes
        ));
    }
    if required_outputs as u128 > available_inodes as u128 {
        return Err(eyre!(
            "staging capacity shrank before wave {wave_number}/{wave_count}: {side} requires {required_outputs} staged files but only {available_inodes} inodes are available"
        ));
    }
    Ok(())
}

fn validate_prepared_report(
    side: &str,
    report: &sync_ops::PreparedApplyReport,
    expected_actions: usize,
) -> Result<()> {
    if report.action_count != expected_actions {
        return Err(eyre!(
            "{} staged preparation reported {} actions, expected {}",
            side,
            report.action_count,
            expected_actions
        ));
    }
    if report.prepared_file_count > report.action_count {
        return Err(eyre!(
            "{} staged preparation reported {} prepared files for {} actions",
            side,
            report.prepared_file_count,
            report.action_count
        ));
    }
    if report.prepared_file_count == 0 && report.prepared_file_bytes != 0 {
        return Err(eyre!(
            "{} staged preparation reported bytes without prepared files",
            side
        ));
    }
    Ok(())
}

fn validate_staged_prepare_barrier(
    local_report: &sync_ops::PreparedApplyReport,
    local_action_count: usize,
    remote_report: &sync_ops::PreparedApplyReport,
    remote_action_count: usize,
) -> Result<()> {
    validate_prepared_report("local", local_report, local_action_count)?;
    validate_prepared_report("remote", remote_report, remote_action_count)
}

fn finish_staged_commit(
    local: Result<state::Entries>,
    remote: std::result::Result<(), RpcError>,
) -> Result<state::Entries> {
    match (local, remote) {
        (Ok(entries), Ok(())) => Ok(entries),
        (Err(local), Ok(())) => Err(local.wrap_err("local staged commit failed")),
        (Ok(_), Err(remote)) => Err(remote_rpc_error("remote staged commit failed", remote)),
        (Err(local), Err(remote)) => Err(eyre!(
            "local staged commit failed: {:#}\nremote staged commit failed: {}",
            local,
            sync_error::render_rpc_error(&remote)
        )),
    }
}

async fn resolve_removal_blockers(
    remote: &rpc::Client,
    local_root: &SyncRoot,
    local_actions: &Actions,
    remote_actions: &Actions,
    scan_policy: &sync_ops::ScanPolicy,
    apply_options: sync_ops::ApplyOptions,
    dry_run: bool,
) -> Result<sync_ops::ApplyOptions> {
    let local_report = sync_ops::preflight_apply_report(
        local_root,
        local_actions,
        Some(scan_policy),
        apply_options,
    )?;
    let local_blocked = local_report.has_unprunable_blockers();
    // A dry run also shows what would be pruned.
    if local_blocked || dry_run {
        print_preflight_report("local", &local_report);
    }

    let remote_report = match remote
        .removal_blocker_report(remote_actions.clone(), apply_options)
        .await
    {
        Ok(report) => report,
        Err(_) if local_blocked => return Err(preflight_blocker_error("local")),
        Err(error) => {
            return Err(remote_rpc_error(
                "Failed to get remote removal blocker report",
                error,
            ))
        }
    };
    let remote_blocked = remote_report.has_unprunable_blockers();
    if remote_blocked || dry_run {
        print_preflight_report("remote", &remote_report);
    }

    if local_blocked {
        return Err(preflight_blocker_error("local"));
    }
    if remote_blocked {
        return Err(preflight_blocker_error("remote"));
    }
    Ok(apply_options)
}

fn preflight_blocker_error(side: &str) -> color_eyre::eyre::Report {
    eyre!(
        "{} preflight found directory removal blockers; resolve them manually, use --prune-ignored for disposable ignored content, or mark disposable patterns in [prune]",
        side
    )
}

fn print_preflight_report(side: &str, report: &sync_ops::ApplyPreflightReport) {
    if report.blockers.is_empty() {
        return;
    }
    println!("{} directory removal blockers:", side.cyan());
    for blocker in &report.blockers {
        let kind = match blocker.kind {
            sync_ops::RemovalBlockerType::Ignored => "ignored",
            sync_ops::RemovalBlockerType::Prune => "prunable",
            sync_ops::RemovalBlockerType::Excluded => "excluded",
            sync_ops::RemovalBlockerType::Unexpected => "unexpected",
        };
        let action = if blocker.prunable {
            "will prune"
        } else {
            "blocks removal"
        };
        if let Some(pattern) = &blocker.pattern {
            println!(
                "  {} {} matched {:?}: {}",
                kind,
                crate::actions::show_path(&blocker.child),
                pattern,
                action
            );
        } else {
            println!(
                "  {} {}: {}",
                kind,
                crate::actions::show_path(&blocker.child),
                action
            );
        }
    }
}

#[cfg(debug_assertions)]
async fn test_pause_until_interrupt(variable: &str, interrupt: &InterruptState) {
    let Ok(raw_ms) = std::env::var(variable) else {
        return;
    };
    let Ok(ms) = raw_ms.parse::<u64>() else {
        return;
    };
    let deadline = tokio::time::Instant::now() + Duration::from_millis(ms);
    while tokio::time::Instant::now() < deadline {
        if matches!(
            interrupt.phase.load(Ordering::SeqCst),
            x if x == InterruptPhase::CancelRequested as u8
                || x == InterruptPhase::CommittedInterrupted as u8
        ) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(not(debug_assertions))]
async fn test_pause_until_interrupt(_variable: &str, _interrupt: &InterruptState) {}

fn install_ctrlc_handler(interrupt: InterruptState) -> Result<()> {
    ctrlc::set_handler(move || {
        handle_interrupt_request(&interrupt);
    })
    .wrap_err("failed to install Ctrl-C handler")?;
    Ok(())
}

fn handle_interrupt_request(interrupt: &InterruptState) {
    match interrupt.request_interrupt() {
        InterruptRequest::Cancel => eprintln!("\nInterrupt requested; stopping safely"),
        InterruptRequest::Deferred => {
            eprintln!("\nInterrupt received; finishing committed sync")
        }
        InterruptRequest::Force => {
            eprintln!("\nSecond interrupt; forcing exit. The next sync recovers from this.");
            interrupt.force_stop_local_server();
            std::process::exit(CTRLC_CODE.into());
        }
    }
}

fn finalize_server<T>(primary: Result<T>, wait: Result<ExitStatus>) -> Result<T> {
    let wait = wait.and_then(|status| {
        if status.success() {
            Ok(())
        } else {
            Err(eyre!("duet server exited with status {}", status))
        }
    });
    match (primary, wait) {
        (Ok(outcome), Ok(())) => Ok(outcome),
        (Err(primary), Ok(())) => Err(primary),
        (Ok(_), Err(wait)) => Err(wait),
        (Err(primary), Err(wait)) => {
            Err(primary.wrap_err(format!("waiting for duet server also failed: {:#}", wait)))
        }
    }
}

fn prepare_context(
    source: ProfileSource,
    path: Option<PathBuf>,
    excludes: &[PathBuf],
) -> Result<SyncContext> {
    let config = profile::load(&source).unwrap_or_else(|e| {
        let diagnostic =
            sync_error::render_error("setup", "load profile", profile_source_path(&source), e);
        sync_error::print_cli_error(eyre!("{}", diagnostic));
        quit::with_code(PROFILE_ERROR_CODE);
    });

    let local_base = crate::full(&config.profile.local).map_err(|e| {
        eyre!(
            "{}",
            sync_error::render_report(
                "setup",
                "resolve local base",
                Some(PathBuf::from(&config.profile.local)),
                e
            )
        )
    })?;
    let (remote_base, remote_server, remote_cmd) = remote::parse_remote(&config.profile.remote)
        .map_err(|e| {
            eyre!(
                "{}",
                sync_error::render_report("setup", "parse remote", None, e)
            )
        })?;

    let scope = normalize_scope(&local_base, path, excludes)?;
    println!(
        "Using profile: {} {}",
        sync_error::escape_control_chars(&config.display_name).cyan(),
        sync_error::display_path(&scope.restrict).yellow()
    );

    let remote_state_dir = remote_state_dir_for_source(&source, remote_server.as_deref(), &config)?;
    let local_ids = local_ids(&config.identity)?;

    Ok(SyncContext {
        profile: config.profile,
        local_id: local_ids.stable,
        legacy_local_id: local_ids.legacy,
        local_base,
        remote_base,
        remote_server,
        remote_cmd,
        scope,
        local_state: config.local_state,
        remote_state_dir,
        server_log: config.server_log,
    })
}

fn remote_rpc_error(context: &str, error: RpcError) -> color_eyre::eyre::Report {
    sync_error::rpc_error_report(context, &error)
}

/// Run something that waits for files. The async threads must not, because they keep the
/// connection alive and react to Ctrl+C.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .wrap_err("local file task failed")
}

/// Something that waits for files whenever it is used, or dropped.
struct BlockingUse<T>(Option<T>);

impl<T: Send + 'static> BlockingUse<T> {
    fn new(value: T) -> Self {
        Self(Some(value))
    }

    async fn with<R: Send + 'static>(
        &mut self,
        work: impl FnOnce(&mut T) -> R + Send + 'static,
    ) -> Result<R> {
        let mut value = self.take()?;
        let (value, result) = blocking(move || {
            let result = work(&mut value);
            (value, result)
        })
        .await?;
        self.0 = Some(value);
        Ok(result)
    }

    async fn finish<R: Send + 'static>(
        &mut self,
        work: impl FnOnce(T) -> R + Send + 'static,
    ) -> Result<R> {
        let value = self.take()?;
        blocking(move || work(value)).await
    }

    fn take(&mut self) -> Result<T> {
        self.0
            .take()
            .ok_or_else(|| eyre!("an earlier local file task failed"))
    }

    /// Drop the value, unless it is gone already.
    async fn close(mut self) {
        if let Some(value) = self.0.take() {
            let _ = blocking(move || drop(value)).await;
        }
    }
}

/// What a wave needs to be prepared on both sides.
struct StagedWave<'a> {
    attempt_id: &'a str,
    local_root: &'a SyncRoot,
    local_state: &'a PathBuf,
    /// What the wave will be saved as.
    pair: &'a PairGeneration,
    actions: &'a Actions,
    tuning: sync_ops::SyncTuning,
    scan_policy: &'a sync_ops::ScanPolicy,
    apply_options: sync_ops::ApplyOptions,
    staging_policy: sync_ops::StagingPolicy,
    planned_hard_links: &'a HashSet<PathBuf>,
    profile_remote: bool,
    interrupt: &'a InterruptState,
    progress: WaveProgress,
}

struct PreparedWave {
    prepared: sync_ops::PreparedApply,
    local_report: sync_ops::PreparedApplyReport,
    remote_report: sync_ops::PreparedApplyReport,
    local_marker_profile: sync_ops::StagedMarkerLifecycleProfile,
    remote_marker_profile: sync_ops::StagedMarkerLifecycleProfile,
    transfer: WaveTransfer,
}

/// How the contents of a wave were exchanged.
#[derive(Default)]
struct WaveTransfer {
    profile: StreamingProfile,
    remote_detail_duration: Duration,
    local_apply_duration: Duration,
    local_detail_duration: Duration,
    remote_apply_duration: Duration,
}

/// What could not be cleaned up after giving up on a wave.
struct WaveCleanup {
    local: Option<color_eyre::eyre::Report>,
    remote: Option<RpcError>,
}

impl WaveCleanup {
    fn is_complete(&self) -> bool {
        self.local.is_none() && self.remote.is_none()
    }

    fn explain(self, primary: color_eyre::eyre::Report) -> color_eyre::eyre::Report {
        add_staged_cleanup_context(primary, self.local, self.remote)
    }

    /// Fail, with the given reason for giving up, unless everything was cleaned up.
    fn result(self, reason: &'static str) -> Result<()> {
        if self.is_complete() {
            return Ok(());
        }
        Err(self.explain(eyre!(reason)))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct WaveProgress {
    wave_number: usize,
    wave_count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamDirection {
    LocalToRemote,
    RemoteToLocal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StreamActivity {
    ReceivingRemote,
    ReadingLocal,
}

fn record_stream_performance(performance: &mut PerformanceProfile, result: &mut PreparedWave) {
    let transfer = &mut result.transfer;
    record_phase_aggregate(
        performance,
        "stream_remote_detail_and_local_apply",
        transfer.remote_detail_duration + transfer.local_apply_duration,
    );
    record_phase_aggregate(
        performance,
        "stream_remote_detail_rpc",
        transfer.remote_detail_duration,
    );
    record_phase_aggregate(
        performance,
        "stream_local_apply",
        transfer.local_apply_duration,
    );
    record_phase_aggregate(
        performance,
        "stream_local_detail_and_remote_apply",
        transfer.local_detail_duration + transfer.remote_apply_duration,
    );
    record_phase_aggregate(
        performance,
        "stream_local_detail",
        transfer.local_detail_duration,
    );
    record_phase_aggregate(
        performance,
        "stream_remote_apply_rpc",
        transfer.remote_apply_duration,
    );
    performance.counters.streamed_details = true;
    merge_streaming_profile(
        &mut performance.counters.streaming,
        std::mem::take(&mut transfer.profile),
    );
}

fn record_phase_aggregate(performance: &mut PerformanceProfile, name: &str, duration: Duration) {
    performance.record_phase_aggregate(name, duration);
}

fn record_staged_commit_profile(
    performance: &mut PerformanceProfile,
    prefix: &str,
    profile: sync_ops::StagedCommitProfile,
) {
    for (suffix, micros) in [
        ("revalidation", profile.revalidation_us),
        ("marker_start", profile.committing_marker_transition_us),
        ("forward_apply", profile.forward_apply_publication_us),
        ("directory_pass", profile.reverse_directory_pass_us),
        ("manifest", profile.manifest_finalization_us),
        ("durability", profile.durability_staging_cleanup_us),
        ("marker_finish", profile.committed_marker_transition_us),
    ] {
        record_phase_aggregate(
            performance,
            &format!("{prefix}_{suffix}"),
            Duration::from_micros(micros),
        );
    }
}

fn record_staged_marker_profile(
    performance: &mut PerformanceProfile,
    prefix: &str,
    profile: sync_ops::StagedMarkerLifecycleProfile,
) {
    for (suffix, micros) in [
        ("preparing_to_prepared", profile.preparing_to_prepared_us),
        (
            "committed_to_state_save",
            profile.committed_to_state_save_us,
        ),
        ("state_save_to_finished", profile.state_save_to_finished_us),
        ("unlink", profile.marker_unlink_us),
        ("parent_sync", profile.marker_parent_sync_us),
    ] {
        record_phase_aggregate(
            performance,
            &format!("{prefix}_{suffix}"),
            Duration::from_micros(micros),
        );
    }
}

fn merge_streaming_profile(target: &mut StreamingProfile, source: StreamingProfile) {
    merge_transfer_stats(&mut target.remote_to_local, source.remote_to_local);
    merge_transfer_stats(&mut target.local_to_remote, source.local_to_remote);
    if let Some(source_remote) = source.remote_server {
        let target_remote = target.remote_server.get_or_insert_with(Default::default);
        target_remote.detail_generate_ms = target_remote
            .detail_generate_ms
            .saturating_add(source_remote.detail_generate_ms);
        target_remote.detail_batches = target_remote
            .detail_batches
            .saturating_add(source_remote.detail_batches);
        target_remote.apply_frames_ms = target_remote
            .apply_frames_ms
            .saturating_add(source_remote.apply_frames_ms);
        target_remote.apply_finish_ms = target_remote
            .apply_finish_ms
            .saturating_add(source_remote.apply_finish_ms);
        target_remote.apply_batches = target_remote
            .apply_batches
            .saturating_add(source_remote.apply_batches);
        merge_transfer_stats(
            &mut target_remote.detail_transfer,
            source_remote.detail_transfer,
        );
        merge_transfer_stats(
            &mut target_remote.apply_transfer,
            source_remote.apply_transfer,
        );
    }
}

fn merge_transfer_stats(target: &mut DetailTransferStats, source: DetailTransferStats) {
    target.batches = target.batches.saturating_add(source.batches);
    target.empty_batches = target.empty_batches.saturating_add(source.empty_batches);
    target.frames = target.frames.saturating_add(source.frames);
    target.message_payload_bytes = target
        .message_payload_bytes
        .saturating_add(source.message_payload_bytes);
    target.reconstructed_bytes = target
        .reconstructed_bytes
        .saturating_add(source.reconstructed_bytes);
    target.file_bytes = target.file_bytes.saturating_add(source.file_bytes);
    target.diff_literal_bytes = target
        .diff_literal_bytes
        .saturating_add(source.diff_literal_bytes);
    target.diff_copy_bytes = target
        .diff_copy_bytes
        .saturating_add(source.diff_copy_bytes);
    target.file_byte_frames = target
        .file_byte_frames
        .saturating_add(source.file_byte_frames);
    target.diff_literal_frames = target
        .diff_literal_frames
        .saturating_add(source.diff_literal_frames);
    target.diff_copy_frames = target
        .diff_copy_frames
        .saturating_add(source.diff_copy_frames);
    target.max_batch_frames = target.max_batch_frames.max(source.max_batch_frames);
    target.max_batch_payload_bytes = target
        .max_batch_payload_bytes
        .max(source.max_batch_payload_bytes);
}

impl StagedWave<'_> {
    /// Stage the wave on both sides. Returns nothing if the user interrupts that.
    /// Unless it succeeds, both sides are cleaned up.
    async fn prepare(
        &self,
        remote: &rpc::Client,
        local_all_old: state::Entries,
        local_signatures: Vec<sync_ops::SignatureWithPath>,
        remote_signatures: Vec<sync_ops::SignatureWithPath>,
    ) -> Result<Option<PreparedWave>> {
        if self.interrupt.is_cancel_requested() {
            return Ok(None);
        }
        let apply_stream = remote
            .begin_staged_apply(self.attempt_id.to_string())
            .await
            .map_err(|e| remote_rpc_error("Couldn't begin remote staged apply", e))?;
        if self.interrupt.is_cancel_requested() {
            self.abort_remote(remote)
                .await
                .result("sync interrupted while beginning staged preparation")?;
            return Ok(None);
        }
        if let Err(error) = self.create_journal().await {
            return Err(self.abort_remote(remote).await.explain(error));
        }

        let result = self
            .exchange(
                remote,
                apply_stream,
                local_all_old,
                local_signatures,
                remote_signatures,
            )
            .await;
        match result {
            Ok(Some(prepared)) => Ok(Some(prepared)),
            Ok(None) => {
                self.abort(remote)
                    .await
                    .result("sync interrupted during staged preparation")?;
                Ok(None)
            }
            Err(error) => Err(self.abort(remote).await.explain(error)),
        }
    }

    async fn create_journal(&self) -> Result<()> {
        let root = self.local_root.clone();
        let state = self.local_state.clone();
        let attempt_id = self.attempt_id.to_string();
        let pair = self.pair.clone();
        let actions = self.actions.clone();
        blocking(move || {
            NewJournal {
                side: "local",
                root: &root,
                state: &state,
                attempt_id: &attempt_id,
                pair: &pair,
                actions: &actions,
            }
            .create()
        })
        .await?
    }

    /// Discard whatever either side has staged.
    async fn abort(&self, remote: &rpc::Client) -> WaveCleanup {
        let state = self.local_state.clone();
        let attempt_id = self.attempt_id.to_string();
        let local = blocking(move || recovery::abort(&state, &attempt_id)).await;
        WaveCleanup {
            local: local.and_then(|result| result).err(),
            ..self.abort_remote(remote).await
        }
    }

    async fn abort_remote(&self, remote: &rpc::Client) -> WaveCleanup {
        WaveCleanup {
            local: None,
            remote: remote
                .abort_staged_apply(self.attempt_id.to_string())
                .await
                .err(),
        }
    }

    async fn exchange(
        &self,
        remote: &rpc::Client,
        apply_stream: sync_ops::ApplyStreamId,
        local_all_old: state::Entries,
        local_signatures: Vec<sync_ops::SignatureWithPath>,
        remote_signatures: Vec<sync_ops::SignatureWithPath>,
    ) -> Result<Option<PreparedWave>> {
        let mut local_applier = BlockingUse::new(sync_ops::DetailApplier::new(
            self.local_root.clone(),
            self.actions.clone(),
            local_all_old,
            self.local_state.clone(),
            self.attempt_id.to_string(),
            Some(self.scan_policy.clone()),
            self.apply_options,
            self.staging_policy,
            self.planned_hard_links.clone(),
        ));
        let result = self
            .exchange_with(
                &mut local_applier,
                remote,
                apply_stream,
                local_signatures,
                remote_signatures,
            )
            .await;
        // It must not hold on to staged files when they are discarded.
        local_applier.close().await;
        result
    }

    async fn exchange_with(
        &self,
        local_applier: &mut BlockingUse<sync_ops::DetailApplier>,
        remote: &rpc::Client,
        apply_stream: sync_ops::ApplyStreamId,
        local_signatures: Vec<sync_ops::SignatureWithPath>,
        remote_signatures: Vec<sync_ops::SignatureWithPath>,
    ) -> Result<Option<PreparedWave>> {
        let total_transfer_bytes = sync_ops::detail_transfer_bytes(self.actions);
        let progress = stream_progress_bar(total_transfer_bytes, self.progress)?;
        let mut transfer = WaveTransfer::default();
        let mut local_producer = BlockingUse::new(sync_ops::DetailProducer::new(
            self.local_root.clone(),
            self.actions.clone(),
            remote_signatures,
            self.tuning.detail_chunk_bytes(),
        ));

        let detail_stream = remote
            .begin_detail_stream(local_signatures, self.tuning.detail_chunk_bytes() as u32)
            .await
            .map_err(|e| remote_rpc_error("Couldn't begin remote detail stream", e))?;
        let transferred = self
            .transfer_details(
                remote,
                detail_stream,
                apply_stream,
                local_applier,
                &mut local_producer,
                &progress,
                total_transfer_bytes,
                &mut transfer,
            )
            .await;
        local_producer.close().await;
        // Close the stream even if it did not get to its end.
        let ended = remote.end_detail_stream(detail_stream).await;
        if !transferred? {
            return Ok(None);
        }
        ended.map_err(|e| remote_rpc_error("Couldn't end remote detail stream", e))?;

        progress.set_message(stream_finishing_message(self.progress));
        let start = Instant::now();
        let (prepared, local_marker_profile) = local_applier
            .finish(|applier| applier.finish_preparation())
            .await?
            .wrap_err("Couldn't finish local staged preparation")?;
        if self.interrupt.is_cancel_requested() {
            return Ok(None);
        }
        let local_report = prepared.report();
        transfer.local_apply_duration += start.elapsed();
        let start = Instant::now();
        let (remote_report, remote_marker_profile) = remote
            .finish_staged_prepare(apply_stream, self.attempt_id.to_string())
            .await
            .map_err(|e| remote_rpc_error("Couldn't finish remote staged preparation", e))?;
        transfer.remote_apply_duration += start.elapsed();
        if self.profile_remote {
            let remote_server_profile = remote
                .stream_performance()
                .await
                .map_err(|e| remote_rpc_error("Couldn't read remote stream performance", e))?;
            if !remote_server_profile.is_empty() {
                transfer.profile.remote_server = Some(remote_server_profile);
            }
        }
        progress.finish_and_clear();
        Ok(Some(PreparedWave {
            prepared,
            local_report,
            remote_report,
            local_marker_profile,
            remote_marker_profile,
            transfer,
        }))
    }

    /// Exchange the contents that both sides need. Returns whether that finished before
    /// the user interrupted it.
    #[allow(clippy::too_many_arguments)]
    async fn transfer_details(
        &self,
        remote: &rpc::Client,
        detail_stream: sync_ops::DetailStreamId,
        apply_stream: sync_ops::ApplyStreamId,
        local_applier: &mut BlockingUse<sync_ops::DetailApplier>,
        local_producer: &mut BlockingUse<sync_ops::DetailProducer>,
        progress: &indicatif::ProgressBar,
        total_transfer_bytes: u64,
        transfer: &mut WaveTransfer,
    ) -> Result<bool> {
        let mut progress_position = 0;
        let mut local_done = false;
        let mut remote_done = false;
        while !local_done || !remote_done {
            if self.interrupt.is_cancel_requested() {
                return Ok(false);
            }
            if !remote_done {
                progress.set_message(stream_activity_message(
                    self.progress,
                    StreamActivity::ReceivingRemote,
                ));
                let start = Instant::now();
                let frames = remote
                    .next_detail_chunks(
                        detail_stream,
                        self.tuning.detail_batch_frames() as u32,
                        self.tuning.detail_batch_payload_bytes() as u32,
                    )
                    .await
                    .map_err(|e| remote_rpc_error("Couldn't read remote detail stream", e))?;
                transfer.remote_detail_duration += start.elapsed();
                if self.interrupt.is_cancel_requested() {
                    return Ok(false);
                }
                transfer.profile.remote_to_local.record_batch(&frames);
                if frames.is_empty() {
                    remote_done = true;
                } else {
                    update_stream_progress_message(
                        progress,
                        self.progress,
                        StreamDirection::RemoteToLocal,
                        self.actions,
                        &frames,
                    );
                    let transfer_bytes = sync_ops::detail_frames_transfer_bytes(&frames);
                    let start = Instant::now();
                    local_applier
                        .with(|applier| {
                            frames
                                .into_iter()
                                .try_for_each(|frame| applier.apply_frame(frame))
                        })
                        .await??;
                    advance_stream_progress(
                        progress,
                        &mut progress_position,
                        total_transfer_bytes,
                        transfer_bytes,
                    );
                    transfer.local_apply_duration += start.elapsed();
                }
            }

            if !local_done {
                if self.interrupt.is_cancel_requested() {
                    return Ok(false);
                }
                progress.set_message(stream_activity_message(
                    self.progress,
                    StreamActivity::ReadingLocal,
                ));
                let start = Instant::now();
                let max_frames = self.tuning.detail_batch_frames();
                let max_bytes = self.tuning.detail_batch_payload_bytes();
                let frames = local_producer
                    .with(move |producer| producer.next_frames(max_frames, max_bytes))
                    .await??;
                transfer.local_detail_duration += start.elapsed();
                transfer.profile.local_to_remote.record_batch(&frames);
                if frames.is_empty() {
                    local_done = true;
                } else {
                    update_stream_progress_message(
                        progress,
                        self.progress,
                        StreamDirection::LocalToRemote,
                        self.actions,
                        &frames,
                    );
                    let transfer_bytes = sync_ops::detail_frames_transfer_bytes(&frames);
                    let start = Instant::now();
                    if !apply_detail_frames(remote, apply_stream, frames, self.interrupt).await? {
                        return Ok(false);
                    }
                    advance_stream_progress(
                        progress,
                        &mut progress_position,
                        total_transfer_bytes,
                        transfer_bytes,
                    );
                    transfer.remote_apply_duration += start.elapsed();
                }
            }
        }
        Ok(true)
    }
}

fn add_staged_cleanup_context(
    primary: color_eyre::eyre::Report,
    local_cleanup: Option<color_eyre::eyre::Report>,
    remote_cleanup: Option<RpcError>,
) -> color_eyre::eyre::Report {
    let mut cleanup_errors = Vec::new();
    if let Some(error) = local_cleanup {
        cleanup_errors.push(format!("local abort: {:#}", error));
    }
    if let Some(error) = remote_cleanup {
        cleanup_errors.push(format!(
            "remote abort: {}",
            sync_error::render_rpc_error(&error)
        ));
    }
    if cleanup_errors.is_empty() {
        primary
    } else {
        primary.wrap_err(format!(
            "staged preparation cleanup also failed ({})",
            cleanup_errors.join("; ")
        ))
    }
}

async fn apply_detail_frames(
    remote: &rpc::Client,
    remote_apply_stream: sync_ops::ApplyStreamId,
    frames: Vec<sync_ops::DetailFrame>,
    interrupt: &InterruptState,
) -> Result<bool> {
    for batch in route_file_byte_frames(frames) {
        match batch {
            ApplyDetailBatch::Frames(frames) => {
                remote
                    .apply_detail_chunks(remote_apply_stream, frames)
                    .await
                    .map_err(|e| remote_rpc_error("Couldn't apply remote detail stream", e))?;
            }
            ApplyDetailBatch::FileByteChunk(chunk) => {
                remote
                    .apply_file_byte_chunk(remote_apply_stream, chunk)
                    .await
                    .map_err(|e| remote_rpc_error("Couldn't apply remote file byte stream", e))?;
            }
        }
        if interrupt.is_cancel_requested() {
            return Ok(false);
        }
    }

    Ok(true)
}

enum ApplyDetailBatch {
    Frames(Vec<sync_ops::DetailFrame>),
    FileByteChunk(sync_ops::FileByteChunk),
}

fn route_file_byte_frames(frames: Vec<sync_ops::DetailFrame>) -> Vec<ApplyDetailBatch> {
    let mut batches = Vec::new();
    let mut buffered = Vec::new();
    for frame in frames {
        match frame.payload {
            sync_ops::DetailPayload::FileBytes(bytes)
                if should_apply_file_bytes_as_chunk(bytes.len()) =>
            {
                if !buffered.is_empty() {
                    batches.push(ApplyDetailBatch::Frames(std::mem::take(&mut buffered)));
                }
                batches.push(ApplyDetailBatch::FileByteChunk(
                    sync_ops::FileByteChunk::new(frame.action_index, bytes),
                ));
            }
            payload => buffered.push(sync_ops::DetailFrame {
                action_index: frame.action_index,
                payload,
            }),
        }
    }

    if !buffered.is_empty() {
        batches.push(ApplyDetailBatch::Frames(buffered));
    }

    batches
}

fn should_apply_file_bytes_as_chunk(len: usize) -> bool {
    len >= FILE_BYTE_CHUNK_RPC_THRESHOLD
}

fn stream_progress_bar(
    total_transfer_bytes: u64,
    mode: WaveProgress,
) -> Result<indicatif::ProgressBar> {
    progress::bytes_bar(total_transfer_bytes, stream_initial_message(mode))
}

fn stream_initial_message(mode: WaveProgress) -> String {
    staged_lifecycle_message("preparing changes", mode.wave_number, mode.wave_count)
}

fn stream_action_message(mode: WaveProgress, direction: StreamDirection, path: &PathBuf) -> String {
    let operation = stream_operation_message(mode);
    let direction = match direction {
        StreamDirection::LocalToRemote => "local -> remote",
        StreamDirection::RemoteToLocal => "local <- remote",
    };
    format!(
        "{operation}, {direction}: {}",
        crate::actions::show_path(path)
    )
}

fn stream_activity_message(mode: WaveProgress, activity: StreamActivity) -> String {
    let operation = stream_operation_message(mode);
    let activity = match activity {
        StreamActivity::ReceivingRemote => "receiving remote changes",
        StreamActivity::ReadingLocal => "reading local changes",
    };
    format!("{operation}, {activity}")
}

fn stream_operation_message(mode: WaveProgress) -> String {
    if mode.wave_count > 1 {
        format!("preparing wave {}/{}", mode.wave_number, mode.wave_count)
    } else {
        "preparing".to_string()
    }
}

fn update_stream_progress_message(
    progress: &indicatif::ProgressBar,
    mode: WaveProgress,
    direction: StreamDirection,
    actions: &[Action],
    frames: &[sync_ops::DetailFrame],
) {
    let Some(action) = representative_stream_action_index(frames)
        .and_then(|action_index| actions.get(action_index))
    else {
        return;
    };
    progress.set_message(stream_action_message(mode, direction, action.path()));
}

fn representative_stream_action_index(frames: &[sync_ops::DetailFrame]) -> Option<usize> {
    let mut current_action = None;
    let mut current_bytes = 0u64;
    let mut best = None;

    for frame in frames {
        if current_action != Some(frame.action_index) {
            if let Some(action_index) = current_action {
                if best
                    .map(|(_, best_bytes)| current_bytes >= best_bytes)
                    .unwrap_or(true)
                {
                    best = Some((action_index, current_bytes));
                }
            }
            current_action = Some(frame.action_index);
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(sync_ops::detail_frame_transfer_bytes(frame));
    }

    if let Some(action_index) = current_action {
        if best
            .map(|(_, best_bytes)| current_bytes >= best_bytes)
            .unwrap_or(true)
        {
            best = Some((action_index, current_bytes));
        }
    }

    best.map(|(action_index, _)| action_index as usize)
}

fn stream_finishing_message(mode: WaveProgress) -> String {
    staged_lifecycle_message("sealing staged files", mode.wave_number, mode.wave_count)
}

fn staged_lifecycle_message(phase: &str, wave_number: usize, wave_count: usize) -> String {
    if wave_count > 1 {
        format!("{phase} (wave {wave_number}/{wave_count})")
    } else {
        phase.to_string()
    }
}

fn advance_stream_progress(
    progress: &indicatif::ProgressBar,
    position: &mut u64,
    total_transfer_bytes: u64,
    transfer_bytes: u64,
) {
    if transfer_bytes == 0 {
        return;
    }

    *position = position.saturating_add(transfer_bytes);
    if total_transfer_bytes > 0 {
        *position = (*position).min(total_transfer_bytes);
    }

    progress.set_position(*position);
}

fn show_debug_info(info: &rpc::ServerInfo, tuning: sync_ops::SyncTuning) {
    println!("Debug information:");
    println!("  client version: {}", rpc::duet_version());
    println!(
        "  server version: {}",
        sync_error::escape_control_chars(&info.duet_version)
    );
    // The connection fails unless both sides speak the same version.
    println!("  protocol: {}", rpc::PROTOCOL_VERSION);
    println!("  sync tuning: {}", format_sync_tuning(tuning));
}

fn format_sync_tuning(tuning: sync_ops::SyncTuning) -> String {
    let tuning = tuning.normalized();
    format!(
        "signature-window={}..{} bytes, detail-chunk={}, detail-batch-frames={}, detail-batch-payload={}",
        indicatif::HumanBytes(tuning.signature_window_min as u64),
        indicatif::HumanBytes(tuning.signature_window_max as u64),
        indicatif::HumanBytes(tuning.detail_chunk_bytes as u64),
        tuning.detail_batch_frames,
        indicatif::HumanBytes(tuning.detail_batch_payload_bytes as u64)
    )
}

async fn find_hard_linked_targets(
    remote: &rpc::Client,
    local_root: &SyncRoot,
    actions: &Actions,
    remote_actions: &Actions,
) -> Result<sync_ops::HardLinkedTargets> {
    let local = sync_ops::hard_linked_files(local_root, sync_ops::file_metadata_targets(actions))?;
    let paths = sync_ops::file_metadata_targets(remote_actions);
    let remote = if !paths.is_empty() {
        remote
            .hard_linked_files(paths)
            .await
            .map_err(|e| remote_rpc_error("Couldn't inspect remote hard links", e))?
    } else {
        Default::default()
    };
    Ok(sync_ops::HardLinkedTargets { local, remote })
}

fn profile_source_path(source: &ProfileSource) -> Option<PathBuf> {
    match source {
        ProfileSource::Named(name) => profile::location(name).ok(),
        ProfileSource::File(path) => Some(path.clone()),
    }
}

async fn open_remote_session(remote_server: Option<String>) -> Option<Session> {
    if let Some(server) = remote_server {
        let session_result = SessionBuilder::default()
            .control_directory(std::env::temp_dir())
            .control_persist(ControlPersist::ClosedAfterInitialConnection)
            .known_hosts_check(KnownHosts::Strict)
            .connect_mux(server)
            .await;
        match session_result {
            Ok(session) => Some(session),
            Err(e) => {
                let display = e.to_string();
                let debug = format!("{:?}", e);
                let diagnostic =
                    sync_error::render_message("setup", "open SSH session", None, &display);
                let report = match ssh_permission_advice(&display, &debug) {
                    Some(advice) => sync_error::advised_error(diagnostic, advice),
                    None => eyre!("{}", diagnostic),
                };
                sync_error::print_cli_error(report);
                log::error!("Unable to get SSH session: {:?}", e);
                quit::with_code(SSH_ERROR_CODE);
            }
        }
    } else {
        None
    }
}

fn ssh_permission_advice(display: &str, debug: &str) -> Option<sync_error::Advice> {
    let combined = format!("{}\n{}", display, debug).to_lowercase();

    if combined.contains("bad permissions")
        || combined.contains("bad owner or permissions")
        || combined.contains("permissions are too open")
        || combined.contains("unprotected private key")
    {
        return Some(sync_error::Advice::hint(
            "OpenSSH rejected a key or SSH config because its permissions are too open; set \
             ~/.ssh to mode 700 and your private key files to mode 600, then retry.",
        ));
    }

    if combined.contains("permission denied") && combined.contains("publickey") {
        return Some(sync_error::Advice::hint(
            "SSH public-key authentication failed; check that the correct key is loaded and that \
             private key permissions are mode 600.",
        ));
    }

    None
}

fn build_actions(local_changes: &state::Changes, remote_changes: &state::Changes) -> Actions {
    utils::match_sorted(local_changes.iter(), remote_changes.iter())
        .filter_map(|(lc, rc)| Action::create(lc, rc))
        .collect()
}

fn filter_unapplied_dependencies(
    actions: Actions,
    skipped_paths: &HashSet<PathBuf>,
) -> (Actions, Vec<PathBuf>, Vec<PathBuf>) {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum BlockOrigin {
        Conflict,
        Skipped,
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Status {
        Active,
        DirectUnapplied,
        ConflictDependent,
        SkippedDependent,
    }

    let mut statuses = vec![Status::Active; actions.len()];
    let mut blocked_origins: std::collections::HashMap<PathBuf, BlockOrigin> =
        std::collections::HashMap::new();
    for (idx, action) in actions.iter().enumerate() {
        if skipped_paths.contains(action.path()) {
            statuses[idx] = Status::DirectUnapplied;
            blocked_origins.insert(action.path().clone(), BlockOrigin::Skipped);
        } else if action.is_unresolved_conflict() {
            statuses[idx] = Status::DirectUnapplied;
            blocked_origins.insert(action.path().clone(), BlockOrigin::Conflict);
        }
    }

    // Propagate structural dependencies to a fixed point so actions below a suppressed
    // directory removal/replacement are also blocked rather than failing preflight or
    // implicitly recreating a removed parent directory.
    loop {
        if blocked_origins.is_empty() {
            break;
        }
        let mut sorted_blocked: Vec<PathBuf> = blocked_origins.keys().cloned().collect();
        sorted_blocked.sort();
        let mut newly_blocked: Vec<(usize, PathBuf, BlockOrigin)> = Vec::new();

        for (idx, action) in actions.iter().enumerate() {
            if statuses[idx] != Status::Active {
                continue;
            }
            let path = action.path();
            let ancestor_origin = path
                .ancestors()
                .skip(1)
                .find_map(|ancestor| blocked_origins.get(ancestor).copied());
            let descendant_origin = if ancestor_origin.is_none() && action_removes_directory(action)
            {
                let first = sorted_blocked.partition_point(|p| p.as_path() <= path.as_path());
                sorted_blocked[first..]
                    .iter()
                    .take_while(|descendant| descendant.starts_with(path))
                    .filter_map(|descendant| blocked_origins.get(descendant).copied())
                    .fold(None, |acc, origin| match (acc, origin) {
                        (Some(BlockOrigin::Conflict), _) | (_, BlockOrigin::Conflict) => {
                            Some(BlockOrigin::Conflict)
                        }
                        (_, origin) => Some(origin),
                    })
            } else {
                None
            };

            if let Some(origin) = ancestor_origin.or(descendant_origin) {
                newly_blocked.push((idx, path.clone(), origin));
            }
        }

        if newly_blocked.is_empty() {
            break;
        }
        for (idx, path, origin) in newly_blocked {
            statuses[idx] = match origin {
                BlockOrigin::Conflict => Status::ConflictDependent,
                BlockOrigin::Skipped => Status::SkippedDependent,
            };
            blocked_origins.insert(path, origin);
        }
    }

    let mut active = Vec::new();
    let mut conflict_dependent = Vec::new();
    let mut skipped_dependent = Vec::new();
    for (action, status) in actions.into_iter().zip(statuses) {
        match status {
            Status::Active => active.push(action),
            Status::DirectUnapplied => {}
            Status::ConflictDependent => conflict_dependent.push(action.path().clone()),
            Status::SkippedDependent => skipped_dependent.push(action.path().clone()),
        }
    }
    (active, conflict_dependent, skipped_dependent)
}

fn action_removes_directory(action: &Action) -> bool {
    match action {
        Action::Local(change) | Action::Remote(change) => change_removes_directory(change),
        Action::ResolvedLocal(_, change) | Action::ResolvedRemote(_, change) => {
            change_removes_directory(change)
        }
        Action::Identical(local, remote) => {
            change_removes_directory(local) || change_removes_directory(remote)
        }
        Action::Conflict(_, _) => false,
    }
}

fn change_removes_directory(change: &Change) -> bool {
    match change {
        Change::Removed(entry) => entry.is_dir(),
        Change::Modified(old, new) => old.is_dir() && !new.is_dir(),
        Change::Added(_) => false,
    }
}

fn build_migration_actions(
    local_changes: &state::Changes,
    remote_changes: &state::Changes,
    local_current: &state::Entries,
    remote_current: &state::Entries,
) -> Actions {
    use std::collections::BTreeSet;
    let mut paths = BTreeSet::new();
    paths.extend(local_current.iter().map(|entry| entry.path().clone()));
    paths.extend(remote_current.iter().map(|entry| entry.path().clone()));
    paths.extend(local_changes.iter().map(|change| change.path().clone()));
    paths.extend(remote_changes.iter().map(|change| change.path().clone()));

    paths
        .into_iter()
        .filter_map(|path| {
            let local = local_current
                .binary_search_by(|entry| entry.path().cmp(&path))
                .ok()
                .map(|i| &local_current[i]);
            let remote = remote_current
                .binary_search_by(|entry| entry.path().cmp(&path))
                .ok()
                .map(|i| &remote_current[i]);
            let local_change = local_changes
                .binary_search_by(|change| change.path().cmp(&path))
                .ok()
                .map(|i| &local_changes[i]);
            let remote_change = remote_changes
                .binary_search_by(|change| change.path().cmp(&path))
                .ok()
                .map(|i| &remote_changes[i]);
            let equivalent = match (local, remote) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    crate::scan::change::same(&Change::Added(a.clone()), &Change::Added(b.clone()))
                }
                _ => false,
            };

            // Only one side changed, but the two old baselines may never have agreed.
            // Do not replace anything that the changed side's baseline does not know.
            let diverged = |change: Option<&Change>, target: Option<&scan::DirEntryWithMeta>| {
                let baseline = match change {
                    Some(Change::Removed(old) | Change::Modified(old, _)) => Some(old),
                    _ => None,
                };
                target.map_or(false, |target| {
                    !baseline.map_or(false, |baseline| target.matches_baseline(baseline))
                })
            };

            match (local_change.is_some(), remote_change.is_some(), equivalent) {
                (true, false, false) if diverged(local_change, remote) => {
                    Some(migration_conflict(local, remote))
                }
                (false, true, false) if diverged(remote_change, local) => {
                    Some(migration_conflict(local, remote))
                }
                (true, false, true) | (false, true, true) => match (local, remote) {
                    (Some(a), Some(b)) => Some(Action::Identical(
                        Change::Added(a.clone()),
                        Change::Added(b.clone()),
                    )),
                    _ => None,
                },
                (true, false, false) => migration_change(remote, local).map(Action::Remote),
                (false, true, false) => migration_change(local, remote).map(Action::Local),
                (true, true, true) => match (local, remote) {
                    (Some(a), Some(b)) => Some(Action::Identical(
                        Change::Added(a.clone()),
                        Change::Added(b.clone()),
                    )),
                    (None, None) => None,
                    _ => unreachable!(),
                },
                (true, true, false) | (false, false, false) => {
                    Some(migration_conflict(local, remote))
                }
                (false, false, true) => None,
            }
        })
        .collect()
}

fn migration_conflict(
    local: Option<&crate::scan::DirEntryWithMeta>,
    remote: Option<&crate::scan::DirEntryWithMeta>,
) -> Action {
    match (local, remote) {
        (Some(local), Some(remote)) => Action::Conflict(
            Change::Modified(remote.clone(), local.clone()),
            Change::Modified(local.clone(), remote.clone()),
        ),
        (None, Some(remote)) => Action::Conflict(
            Change::Removed(remote.clone()),
            Change::Modified(remote.clone(), remote.clone()),
        ),
        (Some(local), None) => Action::Conflict(
            Change::Modified(local.clone(), local.clone()),
            Change::Removed(local.clone()),
        ),
        (None, None) => unreachable!("migration conflict requires a current entry"),
    }
}

fn migration_change(
    old: Option<&crate::scan::DirEntryWithMeta>,
    new: Option<&crate::scan::DirEntryWithMeta>,
) -> Option<Change> {
    match (old, new) {
        (None, None) => None,
        (None, Some(new)) => Some(Change::Added(new.clone())),
        (Some(old), None) => Some(Change::Removed(old.clone())),
        (Some(old), Some(new)) => Some(Change::Modified(old.clone(), new.clone())),
    }
}

fn show_dry_run_actions(actions: &Actions, verbose: bool, depth: Option<usize>, base: &Path) {
    if !actions.is_empty() || depth == Some(0) {
        resolution::show_actions(actions, verbose, depth, base);
    }
}

fn finish_dry_run(total_actions: usize, active_actions: usize, unresolved_conflicts: usize) {
    if total_actions == 0 {
        println!("Dry run completed: no changes detected");
    } else if unresolved_conflicts > 0 {
        println!(
            "Dry run completed with {} unresolved conflicts. Checks for those paths are incomplete until the conflicts are resolved.",
            unresolved_conflicts
        );
    } else if active_actions == 0 {
        println!("Dry run completed: no changes would be applied");
    } else {
        println!("Dry run completed: no changes applied");
    }
}

fn resolve_actions(
    actions: &mut Actions,
    options: SyncOptions,
    base: &Path,
    allow_skip: bool,
) -> Result<(AllResolution, HashSet<PathBuf>)> {
    let SyncOptions {
        interactive,
        yes,
        dry_run: _,
        batch,
        force,
        verbose,
        depth,
        debug_info: _,
        prune_ignored: _,
        profile_performance: _,
        profile_performance_json: _,
        ..
    } = options;

    if actions.is_empty() {
        if depth == Some(0) {
            resolution::show_actions(actions, verbose, depth, base);
        }
        println!("No changes detected");
        return Ok((AllResolution::Proceed, HashSet::new()));
    }

    let num_conflicts = num_unresolved_conflicts(actions.iter());
    let num_identical = num_identical(actions.iter());

    let (resolution, skipped) = if batch {
        resolution::show_actions(&actions, verbose, depth, base);
        let res = if force {
            AllResolution::Force
        } else if num_conflicts > 0 {
            println!(
                "{} conflicts found; {}\n",
                num_conflicts,
                "aborting".bright_red()
            );
            AllResolution::Abort
        } else {
            AllResolution::Proceed
        };
        (res, HashSet::new())
    } else if interactive && (num_identical < actions.len() || verbose) {
        let (resolution, skipped) = if yes && num_conflicts == 0 {
            (AllResolution::Proceed, HashSet::new())
        } else {
            resolution::resolve_interactive(actions, verbose, depth, base, allow_skip)?
        };
        let discards = resolution::keep_directories_of_resolved_entries(actions, &skipped);
        let summary_depth = if discards { None } else { depth };
        resolution::show_actions_with_skipped(&actions, &skipped, verbose, summary_depth, base);
        let final_resolution =
            if discards && matches!(resolution, AllResolution::Proceed | AllResolution::Force) {
                // The plan that was accepted did not show this yet.
                match resolution::confirm(&console::Term::stdout())? {
                    AllResolution::Proceed => resolution,
                    declined => declined,
                }
            } else {
                resolution
            };
        (final_resolution, skipped)
    } else {
        resolution::show_actions(&actions, verbose, depth, base);
        let res = if yes && num_conflicts == 0 {
            AllResolution::Proceed
        } else {
            resolution::resolve_sequential(actions, verbose)?
        };
        (res, HashSet::new())
    };

    Ok((resolution, skipped))
}

fn normalize_path(local_base: &PathBuf, path: &PathBuf) -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    normalize_path_from_cwd(local_base, path, &cwd)
}

fn normalize_scope(
    local_base: &PathBuf,
    restrict: Option<PathBuf>,
    excludes: &[PathBuf],
) -> Result<scan::ScanScope> {
    let restrict = normalize_path(local_base, &restrict.unwrap_or_default())?;
    let excludes = excludes
        .iter()
        .map(|path| normalize_exclusion(local_base, path))
        .collect::<Result<Vec<_>>>()?;
    Ok(scan::ScanScope::new(restrict, excludes))
}

fn normalize_exclusion(local_base: &PathBuf, path: &PathBuf) -> Result<PathBuf> {
    let cwd = std::env::current_dir()?;
    let absolute = if path.is_absolute() {
        path.clone()
    } else {
        let anchor = if path.starts_with("./")
            || path.starts_with("../")
            || path == Path::new(".")
            || path == Path::new("..")
        {
            cwd.as_path()
        } else {
            local_base.as_path()
        };
        anchor.join(path)
    };

    // Exclusions identify entries in the scanned namespace. Resolve their
    // ancestors for containment checks, but preserve the final component so an
    // existing or broken symlink excludes the symlink rather than its target.
    let resolved = match (absolute.parent(), absolute.file_name()) {
        (Some(parent), Some(name)) => resolve_existing_prefix(parent)?.join(name),
        _ => resolve_existing_prefix(&absolute)?,
    };
    let relative = match resolved.strip_prefix(local_base) {
        Ok(relative) => relative.to_path_buf(),
        Err(_) => {
            let canonical_base = local_base.canonicalize().wrap_err_with(|| {
                format!("unable to resolve local base {}", local_base.display())
            })?;
            resolved
                .strip_prefix(&canonical_base)
                .map(Path::to_path_buf)
                .wrap_err_with(|| {
                    format!(
                        "excluded path {} is outside local base {}",
                        resolved.display(),
                        local_base.display()
                    )
                })?
        }
    };
    validate_relative_restriction(&relative)?;
    Ok(relative)
}

fn normalize_path_from_cwd(local_base: &PathBuf, path: &PathBuf, cwd: &Path) -> Result<PathBuf> {
    if path.is_absolute() {
        return normalize_absolute_restriction(local_base, path);
    }

    let anchor = if path.starts_with("./")
        || path.starts_with("../")
        || path == Path::new(".")
        || path == Path::new("..")
    {
        cwd
    } else {
        local_base.as_path()
    };
    normalize_absolute_restriction(local_base, &anchor.join(path))
}

fn normalize_absolute_restriction(local_base: &PathBuf, path: &Path) -> Result<PathBuf> {
    let path = resolve_existing_prefix(path)?;
    let relative = match path.strip_prefix(local_base) {
        Ok(relative) => relative.to_path_buf(),
        Err(_) => {
            let canonical_base = local_base.canonicalize().wrap_err_with(|| {
                format!("unable to resolve local base {}", local_base.display())
            })?;
            path.strip_prefix(&canonical_base)
                .map(Path::to_path_buf)
                .wrap_err_with(|| {
                    format!(
                        "restricted path {} is outside local base {}",
                        path.display(),
                        local_base.display()
                    )
                })?
        }
    };
    validate_relative_restriction(&relative)?;
    Ok(relative)
}

fn resolve_existing_prefix(path: &Path) -> Result<PathBuf> {
    let mut resolved = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => resolved.push(prefix.as_os_str()),
            Component::RootDir => resolved = PathBuf::from("/"),
            Component::CurDir => {}
            Component::ParentDir => {
                resolved.pop();
            }
            Component::Normal(component) => {
                resolved.push(component);
                if resolved.exists() {
                    resolved = resolved.canonicalize().wrap_err_with(|| {
                        format!("unable to resolve restricted path {}", path.display())
                    })?;
                }
            }
        }
    }
    Ok(resolved)
}

fn validate_relative_restriction(path: &Path) -> Result<()> {
    for component in path.components() {
        match component {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir => {
                return Err(eyre!(
                    "restricted path {} must not contain .. components",
                    path.display()
                ));
            }
            Component::Prefix(_) | Component::RootDir => {
                return Err(eyre!(
                    "restricted path {} must be relative to the local base",
                    path.display()
                ));
            }
        }
    }
    Ok(())
}

fn remote_state_dir_for_source(
    source: &ProfileSource,
    remote_server: Option<&str>,
    config: &profile::ProfileConfig,
) -> Result<Option<PathBuf>> {
    match source {
        ProfileSource::Named(_) => Ok(None),
        ProfileSource::File(_) if remote_server.is_some() => Err(eyre!(
            "--profile-file cannot be used with SSH remotes because the derived remote state directory {} is local to this client; use a named profile or a local remote",
            config.remote_state_dir.display()
        )),
        ProfileSource::File(_) => Ok(Some(config.remote_state_dir.clone())),
    }
}

fn local_ids(name: &str) -> Result<LocalIds> {
    let (mid, legacy_mid) = match machine_uid::get() {
        Ok(mid) => (mid.clone(), mid),
        Err(e) => {
            log::warn!(
                "Unable to read machine id: {:?}; using persisted Duet client id",
                e
            );
            (profile::client_id()?, "unknown-machine".to_string())
        }
    };

    Ok(LocalIds {
        stable: stable_local_id(&mid, name),
        legacy: Some(legacy_local_id(&legacy_mid, name)),
    })
}

fn legacy_local_id(machine_id: &str, name: &str) -> String {
    let mut s = DefaultHasher::new();
    machine_id.hash(&mut s);
    name.hash(&mut s);
    format!("{:x}", s.finish())
}

fn stable_local_id(machine_id: &str, name: &str) -> String {
    let mut input = Vec::new();
    input.extend_from_slice(machine_id.as_bytes());
    input.push(0);
    input.extend_from_slice(name.as_bytes());

    let hash = blake2_rfc::blake2b::blake2b(16, &[], &input);
    hash.as_bytes()
        .iter()
        .map(|byte| format!("{:02x}", byte))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan;

    const SINGLE_WAVE: WaveProgress = WaveProgress {
        wave_number: 1,
        wave_count: 1,
    };

    fn staging_test_options() -> SyncOptions {
        SyncOptions {
            interactive: false,
            yes: false,
            dry_run: false,
            batch: true,
            force: false,
            verbose: false,
            debug_info: false,
            prune_ignored: false,
            allow_root_change: false,
            allow_bulk_delete: false,
            reconcile: false,
            depth: None,
            excludes: Vec::new(),
            profile_performance: false,
            profile_performance_json: None,
            staging_policy: sync_ops::StagingPolicy {
                limit_bytes: Some(123),
                reserve: sync_ops::StagingReserve::BasisPoints(500),
            },
            staging_policy_explicit: true,
            staging_reserve_explicit: false,
        }
    }

    #[tokio::test]
    async fn waiting_for_files_does_not_stop_async_tasks() {
        struct Files(std::sync::mpsc::Receiver<()>, std::sync::mpsc::Sender<()>);
        impl Drop for Files {
            fn drop(&mut self) {
                self.0.recv().unwrap();
                self.1.send(()).unwrap();
            }
        }
        // Each step needs something from an async task, which shares the only async thread.
        let (sender, receiver) = std::sync::mpsc::channel();
        let (dropped, is_dropped) = std::sync::mpsc::channel();
        let mut files = BlockingUse::new(Files(receiver, dropped));
        let help = || {
            let sender = sender.clone();
            tokio::spawn(async move { sender.send(()).unwrap() });
        };

        help();
        files.with(|files| files.0.recv()).await.unwrap().unwrap();
        help();
        files.close().await;

        is_dropped.try_recv().unwrap();
    }

    #[tokio::test]
    async fn nothing_uses_files_after_a_task_has_panicked() {
        let mut files = BlockingUse::new(());
        assert!(files.with(|_| panic!("expected")).await.is_err());
        assert!(files.with(|_| ()).await.is_err());
        assert!(files.finish(|_| ()).await.is_err());
        files.close().await;
    }

    #[test]
    fn profile_staging_reserve_applies_unless_cli_overrides_it() {
        let mut options = staging_test_options();
        apply_profile_staging_reserve(&mut options, Some(sync_ops::StagingReserve::Bytes(10_000)));
        assert_eq!(
            options.staging_policy,
            sync_ops::StagingPolicy {
                limit_bytes: Some(123),
                reserve: sync_ops::StagingReserve::Bytes(10_000),
            }
        );
        assert!(options.staging_policy_explicit);

        options.staging_reserve_explicit = true;
        options.staging_policy.reserve = sync_ops::StagingReserve::Bytes(20_000);
        apply_profile_staging_reserve(&mut options, Some(sync_ops::StagingReserve::Bytes(30_000)));
        assert_eq!(
            options.staging_policy.reserve,
            sync_ops::StagingReserve::Bytes(20_000)
        );
    }

    #[test]
    fn precommit_interrupt_wins_over_commit() {
        let interrupt = InterruptState::new();

        assert_eq!(interrupt.request_interrupt(), InterruptRequest::Cancel);
        assert!(!interrupt.try_begin_commit());
        assert!(interrupt.is_cancel_requested());
    }

    #[test]
    fn commit_wins_over_later_interrupt() {
        let interrupt = InterruptState::new();

        assert!(interrupt.try_begin_commit());
        assert_eq!(interrupt.request_interrupt(), InterruptRequest::Deferred);
        assert!(!interrupt.is_cancel_requested());
    }

    #[test]
    fn completed_checkpoint_reopens_interrupt_fence() {
        let interrupt = InterruptState::new();

        assert!(interrupt.try_begin_commit());
        assert!(interrupt.try_reset_after_checkpoint());
        assert_eq!(interrupt.request_interrupt(), InterruptRequest::Cancel);
        assert!(!interrupt.try_begin_commit());
    }

    #[test]
    fn deferred_interrupt_wins_over_checkpoint_reset() {
        let interrupt = InterruptState::new();

        assert!(interrupt.try_begin_commit());
        assert_eq!(interrupt.request_interrupt(), InterruptRequest::Deferred);
        assert!(!interrupt.try_reset_after_checkpoint());
        assert!(!interrupt.is_cancel_requested());
    }

    #[test]
    fn second_interrupt_requests_force() {
        let interrupt = InterruptState::new();

        assert_eq!(interrupt.request_interrupt(), InterruptRequest::Cancel);
        assert_eq!(interrupt.request_interrupt(), InterruptRequest::Force);
    }

    #[test]
    fn postcommit_interrupt_preserves_completed_success() {
        let interrupt = InterruptState::new();

        assert!(interrupt.try_begin_commit());
        assert_eq!(interrupt.request_interrupt(), InterruptRequest::Deferred);
        interrupt.complete();
        assert!(!interrupt.is_cancel_requested());
        assert_eq!(interrupt.request_interrupt(), InterruptRequest::Force);
    }

    fn digested_entry(path: &str, contents: &[u8]) -> scan::DirEntryWithMeta {
        let mut entry = scan::DirEntryWithMeta::test_file_with_size(
            PathBuf::from(path),
            contents.len() as u64,
            adler32::adler32(contents).unwrap(),
        );
        entry.set_digest(Some(sync_ops::content_digest(contents)));
        entry
    }

    #[test]
    fn migration_detects_hidden_adler_collision_as_synthetic_conflict() {
        let local = digested_entry("same", &[10, 10, 10, 10]);
        let remote = digested_entry("same", &[11, 9, 9, 11]);
        assert_eq!(local.checksum(), remote.checksum());
        assert!(!local.same_contents(&remote));

        let actions =
            build_migration_actions(&Vec::new(), &Vec::new(), &vec![local], &vec![remote]);

        assert!(matches!(actions.as_slice(), [Action::Conflict(_, _)]));
    }

    #[test]
    fn migration_delete_modify_conflict_uses_resolvable_change_shapes() {
        let old = digested_entry("file", b"old");
        let remote = digested_entry("file", b"new");
        let local_changes = vec![Change::Removed(old.clone())];
        let remote_changes = vec![Change::Modified(old, remote.clone())];

        let actions =
            build_migration_actions(&local_changes, &remote_changes, &Vec::new(), &vec![remote]);

        assert!(matches!(
            actions.as_slice(),
            [Action::Conflict(Change::Removed(_), Change::Modified(_, _))]
        ));
    }

    #[test]
    fn migration_preserves_one_side_change_direction_using_current_entries() {
        let old = digested_entry("file", b"old");
        let local = digested_entry("file", b"new");
        let remote = old.clone();
        let local_changes = vec![Change::Modified(old, local.clone())];

        let actions = build_migration_actions(
            &local_changes,
            &Vec::new(),
            &vec![local.clone()],
            &vec![remote],
        );

        match actions.as_slice() {
            [Action::Remote(Change::Modified(_, new))] => assert_eq!(new.digest(), local.digest()),
            other => panic!("unexpected migration actions: {:?}", other),
        }
    }

    #[test]
    fn migration_never_replaces_contents_the_changed_side_did_not_know() {
        let old = digested_entry("file", b"old");
        let new = digested_entry("file", b"new");
        let other = digested_entry("file", b"was");
        let mut other_mode = old.clone();
        other_mode.set_mode(0o100600);
        for (change, current) in [
            (
                Change::Modified(old.clone(), new.clone()),
                vec![new.clone()],
            ),
            (Change::Removed(old.clone()), Vec::new()),
            (Change::Added(new.clone()), vec![new.clone()]),
        ] {
            let changes = vec![change];
            let unchanged = Vec::new();
            for (target, safe) in [
                (&old, !matches!(changes[0], Change::Added(_))),
                (&other, false),
                (&other_mode, false),
            ] {
                let target = vec![target.clone()];
                let remote = build_migration_actions(&changes, &unchanged, &current, &target);
                let local = build_migration_actions(&unchanged, &changes, &target, &current);
                assert_eq!(matches!(remote[..], [Action::Remote(_)]), safe);
                assert_eq!(matches!(local[..], [Action::Local(_)]), safe);
                for actions in [remote, local] {
                    assert_eq!(matches!(actions[..], [Action::Conflict(_, _)]), !safe);
                }
            }
        }

        // Both sides already agree, whatever their baselines say.
        let changes = vec![Change::Modified(other, new.clone())];
        let current = vec![new];
        let actions = build_migration_actions(&changes, &Vec::new(), &current, &current);
        assert!(matches!(actions[..], [Action::Identical(_, _)]));
    }

    #[test]
    fn unresolved_descendant_conflict_suppresses_directory_removal() {
        let directory = scan::DirEntryWithMeta::test_dir(PathBuf::from("tree"));
        let old_conflict = digested_entry("tree/conflict.txt", b"old");
        let new_conflict = digested_entry("tree/conflict.txt", b"remote");
        let old_independent = digested_entry("independent.txt", b"old");
        let new_independent = digested_entry("independent.txt", b"local");
        let actions = vec![
            Action::Remote(Change::Modified(old_independent, new_independent)),
            Action::Remote(Change::Removed(directory)),
            Action::Conflict(
                Change::Removed(old_conflict.clone()),
                Change::Modified(old_conflict, new_conflict),
            ),
        ];

        let (active, skipped, skipped_dep) =
            filter_unapplied_dependencies(actions, &HashSet::new());

        assert_eq!(active.len(), 1);
        assert_eq!(active[0].path(), Path::new("independent.txt"));
        assert_eq!(skipped, vec![PathBuf::from("tree")]);
        assert!(skipped_dep.is_empty());
    }

    #[test]
    fn unresolved_directory_conflict_suppresses_descendant_actions() {
        let old_directory = scan::DirEntryWithMeta::test_dir(PathBuf::from("tree"));
        let mut changed_directory = old_directory.clone();
        changed_directory.set_mode(0o700);
        let descendant = digested_entry("tree/child.txt", b"old");
        let actions = vec![
            Action::Conflict(
                Change::Removed(old_directory.clone()),
                Change::Modified(old_directory, changed_directory),
            ),
            Action::Remote(Change::Removed(descendant)),
        ];

        let (active, skipped, skipped_dep) =
            filter_unapplied_dependencies(actions, &HashSet::new());

        assert!(active.is_empty());
        assert_eq!(skipped, vec![PathBuf::from("tree/child.txt")]);
        assert!(skipped_dep.is_empty());
    }

    #[test]
    fn user_skipped_entries_suppress_structurally_dependent_actions() {
        let added_dir = scan::DirEntryWithMeta::test_dir(PathBuf::from("newdir"));
        let added_child = digested_entry("newdir/child.txt", b"new");
        let removed_dir = scan::DirEntryWithMeta::test_dir(PathBuf::from("olddir"));
        let removed_child = digested_entry("olddir/keep.txt", b"keep");
        let independent = digested_entry("ok.txt", b"ok");
        let actions = vec![
            Action::Remote(Change::Added(added_dir)),
            Action::Remote(Change::Added(added_child)),
            Action::Remote(Change::Removed(removed_dir)),
            Action::Remote(Change::Removed(removed_child)),
            Action::Remote(Change::Added(independent)),
        ];
        let skipped_paths: HashSet<PathBuf> =
            vec![PathBuf::from("newdir"), PathBuf::from("olddir/keep.txt")]
                .into_iter()
                .collect();

        let (active, conflict_dep, skipped_dep) =
            filter_unapplied_dependencies(actions, &skipped_paths);

        assert_eq!(active.len(), 1);
        assert_eq!(active[0].path(), Path::new("ok.txt"));
        assert!(conflict_dep.is_empty());
        assert_eq!(
            skipped_dep,
            vec![PathBuf::from("newdir/child.txt"), PathBuf::from("olddir")]
        );
    }

    #[test]
    fn skipped_conflict_propagates_transitively_through_suppressed_parent_to_sibling_adds() {
        let dir = scan::DirEntryWithMeta::test_dir(PathBuf::from("tree"));
        let replacement_file = digested_entry("tree", b"file-now");
        let old_file = digested_entry("tree/old", b"old");
        let edited_file = digested_entry("tree/old", b"remote-edit");
        let new_sibling = digested_entry("tree/new", b"new-sibling");
        let independent = digested_entry("independent.txt", b"ok");

        for parent_action in [
            Action::Remote(Change::Modified(dir.clone(), replacement_file)),
            Action::Remote(Change::Removed(dir)),
        ] {
            let actions = vec![
                Action::Remote(Change::Added(independent.clone())),
                parent_action,
                Action::Local(Change::Added(new_sibling.clone())),
                Action::Conflict(
                    Change::Removed(old_file.clone()),
                    Change::Modified(old_file.clone(), edited_file.clone()),
                ),
            ];
            let skipped_paths: HashSet<PathBuf> =
                vec![PathBuf::from("tree/old")].into_iter().collect();

            let (active, conflict_dep, skipped_dep) =
                filter_unapplied_dependencies(actions, &skipped_paths);

            assert_eq!(active.len(), 1);
            assert_eq!(active[0].path(), Path::new("independent.txt"));
            assert!(conflict_dep.is_empty());
            assert_eq!(
                skipped_dep,
                vec![PathBuf::from("tree"), PathBuf::from("tree/new")]
            );
        }
    }

    #[test]
    fn outbound_locations_are_normalized_and_only_name_changes() {
        use crate::scan::location::Location;

        let locations = outbound_scan_locations(&vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::new()),
            Location::Include(PathBuf::from("dir/./nested")),
            Location::Exclude(PathBuf::from("dir/nested")),
        ]);

        assert_eq!(locations.len(), 2);
        assert!(locations[0].is_include());
        assert!(locations[0].path().as_os_str().is_empty());
        assert!(locations[1].is_exclude());
        assert_eq!(locations[1].path(), Path::new("dir/nested"));
    }

    #[test]
    fn stream_progress_messages_show_phase_direction_wave_and_safe_path() {
        let mode = WaveProgress {
            wave_number: 2,
            wave_count: 4,
        };
        let progress = stream_progress_bar(1024, mode).unwrap();
        assert_eq!(progress.message(), "preparing changes (wave 2/4)");
        assert_eq!(
            stream_activity_message(mode, StreamActivity::ReceivingRemote),
            "preparing wave 2/4, receiving remote changes"
        );
        assert_eq!(
            stream_activity_message(mode, StreamActivity::ReadingLocal),
            "preparing wave 2/4, reading local changes"
        );

        let actions = vec![Action::Local(Change::Added(
            scan::DirEntryWithMeta::test_file_with_size(PathBuf::from("bad\nname"), 1024, 0),
        ))];
        let frames = vec![sync_ops::DetailFrame {
            action_index: 0,
            payload: sync_ops::DetailPayload::FileBegin,
        }];
        update_stream_progress_message(
            &progress,
            mode,
            StreamDirection::RemoteToLocal,
            &actions,
            &frames,
        );
        assert!(!progress.message().contains('\n'));

        let mut position = 0;
        advance_stream_progress(&progress, &mut position, 1024, 512);
        assert_eq!(
            stream_finishing_message(mode),
            "sealing staged files (wave 2/4)"
        );

        assert_eq!(
            stream_action_message(
                SINGLE_WAVE,
                StreamDirection::LocalToRemote,
                &PathBuf::from("file.txt"),
            ),
            "preparing, local -> remote: file.txt"
        );
        assert_eq!(
            stream_finishing_message(SINGLE_WAVE),
            "sealing staged files"
        );
    }

    #[test]
    fn stream_progress_uses_dominant_action_in_multi_action_batch() {
        let actions = vec![
            Action::Local(Change::Added(scan::DirEntryWithMeta::test_file_with_size(
                PathBuf::from("first.txt"),
                1,
                0,
            ))),
            Action::Remote(Change::Added(scan::DirEntryWithMeta::test_file_with_size(
                PathBuf::from("dominant.bin"),
                64,
                0,
            ))),
        ];
        let frames = vec![
            sync_ops::DetailFrame {
                action_index: 0,
                payload: sync_ops::DetailPayload::FileEnd,
            },
            sync_ops::DetailFrame {
                action_index: 1,
                payload: sync_ops::DetailPayload::FileBegin,
            },
            sync_ops::DetailFrame {
                action_index: 1,
                payload: sync_ops::DetailPayload::FileBytes(vec![0; 64]),
            },
        ];

        assert_eq!(representative_stream_action_index(&frames), Some(1));
        assert_eq!(reverse(&actions)[1].path(), actions[1].path());

        let progress = stream_progress_bar(65, SINGLE_WAVE).unwrap();
        update_stream_progress_message(
            &progress,
            SINGLE_WAVE,
            StreamDirection::LocalToRemote,
            &actions,
            &frames,
        );
        assert_eq!(
            progress.message(),
            "preparing, local -> remote: dominant.bin"
        );
    }

    #[test]
    fn staged_lifecycle_messages_include_wave_only_when_needed() {
        assert_eq!(
            staged_lifecycle_message("validating staged files", 1, 1),
            "validating staged files"
        );
        assert_eq!(
            staged_lifecycle_message("saving snapshots", 2, 3),
            "saving snapshots (wave 2/3)"
        );
    }

    #[test]
    fn normalize_path_leaves_relative_paths_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(&base).unwrap();
        let normalized = normalize_path(&base, &PathBuf::from("sub/path")).unwrap();

        assert_eq!(normalized, PathBuf::from("sub/path"));
    }

    #[test]
    fn normalize_scope_sorts_deduplicates_and_collapses_excludes() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(base.join("tree")).unwrap();

        let scope = normalize_scope(
            &base,
            Some(PathBuf::from("tree")),
            &[
                PathBuf::from("tree/cache/deep"),
                PathBuf::from("outside"),
                PathBuf::from("tree/cache"),
                PathBuf::from("tree/cache"),
            ],
        )
        .unwrap();

        assert_eq!(scope.restrict, PathBuf::from("tree"));
        assert_eq!(
            scope.excludes,
            vec![PathBuf::from("outside"), PathBuf::from("tree/cache")]
        );
    }

    #[test]
    fn normalize_scope_accepts_missing_in_base_suffix_and_rejects_outside_base() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();

        let scope = normalize_scope(
            &base,
            None,
            &[base.join("missing/deep"), PathBuf::from("ordinary/missing")],
        )
        .unwrap();
        assert_eq!(
            scope.excludes,
            vec![
                PathBuf::from("missing/deep"),
                PathBuf::from("ordinary/missing")
            ]
        );
        assert!(normalize_scope(&base, None, &[dir.path().join("outside")]).is_err());
    }

    #[test]
    fn normalize_scope_preserves_excluded_symlink_leaf() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let outside = dir.path().join("outside");
        std::fs::create_dir(&base).unwrap();
        std::fs::create_dir(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("link")).unwrap();

        let scope = normalize_scope(&base, None, &[PathBuf::from("link")]).unwrap();

        assert_eq!(scope.excludes, vec![PathBuf::from("link")]);
    }

    #[test]
    fn remote_recovery_requires_plain_profile_name() {
        assert_eq!(
            remote_recovery_profile_name(Path::new("cole")).unwrap(),
            "cole"
        );
        assert!(remote_recovery_profile_name(Path::new("./cole")).is_err());
        assert!(remote_recovery_profile_name(Path::new("/tmp/cole.snp")).is_err());
        assert!(remote_recovery_profile_name(Path::new("work\\old")).is_err());
        assert!(remote_recovery_profile_name(Path::new(".")).is_err());
    }

    #[test]
    fn normalize_path_makes_absolute_paths_relative_to_base() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(&base).unwrap();
        let normalized = normalize_path(&base, &base.join("sub/path")).unwrap();

        assert_eq!(normalized, PathBuf::from("sub/path"));
    }

    #[test]
    fn normalize_path_rejects_absolute_paths_outside_base() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(&base).unwrap();
        assert!(normalize_path(&base, &dir.path().join("other/path"),).is_err());
        assert!(normalize_path(&base, &base.join("../other/path"),).is_err());
    }

    #[test]
    fn normalize_path_allows_resolved_in_base_parent_components() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir_all(&base).unwrap();
        assert_eq!(
            normalize_path(&base, &base.join("sub/../path")).unwrap(),
            PathBuf::from("path")
        );
        assert_eq!(
            normalize_path(&base, &PathBuf::from("sub/../path"),).unwrap(),
            PathBuf::from("path")
        );
    }

    #[test]
    fn normalize_path_rejects_symlink_resolved_parent_escape() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(outside.join("child")).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("link")).unwrap();

        assert!(normalize_path(&base, &PathBuf::from("link/child/../secret")).is_err());
    }

    #[test]
    fn normalize_path_resolves_symlink_before_parent_components() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let outside_child = dir.path().join("outside/child");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&outside_child).unwrap();
        std::os::unix::fs::symlink(&outside_child, base.join("link")).unwrap();

        assert!(normalize_path(&base, &PathBuf::from("link/../secret")).is_err());
    }

    #[test]
    fn normalize_path_resolves_symlink_before_missing_parent_components() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::os::unix::fs::symlink(&outside, base.join("link")).unwrap();

        assert!(normalize_path(&base, &PathBuf::from("link/missing/../secret")).is_err());
    }

    #[test]
    fn normalize_path_allows_cwd_relative_parent_within_base() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let subdir = base.join("subdir");
        std::fs::create_dir_all(&subdir).unwrap();

        let normalized = normalize_path_from_cwd(&base, &PathBuf::from(".."), &subdir).unwrap();

        assert_eq!(normalized, PathBuf::new());
    }

    #[test]
    fn normalize_path_checks_resolved_cwd_relative_parent_components() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let subdir = base.join("subdir");
        std::fs::create_dir_all(&subdir).unwrap();

        assert_eq!(
            normalize_path_from_cwd(&base, &PathBuf::from("./nested/../secret"), &subdir).unwrap(),
            PathBuf::from("subdir/secret")
        );
        assert_eq!(
            normalize_path_from_cwd(&base, &PathBuf::from("../secret"), &subdir).unwrap(),
            PathBuf::from("secret")
        );
        assert!(normalize_path_from_cwd(&base, &PathBuf::from("../../secret"), &subdir).is_err());
    }

    #[test]
    fn local_id_is_stable_and_profile_specific() {
        assert_eq!(
            stable_local_id("machine", "work"),
            stable_local_id("machine", "work")
        );
        assert_ne!(
            stable_local_id("machine", "work"),
            stable_local_id("machine", "personal")
        );
        assert_ne!(
            stable_local_id("machine", "work"),
            stable_local_id("other", "work")
        );
        assert_eq!(stable_local_id("machine", "work").len(), 32);
    }

    #[test]
    fn profile_file_remote_state_dir_rejects_ssh_remotes() {
        let config = profile::ProfileConfig {
            display_name: "profile".to_string(),
            identity: "profile".to_string(),
            profile: profile::Profile {
                local: "/local".to_string(),
                remote: "ssh host /remote".to_string(),
                locations: Vec::new(),
                ignore: Vec::new(),
                prune: Vec::new(),
                mountpoints: Vec::new(),
                staging_reserve: None,
            },
            local_state: PathBuf::from("profile.snp"),
            remote_state_dir: PathBuf::from("profile.remotes"),
            server_log: PathBuf::from("profile.remote.log"),
        };

        let error = remote_state_dir_for_source(
            &ProfileSource::File(PathBuf::from("profile.prf")),
            Some("host"),
            &config,
        )
        .unwrap_err()
        .to_string();

        assert!(error.contains("--profile-file"));
        assert!(error.contains("SSH"));
    }

    #[test]
    fn small_file_byte_frames_stay_in_detail_batches() {
        assert!(!should_apply_file_bytes_as_chunk(
            FILE_BYTE_CHUNK_RPC_THRESHOLD - 1
        ));
    }

    #[test]
    fn large_file_byte_frames_use_dedicated_rpc() {
        assert!(should_apply_file_bytes_as_chunk(
            FILE_BYTE_CHUNK_RPC_THRESHOLD
        ));
    }

    #[test]
    fn medium_file_byte_frame_sizes_route_around_threshold() {
        let cases = [
            (1 * 1024, false),
            (16 * 1024, false),
            (63 * 1024, false),
            (64 * 1024, false),
            (128 * 1024, false),
            (1024 * 1024, false),
            (8 * 1024 * 1024, true),
        ];

        for (len, expected_chunk) in cases {
            assert_eq!(should_apply_file_bytes_as_chunk(len), expected_chunk);
        }
    }

    #[test]
    fn route_file_byte_frames_batches_small_frames_and_splits_large_chunks() {
        let batches = route_file_byte_frames(vec![
            sync_ops::DetailFrame {
                action_index: 7,
                payload: sync_ops::DetailPayload::FileBegin,
            },
            sync_ops::DetailFrame {
                action_index: 7,
                payload: sync_ops::DetailPayload::FileBytes(vec![1; 1024]),
            },
            sync_ops::DetailFrame {
                action_index: 7,
                payload: sync_ops::DetailPayload::FileBytes(vec![2; FILE_BYTE_CHUNK_RPC_THRESHOLD]),
            },
            sync_ops::DetailFrame {
                action_index: 7,
                payload: sync_ops::DetailPayload::FileEnd,
            },
        ]);

        assert_eq!(batches.len(), 3);
        match &batches[0] {
            ApplyDetailBatch::Frames(frames) => {
                assert_eq!(frames.len(), 2);
                assert!(matches!(
                    frames[0].payload,
                    sync_ops::DetailPayload::FileBegin
                ));
                assert!(matches!(
                    frames[1].payload,
                    sync_ops::DetailPayload::FileBytes(_)
                ));
            }
            ApplyDetailBatch::FileByteChunk(_) => panic!("expected buffered detail frames"),
        }
        match &batches[1] {
            ApplyDetailBatch::FileByteChunk(chunk) => {
                assert_eq!(chunk.action_index, 7);
                assert_eq!(chunk.len(), FILE_BYTE_CHUNK_RPC_THRESHOLD);
            }
            ApplyDetailBatch::Frames(_) => panic!("expected dedicated file byte chunk"),
        }
        match &batches[2] {
            ApplyDetailBatch::Frames(frames) => {
                assert_eq!(frames.len(), 1);
                assert!(matches!(
                    frames[0].payload,
                    sync_ops::DetailPayload::FileEnd
                ));
            }
            ApplyDetailBatch::FileByteChunk(_) => panic!("expected trailing detail frames"),
        }
    }

    #[test]
    fn wave_revalidation_allows_only_cow_logical_overage_and_still_requires_inode() {
        let budget = sync_ops::StagingBudget {
            reserve_bytes: 10,
            usable_bytes: 90,
            budget_bytes: 90,
            block_size: 90,
            cow_clone_supported: true,
        };

        validate_wave_side_capacity("local", 100, 1, true, true, budget, 1, 0, 1).unwrap();
        // Even a clone needs a block, but a wave without contents does not.
        let full = sync_ops::StagingBudget {
            block_size: 91,
            ..budget
        };
        assert!(validate_wave_side_capacity("local", 100, 1, true, true, full, 1, 0, 1).is_err());
        validate_wave_side_capacity("local", 0, 0, false, false, full, 1, 0, 1).unwrap();
        assert!(
            validate_wave_side_capacity("local", 100, 1, true, false, budget, 1, 0, 1)
                .unwrap_err()
                .to_string()
                .contains("logical output bytes")
        );
        assert!(
            validate_wave_side_capacity("local", 100, 2, true, true, budget, 1, 0, 1)
                .unwrap_err()
                .to_string()
                .contains("inodes")
        );
        assert!(
            validate_wave_side_capacity("local", 100, 1, true, true, budget, 0, 0, 1)
                .unwrap_err()
                .to_string()
                .contains("inodes")
        );
    }

    #[test]
    fn staged_prepare_barrier_checks_both_action_counts() {
        let local = sync_ops::PreparedApplyReport {
            action_count: 2,
            prepared_file_count: 1,
            prepared_file_bytes: 10,
        };
        let remote = sync_ops::PreparedApplyReport {
            action_count: 3,
            prepared_file_count: 0,
            prepared_file_bytes: 0,
        };

        validate_staged_prepare_barrier(&local, 2, &remote, 3).unwrap();
        assert!(validate_staged_prepare_barrier(&local, 1, &remote, 3).is_err());
        assert!(validate_staged_prepare_barrier(&local, 2, &remote, 2).is_err());
    }

    #[test]
    fn only_unprunable_removal_blockers_block_a_sync() {
        for prunable in [false, true] {
            let report = sync_ops::ApplyPreflightReport {
                blockers: vec![sync_ops::RemovalBlocker {
                    parent: PathBuf::from("removed"),
                    child: PathBuf::from("removed/__pycache__"),
                    kind: sync_ops::RemovalBlockerType::Ignored,
                    pattern: Some("__pycache__".to_string()),
                    prunable,
                }],
            };
            assert_eq!(report.has_unprunable_blockers(), !prunable);
        }
        let error = preflight_blocker_error("local").to_string();
        assert!(error.contains("directory removal blockers"), "{}", error);
        assert!(error.contains("--prune-ignored"), "{}", error);
    }

    #[test]
    fn staged_marker_profile_aggregates_sub_millisecond_waves() {
        let mut performance = PerformanceProfile::default();
        let profile = sync_ops::StagedMarkerLifecycleProfile {
            preparing_to_prepared_us: 600,
            ..sync_ops::StagedMarkerLifecycleProfile::default()
        };

        record_staged_marker_profile(&mut performance, "staged_local_marker", profile);
        record_staged_marker_profile(&mut performance, "staged_local_marker", profile);

        let phase = performance
            .phases
            .iter()
            .find(|phase| phase.name == "staged_local_marker_preparing_to_prepared")
            .unwrap();
        assert_eq!(phase.ms, 1);
    }

    #[test]
    fn ssh_permission_diagnostic_mentions_chmod_hint() {
        let advice = ssh_permission_advice(
            "Bad owner or permissions on /home/user/.ssh/config",
            "ignored",
        )
        .unwrap();

        let summary = advice.summary.as_deref().unwrap_or("");
        assert!(summary.contains("mode 700"), "{}", summary);
        assert!(summary.contains("mode 600"), "{}", summary);
        assert!(advice.commands.is_empty());
    }

    #[test]
    fn remote_recovery_error_suppresses_server_local_commands_even_for_unquotable_profile() {
        let server_report = sync_error::wrap_with_advice(
            eyre!("the journal is damaged"),
            "Duet cannot recover from an interrupted sync by itself. Nothing was changed.",
            sync_error::Advice::next(
                "inspect or clear the recovery state with:",
                [
                    "duet recover /server/only/state.snp".to_string(),
                    "duet recover --clear /server/only/state.snp".to_string(),
                ],
            ),
        );
        let wire = sync_error::StructuredSyncError::from_report(
            "remote",
            "open state",
            None,
            server_report,
        )
        .to_string();
        let rpc_err =
            crate::transport::RpcError::new(crate::transport::RpcErrorKind::Operation, wire);
        let report = remote_rpc_error("Couldn't open remote state", rpc_err);
        let wrapped = wrap_recovery_error(
            report,
            "Couldn't open remote state",
            &ProfileSource::Named("bad\x07name".to_string()),
            None,
            true,
        );
        let rendered = sync_error::format_cli_error(&wrapped, false);
        assert!(!rendered.contains("/server/only/state.snp"), "{}", rendered);
        assert!(
            rendered.contains(
                "Next: inspect or clear the recovery state with duet recover for this profile."
            ),
            "{}",
            rendered
        );
    }
}
