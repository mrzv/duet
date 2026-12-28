use std::collections::VecDeque;
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use bincode::serde::{decode_from_slice, encode_into_std_write};
use color_eyre::eyre::{eyre, Result, WrapErr};
use futures::future::BoxFuture;
use futures::stream::{FuturesUnordered, StreamExt};
use futures::FutureExt;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;

use crate::actions::{Action, Actions};
use crate::baseline::{self, BaselineDigest, BaselineUse};
use crate::limits;
use crate::profile;
use crate::progress;
use crate::root::SyncRoot;
use crate::scan::location::Locations;
use crate::scan::{self, Change, DirEntryWithMeta, EntryV2, LegacyEntry};
use crate::session::EntryCounts;
use crate::sync;

pub type Entries = Vec<DirEntryWithMeta>;
pub type Changes = Vec<Change>;

const SNAPSHOT_MAGIC: &[u8; 8] = b"DUETSNP\0";
const SNAPSHOT_VERSION_V2: u8 = 2;
const SNAPSHOT_VERSION_V3: u8 = 3;
/// More than any header takes: paths are limited to a few KiB.
const MAX_PREAMBLE_BYTES: u64 = 64 * 1024;
const HASH_BUFFER_SIZE: usize = 1024 * 1024;
const MAX_HASH_BUFFER_SIZE: usize = 4 * 1024 * 1024;
const MAX_HASH_WORKERS: usize = 64;
const HASH_WORKERS_ENV: &str = "DUET_HASH_WORKERS";
const HASH_BUFFER_BYTES_ENV: &str = "DUET_HASH_BUFFER_BYTES";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotFormat {
    LegacyV1,
    /// Written by Duet 0.9.x; still readable, but no longer written.
    V2,
    V3,
}

/// Precedes the entries of a V3 snapshot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotHeader {
    /// Random id shared by the snapshots of both replicas. Empty, with generation 0,
    /// until the first sync that saves both.
    pub pair_id: String,
    /// Counts committed saves, starting at 1. Snapshots of the same pair describe a
    /// common baseline only if their generations match.
    pub generation: u64,
    /// The sync root the entries describe, with symlinks resolved.
    pub canonical_root: Option<PathBuf>,
    /// When the scan behind this snapshot started, in Unix seconds. Files touched
    /// later were not verified by it.
    pub saved_at: i64,
    /// The sync that was interrupted before it could save this snapshot.
    pub pending_checkpoint: Option<String>,
    /// Whether the entries may no longer describe what either side has.
    pub reconcile_required: bool,
}

impl SnapshotHeader {
    /// Whether both sides have to be compared before relying on the entries again.
    pub fn needs_reconciliation(&self) -> bool {
        self.reconcile_required || self.pending_checkpoint.is_some()
    }

    fn validate(&self) -> Result<()> {
        if self.generation == 0 && self.pair_id.is_empty()
            || self.generation > 0 && is_pair_id(&self.pair_id)
        {
            Ok(())
        } else {
            Err(eyre!("invalid snapshot pair id or generation"))
        }
    }
}

pub(crate) fn is_pair_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(Debug, Clone)]
pub struct LoadedEntries {
    pub entries: Entries,
    pub format: SnapshotFormat,
    pub header: Option<SnapshotHeader>,
    /// Files touched at or after this second may differ from their entries. Only
    /// known for snapshots read from a file.
    pub saved_at: Option<i64>,
}

impl LoadedEntries {
    fn none() -> Self {
        Self {
            entries: Vec::new(),
            format: SnapshotFormat::V3,
            header: None,
            saved_at: None,
        }
    }
}

/// The part of a snapshot that can be read without decoding its entries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotSummary {
    /// `None` for V1 and V2 snapshots.
    pub header: Option<SnapshotHeader>,
}

/// What the server tells the client about its scan.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteScan {
    pub changes: Changes,
    /// Whether the scanned entries must replace the baseline before syncing.
    pub migration_needed: bool,
    /// What the snapshot tracked in the scope of the scan.
    pub tracked: EntryCounts,
    pub needs_save: bool,
    pub scope_baseline_digest: BaselineDigest,
    pub full_baseline_digest: Option<BaselineDigest>,
}

#[derive(Debug)]
pub struct ScanContext {
    pub all_old: Entries,
    pub changes: Changes,
    pub current: Entries,
    pub migration_needed: bool,
    pub scan_started: i64,
    /// What the snapshot tracked in the scope of the scan.
    pub tracked: EntryCounts,
    /// Whether saving `all_old` would spare later scans from hashing files again,
    /// even if nothing is synchronized.
    pub needs_save: bool,
    /// What the snapshot recorded in the scope of the scan. Unless it is the same on both
    /// sides, a difference from the snapshot does not tell which side changed.
    pub scope_baseline_digest: BaselineDigest,
    /// The same for everything that the profile includes, if requested.
    pub full_baseline_digest: Option<BaselineDigest>,
}

pub fn decode_entries(contents: &[u8]) -> Result<LoadedEntries> {
    let config = bincode::config::legacy();
    let (format, header, offset) = decode_preamble(contents)?;
    let payload = &contents[offset..];
    let (entries, consumed) = match format {
        SnapshotFormat::LegacyV1 => {
            let (entries, consumed): (Vec<LegacyEntry>, usize) =
                decode_from_slice(payload, config)?;
            (entries.into_iter().map(Into::into).collect(), consumed)
        }
        SnapshotFormat::V2 => {
            let (entries, consumed): (Vec<EntryV2>, usize) = decode_from_slice(payload, config)?;
            (entries.into_iter().map(Into::into).collect(), consumed)
        }
        SnapshotFormat::V3 => decode_from_slice::<Entries, _>(payload, config)?,
    };
    if consumed != payload.len() {
        return Err(eyre!("trailing bytes in {format:?} snapshot"));
    }
    Ok(LoadedEntries {
        entries,
        format,
        header,
        saved_at: None,
    })
}

/// Decode everything before the entries, and return where they start.
fn decode_preamble(contents: &[u8]) -> Result<(SnapshotFormat, Option<SnapshotHeader>, usize)> {
    if !contents.starts_with(SNAPSHOT_MAGIC) {
        return Ok((SnapshotFormat::LegacyV1, None, 0));
    }
    let offset = SNAPSHOT_MAGIC.len() + 1;
    match contents.get(SNAPSHOT_MAGIC.len()) {
        None => Err(eyre!("truncated snapshot header")),
        Some(&SNAPSHOT_VERSION_V2) => Ok((SnapshotFormat::V2, None, offset)),
        Some(&SNAPSHOT_VERSION_V3) => {
            let (header, consumed): (SnapshotHeader, usize) =
                decode_from_slice(&contents[offset..], bincode::config::legacy())?;
            header.validate()?;
            Ok((SnapshotFormat::V3, Some(header), offset + consumed))
        }
        Some(version) => Err(eyre!("unsupported snapshot version {version}")),
    }
}

/// Read what a snapshot says about itself. Returns `None` if there is none.
pub fn load_summary(statefile: &Path) -> Result<Option<SnapshotSummary>> {
    let read = || -> std::io::Result<Option<Vec<u8>>> {
        let file = match std::fs::File::open(statefile) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        let mut contents = Vec::new();
        file.take(MAX_PREAMBLE_BYTES).read_to_end(&mut contents)?;
        Ok(Some(contents))
    };
    let decode = |contents: Vec<u8>| -> Result<SnapshotSummary> {
        let (_, header, _) = decode_preamble(&contents)?;
        Ok(SnapshotSummary { header })
    };
    read()
        .wrap_err_with(|| format!("unable to read state file {}", statefile.display()))?
        .map(decode)
        .transpose()
        .wrap_err_with(|| format!("unable to decode state file {}", statefile.display()))
}

pub fn load_entries_with_format(statefile: &Path) -> Result<LoadedEntries> {
    if !statefile
        .try_exists()
        .wrap_err_with(|| format!("unable to check state file {}", statefile.display()))?
    {
        return Ok(LoadedEntries::none());
    }
    log::debug!("Loading: {}", statefile.display());
    let read = || -> std::io::Result<(Vec<u8>, i64)> {
        let mut file = std::fs::File::open(statefile)?;
        let saved_at = file.metadata()?.mtime();
        let mut contents = Vec::new();
        file.read_to_end(&mut contents)?;
        Ok((contents, saved_at))
    };
    let (contents, saved_at) =
        read().wrap_err_with(|| format!("unable to read state file {}", statefile.display()))?;
    let mut loaded = decode_entries(&contents)
        .wrap_err_with(|| format!("unable to decode state file {}", statefile.display()))?;
    validate_snapshot(&loaded.entries)?;
    // The file's own mtime guards against this host's clock running ahead of the
    // clock that stamps files, such as a file server's.
    loaded.saved_at = Some(match &loaded.header {
        Some(header) => header.saved_at.min(saved_at),
        None => saved_at,
    });
    Ok(loaded)
}

/// Entries are looked up by their paths, and both sides compare digests of all of them, so
/// their order matters.
fn validate_snapshot(entries: &Entries) -> Result<()> {
    sync::validate_entries("state file", entries)?;
    sync::validate_manifest_order(entries).wrap_err("invalid state file")
}

fn write_entries(
    writer: &mut impl Write,
    entries: &Entries,
    header: &SnapshotHeader,
) -> Result<()> {
    let config = bincode::config::legacy();
    header.validate()?;
    writer.write_all(SNAPSHOT_MAGIC)?;
    writer.write_all(&[SNAPSHOT_VERSION_V3])?;
    encode_into_std_write(header, writer, config)?;
    encode_into_std_write(entries, writer, config)?;
    Ok(())
}

/// Atomically replace a snapshot.
pub fn save_snapshot(statefile: &Path, entries: &Entries, header: &SnapshotHeader) -> Result<()> {
    validate_snapshot(entries)?;
    if let Some(parent) = statefile.parent() {
        sync::create_dir_all_durable(parent)
            .wrap_err_with(|| format!("unable to create state directory {}", parent.display()))?;
    }
    use atomicwrites::{AllowOverwrite, AtomicFile};
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true).mode(0o600);
    AtomicFile::new(statefile, AllowOverwrite)
        .write_with_options(
            |file| {
                file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                let mut writer = BufWriter::new(file);
                write_entries(&mut writer, entries, header).map_err(std::io::Error::other)?;
                writer.flush()
            },
            options,
        )
        .wrap_err_with(|| {
            format!(
                "unable to atomically save state file {}",
                statefile.display()
            )
        })?;
    Ok(())
}

/// A header whose cutoff leaves the mtime of the snapshot file in charge.
#[cfg(test)]
pub(crate) fn test_header() -> SnapshotHeader {
    SnapshotHeader {
        pair_id: "0123456789abcdef0123456789abcdef".to_string(),
        generation: 1,
        canonical_root: None,
        saved_at: i64::MAX,
        pending_checkpoint: None,
        reconcile_required: false,
    }
}

#[cfg(test)]
pub(crate) fn save_entries(statefile: &Path, entries: &Entries) -> Result<()> {
    save_snapshot(statefile, entries, &test_header())
}

/// Encode a snapshot as releases before 0.9 did, without a header or digests.
#[cfg(test)]
pub(crate) fn encode_v1(entries: &[DirEntryWithMeta]) -> Vec<u8> {
    let entries: Vec<LegacyEntry> = entries.iter().map(Into::into).collect();
    bincode::serde::encode_to_vec(&entries, bincode::config::legacy()).unwrap()
}

async fn collect_scan<F>(scanner: F, mut rx: mpsc::Receiver<DirEntryWithMeta>) -> Result<Entries>
where
    F: std::future::Future<Output = Result<()>>,
{
    tokio::pin!(scanner);
    let pb = progress::spinner("scanning")?;
    let mut entries = Entries::new();

    loop {
        tokio::select! {
            result = &mut scanner => {
                if let Err(error) = result {
                    pb.finish_and_clear();
                    return Err(error).wrap_err("scanner failed");
                }
                while let Some(entry) = rx.recv().await {
                    pb.inc(1);
                    pb.set_message(format!("scanning {}", entry.path().display()));
                    entries.push(entry);
                }
                break;
            }
            entry = rx.recv() => match entry {
                Some(entry) => {
                    pb.inc(1);
                    pb.set_message(format!("scanning {}", entry.path().display()));
                    entries.push(entry);
                }
                None => {
                    if let Err(error) = scanner.await {
                        pb.finish_and_clear();
                        return Err(error).wrap_err("scanner failed");
                    }
                    break;
                }
            }
        }
    }

    pb.finish_and_clear();
    entries.sort();
    Ok(entries)
}

pub async fn scan_entries(
    root: &SyncRoot,
    path: &PathBuf,
    locations: &Locations,
    ignore: &profile::Ignore,
) -> Result<Entries> {
    scan_scope_entries(
        root,
        &scan::ScanScope::new(path.clone(), Vec::new()),
        locations,
        ignore,
    )
    .await
}

pub async fn scan_scope_entries(
    root: &SyncRoot,
    scope: &scan::ScanScope,
    locations: &Locations,
    ignore: &profile::Ignore,
) -> Result<Entries> {
    let (tx, rx) = mpsc::channel(32);
    collect_scan(scan::scan_scope(root, scope, locations, ignore, tx), rx).await
}

pub async fn hash_manifest(root: &SyncRoot, entries: &mut Entries) -> Result<()> {
    hash_manifest_with_limit(root, entries, hash_worker_limit()).await
}

struct BlockingCancellationState {
    all: AtomicBool,
    cutoff: AtomicUsize,
}

struct BlockingCancellation {
    state: Arc<BlockingCancellationState>,
    position: usize,
}

impl BlockingCancellation {
    fn is_cancelled(&self) -> bool {
        self.state.all.load(Ordering::Relaxed)
            || self.position > self.state.cutoff.load(Ordering::Relaxed)
    }
}

struct CancelOnDrop(Arc<BlockingCancellationState>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.all.store(true, Ordering::Relaxed);
    }
}

async fn run_blocking_with_limit<T, U, F>(items: Vec<T>, limit: usize, worker: F) -> Result<Vec<U>>
where
    T: Send + 'static,
    U: Send + 'static,
    F: Fn(T, &BlockingCancellation) -> Result<U> + Send + Sync + 'static,
{
    assert!(limit > 0, "concurrency limit must be nonzero");
    let item_count = items.len();
    let mut pending: VecDeque<_> = items.into_iter().enumerate().collect();
    let mut active: FuturesUnordered<
        BoxFuture<
            'static,
            (
                usize,
                std::result::Result<Result<U>, tokio::task::JoinError>,
            ),
        >,
    > = FuturesUnordered::new();
    let mut results: Vec<Option<U>> = std::iter::repeat_with(|| None).take(item_count).collect();
    let mut active_positions = std::collections::BTreeSet::new();
    let mut first_error = None;
    let worker = Arc::new(worker);
    let cancellation = Arc::new(BlockingCancellationState {
        all: AtomicBool::new(false),
        cutoff: AtomicUsize::new(usize::MAX),
    });
    let _cancel_on_drop = CancelOnDrop(cancellation.clone());

    while !pending.is_empty() || !active.is_empty() {
        while active.len() < limit {
            let Some((position, item)) = pending.pop_front() else {
                break;
            };
            let worker = worker.clone();
            let task_cancellation = BlockingCancellation {
                state: cancellation.clone(),
                position,
            };
            active_positions.insert(position);
            active.push(
                tokio::task::spawn_blocking(move || worker(item, &task_cancellation))
                    .map(move |joined| (position, joined))
                    .boxed(),
            );
        }

        let Some((position, joined)) = active.next().await else {
            break;
        };
        active_positions.remove(&position);
        match joined {
            Ok(Ok(result)) => results[position] = Some(result),
            Ok(Err(error)) => {
                cancellation.cutoff.fetch_min(position, Ordering::Relaxed);
                record_first_error(&mut first_error, position, error);
            }
            Err(error) => {
                cancellation.cutoff.fetch_min(position, Ordering::Relaxed);
                record_first_error(
                    &mut first_error,
                    position,
                    eyre!("hash worker failed: {error}"),
                );
            }
        }
        if let Some((error_position, _)) = &first_error {
            pending.retain(|(position, _)| position < error_position);
            if !active_positions
                .iter()
                .any(|position| position < error_position)
            {
                cancellation.all.store(true, Ordering::Relaxed);
                return Err(first_error.take().unwrap().1);
            }
        }
    }

    debug_assert!(first_error.is_none());
    Ok(results
        .into_iter()
        .map(|result| result.expect("successful hash worker did not return a result"))
        .collect())
}

fn record_first_error(
    first_error: &mut Option<(usize, color_eyre::Report)>,
    position: usize,
    error: color_eyre::Report,
) {
    if first_error
        .as_ref()
        .map(|(first, _)| position < *first)
        .unwrap_or(true)
    {
        *first_error = Some((position, error));
    }
}

fn hash_worker_limit() -> usize {
    let available = std::thread::available_parallelism()
        .map(usize::from)
        .unwrap_or(1);
    let workers =
        hash_worker_limit_from(std::env::var(HASH_WORKERS_ENV).ok().as_deref(), available);
    limits::workers(workers, limits::DESCRIPTORS_PER_PATH)
}

fn hash_worker_limit_from(configured: Option<&str>, available: usize) -> usize {
    let requested = match configured {
        Some(value) => match value.parse::<usize>() {
            Ok(value) if value > 0 => value,
            _ => {
                log::warn!("ignoring invalid {HASH_WORKERS_ENV}={value:?}; using {available}");
                available.max(1)
            }
        },
        None => available.max(1),
    };
    if requested > MAX_HASH_WORKERS {
        log::warn!("limiting content hash workers from {requested} to {MAX_HASH_WORKERS}");
    }
    requested.min(MAX_HASH_WORKERS)
}

fn hash_buffer_size() -> usize {
    let requested = positive_env_usize(HASH_BUFFER_BYTES_ENV, HASH_BUFFER_SIZE);
    if requested > MAX_HASH_BUFFER_SIZE {
        log::warn!("limiting content hash buffer from {requested} to {MAX_HASH_BUFFER_SIZE} bytes");
    }
    requested.min(MAX_HASH_BUFFER_SIZE)
}

fn positive_env_usize(name: &str, default: usize) -> usize {
    match std::env::var(name).ok().as_deref() {
        Some(value) => match value.parse::<usize>() {
            Ok(value) if value > 0 => value,
            _ => {
                log::warn!("ignoring invalid {name}={value:?}; using {default}");
                default
            }
        },
        None => default,
    }
}

async fn hash_work_with_limit(
    root: &SyncRoot,
    mut work: Vec<(usize, DirEntryWithMeta)>,
    limit: usize,
) -> Result<Vec<(usize, DirEntryWithMeta)>> {
    assert!(limit > 0, "checksum concurrency limit must be nonzero");
    work.sort_by(|(_, a), (_, b)| a.path().cmp(b.path()));
    let pb = progress::count_bar(work.len() as u64, "hashing content")?;
    let root = root.clone();
    let buffer_size = hash_buffer_size();
    let worker_pb = pb.clone();
    let result = run_blocking_with_limit(work, limit, move |(index, mut entry), cancelled| {
        entry.compute_content_hashes(&root, buffer_size, || cancelled.is_cancelled())?;
        worker_pb.inc(1);
        Ok((index, entry))
    })
    .await;
    pb.finish_and_clear();
    result
}

pub(crate) async fn hash_manifest_with_limit(
    root: &SyncRoot,
    entries: &mut Entries,
    limit: usize,
) -> Result<()> {
    let work = entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.is_file())
        .map(|(index, entry)| (index, entry.clone()))
        .collect();
    for (index, entry) in hash_work_with_limit(root, work, limit).await? {
        entries[index] = entry;
    }
    Ok(())
}

pub fn replace_scope(entries: &mut Entries, scope: &scan::ScanScope, current: &Entries) {
    entries.retain(|entry| !scope.selected(entry.path()));
    entries.extend(current.iter().cloned());
    entries.sort();
}

/// The changes that one side has yet to apply. Both sides already have the others.
pub fn pending_changes(actions: &Actions) -> Changes {
    actions
        .iter()
        .filter_map(|action| match action {
            Action::Local(change)
            | Action::Remote(change)
            | Action::ResolvedLocal(_, change)
            | Action::ResolvedRemote(_, change) => Some(change.clone()),
            Action::Conflict(_, _) | Action::Identical(_, _) => None,
        })
        .collect()
}

/// Replace a baseline that cannot prove contents equal with what the scan found. For
/// changes that are still pending, both sides record what these replace instead. If the
/// sync stops after saving only some of them, the next one then finds the rest. What is
/// not in the scope must stay as it is, so nothing changes if a pending change is not.
pub fn set_migration_baseline(
    entries: &mut Entries,
    scope: &scan::ScanScope,
    current: &Entries,
    pending: &Changes,
) -> Result<()> {
    if let Some(change) = pending.iter().find(|change| !scope.selected(change.path())) {
        return Err(eyre!(
            "{} is outside the scope of this sync",
            crate::actions::show_path(change.path())
        ));
    }
    replace_scope(entries, scope, current);
    let is_pending = |entry: &DirEntryWithMeta| {
        pending
            .binary_search_by(|change| change.path().cmp(entry.path()))
            .is_ok()
    };
    entries.retain(|entry| !is_pending(entry));
    entries.extend(pending.iter().filter_map(|change| match change {
        Change::Added(_) => None,
        Change::Removed(old) | Change::Modified(old, _) => {
            // The identity may come from the other side.
            let mut old = old.clone();
            old.forget_precise_identity();
            Some(old)
        }
    }));
    entries.sort();
    Ok(())
}

pub fn changed_bytes(changes: &Changes) -> u64 {
    changes
        .iter()
        .map(|change| match change {
            Change::Added(entry) | Change::Removed(entry) if entry.is_file() => entry.size(),
            Change::Modified(old, new)
                if new.is_file() && (!old.is_file() || !old.same_contents(new)) =>
            {
                new.size()
            }
            Change::Modified(old, new) if old.is_file() && !new.is_file() => old.size(),
            _ => 0,
        })
        .fold(0, u64::saturating_add)
}

fn find_entry(entries: &Entries, path: &Path) -> Option<usize> {
    entries
        .binary_search_by(|entry| entry.path().as_path().cmp(path))
        .ok()
}

/// Whether an unchanged identity fails to prove unchanged contents, because the
/// file could have been edited after the snapshot recorded it without a visible
/// timestamp change. This is Git's "racily clean" index entry problem.
fn is_racily_clean(
    old: &DirEntryWithMeta,
    current: &DirEntryWithMeta,
    saved_at: Option<i64>,
) -> bool {
    !old.has_precise_identity()
        || saved_at.map_or(true, |saved_at| current.touched_at_or_after(saved_at))
}

/// Current time in whole seconds, comparable with file timestamps.
pub(crate) fn unix_seconds() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

/// Stop trusting the identity of files touched since the scan started. A later edit
/// could leave the same timestamps, and the snapshot may be saved too late for its
/// own mtime to reveal that.
pub(crate) fn forget_unsettled_identities(entries: &mut Entries, scan_started: i64) {
    for entry in entries {
        if entry.is_file() && entry.touched_at_or_after(scan_started) {
            entry.forget_precise_identity();
        }
    }
}

/// Read everything that a scan found, whatever the snapshot says about it.
pub async fn verify_current(
    root: &SyncRoot,
    current: &mut Entries,
    scan_started: i64,
) -> Result<()> {
    hash_manifest(root, current).await?;
    forget_unsettled_identities(current, scan_started);
    Ok(())
}

/// Compare the files in the scope with the snapshot. A `full_digest` takes time for the
/// whole snapshot, even if the scope is small.
pub async fn old_and_changes(
    root: &SyncRoot,
    scope: &scan::ScanScope,
    locations: &Locations,
    ignore: &profile::Ignore,
    statefile: &PathBuf,
    baseline: BaselineUse,
    full_digest: bool,
) -> Result<ScanContext> {
    let scan_started = unix_seconds();
    old_and_changes_since(
        scan_started,
        root,
        scope,
        locations,
        ignore,
        statefile,
        baseline,
        full_digest,
    )
    .await
}

async fn old_and_changes_since(
    scan_started: i64,
    root: &SyncRoot,
    scope: &scan::ScanScope,
    locations: &Locations,
    ignore: &profile::Ignore,
    statefile: &PathBuf,
    baseline: BaselineUse,
    full_digest: bool,
) -> Result<ScanContext> {
    let restricted_current_scan = scan_scope_entries(root, scope, locations, ignore);
    let loaded = async {
        if baseline == BaselineUse::Ignore {
            Ok(LoadedEntries::none())
        } else {
            load_entries_with_format(statefile)
        }
    };
    let (loaded, current) = tokio::join!(loaded, restricted_current_scan);
    let LoadedEntries {
        entries: mut all_old,
        format,
        saved_at,
        ..
    } = loaded?;
    // Older releases could record Duet's own leftovers. Scans now skip them, so
    // keeping the baseline would report them as deleted.
    all_old.retain(|entry| !scan::is_internal_path(entry.path()));
    let mut current = current?;
    current.retain(|entry| scope.selected(entry.path()));
    let mut restricted_old: Vec<_> = all_old
        .iter()
        .filter(|e| scope.selected(e.path()))
        .collect();
    let mut changes: Changes =
        scan::changes(restricted_old.iter().copied(), current.iter()).collect();
    // The rules of the profile may have started to exclude what the snapshot lists. Such
    // entries only look removed, and must not be, neither here nor on the other side.
    // They are no longer synchronized, so forget them. If they stayed, they would also
    // count as tracked, and as already synchronized once they are included again. What
    // is only excluded from this sync is not in the scope, and stays.
    let filter = scan::ScanFilter::new(scope, locations, ignore)?;
    let is_excluded =
        |change: &Change| matches!(change, Change::Removed(_)) && !filter.reports(change.path());
    let excluded: Vec<_> = changes
        .iter()
        .filter(|change| is_excluded(change))
        .map(|change| change.path().clone())
        .collect();
    if !excluded.is_empty() {
        changes.retain(|change| !is_excluded(change));
        restricted_old.retain(|old| excluded.binary_search(old.path()).is_err());
    }
    let tracked = EntryCounts::of(restricted_old.iter().copied());
    let scope_baseline_digest = baseline::digest(restricted_old.iter().copied());
    let full_baseline_digest = if !full_digest {
        None
    } else if scope.is_unrestricted() {
        Some(scope_baseline_digest)
    } else {
        let filter = scan::ScanFilter::new(&scan::ScanScope::default(), locations, ignore)?;
        let included = all_old.iter().filter(|old| filter.reports(old.path()));
        Some(baseline::digest(included))
    };
    if format == SnapshotFormat::LegacyV1 {
        log::debug!("loaded headerless V1 snapshot");
    }
    let migration_needed = format == SnapshotFormat::LegacyV1
        || restricted_old
            .iter()
            .any(|old| old.is_file() && old.digest().is_none());
    // Indices into `current` whose contents have to be read, and the baselines of
    // those that only a content comparison can prove unchanged.
    let mut unhashed = Vec::new();
    let mut racily_clean = Vec::new();
    for (index, entry) in current.iter_mut().enumerate() {
        if changes
            .binary_search_by(|change| change.path().cmp(entry.path()))
            .is_ok()
        {
            unhashed.push(index);
        } else if let Ok(old) = restricted_old.binary_search_by(|old| old.path().cmp(entry.path()))
        {
            let old = restricted_old[old];
            entry.inherit_content_hashes(old);
            // A migration hashes everything and adopts the result as the baseline, so
            // it has to compare everything with the old one first.
            if entry.is_file() && (migration_needed || is_racily_clean(old, entry, saved_at)) {
                unhashed.push(index);
                racily_clean.push((index, old.clone()));
            }
        }
    }

    if migration_needed || baseline == BaselineUse::OutsideScope {
        hash_manifest(root, &mut current).await?;
    } else {
        let work = unhashed
            .into_iter()
            .filter(|index| current[*index].is_file())
            .map(|index| (index, current[index].clone()))
            .collect();
        for (index, entry) in hash_work_with_limit(root, work, hash_worker_limit()).await? {
            current[index] = entry;
        }
    }
    forget_unsettled_identities(&mut current, scan_started);

    changes.retain_mut(|change| {
        if let Change::Added(new) | Change::Modified(_, new) = change {
            let index = find_entry(&current, new.path()).expect("changed entry was scanned");
            *new = current[index].clone();
        }
        // Reverted chmods, new hard links, and similar only touch host-local state.
        // Reporting them would conflict with real changes on the other side.
        !matches!(change, Change::Modified(old, new) if old.same_synced_file(new))
    });
    for (index, old) in racily_clean {
        if !old.same_content_hashes(&current[index]) {
            changes.push(Change::Modified(old, current[index].clone()));
        }
    }
    changes.sort();

    let mut needs_save =
        !excluded.is_empty() || (saved_at.is_some() && format != SnapshotFormat::V3);
    if !excluded.is_empty() {
        all_old.retain(|old| excluded.binary_search(old.path()).is_err());
    }
    for old in all_old.iter_mut().filter(|old| old.is_file()) {
        let changed = changes
            .binary_search_by(|change| change.path().cmp(old.path()))
            .is_ok();
        let verified = find_entry(&current, old.path())
            .map(|index| &current[index])
            .filter(|entry| entry.is_file() && !changed);
        if let Some(entry) = verified {
            // Remember the identity just verified, so the next saved snapshot
            // matches the live file even if nothing was synchronized.
            needs_save |= entry.has_precise_identity()
                && (is_racily_clean(old, entry, saved_at) || !old.same_disk_identity(entry));
            *old = entry.clone();
        } else if saved_at.map_or(true, |saved_at| old.touched_at_or_after(saved_at)) {
            // Out of scope, or part of an unapplied change. A newer snapshot would
            // move the cutoff past this entry and hide an edit it cannot rule out.
            old.forget_precise_identity();
        }
    }
    if baseline == BaselineUse::OutsideScope {
        changes.clear();
    }

    Ok(ScanContext {
        all_old,
        changes,
        current,
        migration_needed,
        scan_started,
        tracked,
        needs_save,
        scope_baseline_digest,
        full_baseline_digest,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::ContentDigest;
    use std::collections::HashSet;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[tokio::test]
    async fn scan_collection_is_cancellation_safe_and_never_returns_partial_entries() {
        struct DropFlag(std::sync::Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }

        let dropped = std::sync::Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::channel(1);
        let dropped_by_scanner = dropped.clone();
        let scanner = async move {
            let _drop_flag = DropFlag(dropped_by_scanner);
            tx.send(DirEntryWithMeta::test_file(PathBuf::from("partial"), 0))
                .await
                .unwrap();
            futures::future::pending::<()>().await;
            Ok(())
        };
        assert!(tokio::time::timeout(
            std::time::Duration::from_millis(20),
            collect_scan(scanner, rx)
        )
        .await
        .is_err());
        assert!(dropped.load(Ordering::SeqCst));

        let (tx, rx) = mpsc::channel(1);
        let scanner = async move {
            tx.send(DirEntryWithMeta::test_file(PathBuf::from("partial"), 0))
                .await
                .unwrap();
            Err(eyre!("injected scan failure"))
        };
        assert!(collect_scan(scanner, rx).await.is_err());
    }

    #[tokio::test]
    async fn blocking_worker_is_parallel_bounded_and_reports_first_input_error() {
        let active = std::sync::Arc::new(AtomicUsize::new(0));
        let maximum = std::sync::Arc::new(AtomicUsize::new(0));
        let threads = std::sync::Arc::new(std::sync::Mutex::new(HashSet::new()));
        let active_for_worker = active.clone();
        let maximum_for_worker = maximum.clone();
        let threads_for_worker = threads.clone();
        let output = run_blocking_with_limit((0..12).collect(), 3, move |item, _| {
            let active = active_for_worker.clone();
            let maximum = maximum_for_worker.clone();
            threads_for_worker
                .lock()
                .unwrap()
                .insert(std::thread::current().id());
            let now = active.fetch_add(1, Ordering::SeqCst) + 1;
            maximum.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(10));
            active.fetch_sub(1, Ordering::SeqCst);
            Ok(item)
        })
        .await
        .unwrap();
        assert_eq!(output, (0..12).collect::<Vec<_>>());
        assert!(maximum.load(Ordering::SeqCst) > 1);
        assert!(maximum.load(Ordering::SeqCst) <= 3);
        assert!(threads.lock().unwrap().len() > 1);

        let error = run_blocking_with_limit(vec![0, 1], 2, |item, _| {
            if item == 0 {
                std::thread::sleep(std::time::Duration::from_millis(20));
                Err::<(), _>(eyre!("first"))
            } else {
                Err::<(), _>(eyre!("second"))
            }
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "first");
    }

    #[tokio::test]
    async fn blocking_worker_admits_new_work_behind_slow_first_item() {
        let first_finished = Arc::new(AtomicBool::new(false));
        let admitted_while_first_running = Arc::new(AtomicBool::new(false));
        let first_finished_for_worker = first_finished.clone();
        let admitted_for_worker = admitted_while_first_running.clone();
        run_blocking_with_limit((0..8).collect(), 3, move |item, _| {
            if item == 0 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                first_finished_for_worker.store(true, Ordering::SeqCst);
            } else {
                if item >= 3 && !first_finished_for_worker.load(Ordering::SeqCst) {
                    admitted_for_worker.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            Ok(item)
        })
        .await
        .unwrap();
        assert!(admitted_while_first_running.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn dropping_blocking_worker_run_requests_cancellation() {
        let started = Arc::new(AtomicBool::new(false));
        let stopped = Arc::new(AtomicBool::new(false));
        let started_for_worker = started.clone();
        let stopped_for_worker = stopped.clone();
        let task = tokio::spawn(run_blocking_with_limit(
            vec![()],
            1,
            move |(), cancelled| {
                started_for_worker.store(true, Ordering::SeqCst);
                while !cancelled.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                stopped_for_worker.store(true, Ordering::SeqCst);
                Err::<(), _>(eyre!("cancelled"))
            },
        ));
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !started.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        task.abort();
        let _ = task.await;
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while !stopped.load(Ordering::SeqCst) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }

    #[test]
    fn hash_worker_default_uses_available_parallelism_and_override() {
        assert_eq!(hash_worker_limit_from(None, 12), 12);
        assert_eq!(hash_worker_limit_from(Some("24"), 12), 24);
        assert_eq!(hash_worker_limit_from(Some("0"), 12), 12);
        assert_eq!(hash_worker_limit_from(Some("invalid"), 12), 12);
        assert_eq!(hash_worker_limit_from(Some("1000"), 12), MAX_HASH_WORKERS);
    }

    #[tokio::test]
    async fn blocking_worker_stops_admitting_paths_after_first_error() {
        let largest_started = Arc::new(AtomicUsize::new(0));
        let largest_started_by_worker = largest_started.clone();
        let error = run_blocking_with_limit((0..100).collect(), 2, move |item, _| {
            largest_started_by_worker.fetch_max(item, Ordering::SeqCst);
            if item == 0 {
                Err::<(), _>(eyre!("first"))
            } else {
                std::thread::sleep(std::time::Duration::from_millis(50));
                Ok(())
            }
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "first");
        assert!(largest_started.load(Ordering::SeqCst) <= 1);
    }

    #[tokio::test]
    async fn blocking_worker_cancels_active_paths_after_first_error() {
        let later_stopped = Arc::new(AtomicBool::new(false));
        let later_stopped_by_worker = later_stopped.clone();
        // The failure must not come before the later path is being worked on.
        let both_started = std::sync::Barrier::new(2);
        let error = run_blocking_with_limit(vec![0, 1, 2], 3, move |item, cancelled| match item {
            0 => {
                std::thread::sleep(std::time::Duration::from_millis(100));
                Ok(())
            }
            1 => {
                both_started.wait();
                Err(eyre!("first"))
            }
            2 => {
                both_started.wait();
                while !cancelled.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                later_stopped_by_worker.store(true, Ordering::SeqCst);
                Err(eyre!("cancelled later work"))
            }
            _ => unreachable!(),
        })
        .await
        .unwrap_err();
        assert_eq!(error.to_string(), "first");
        assert!(later_stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn blocking_worker_panic_cancels_later_paths() {
        let later_stopped = Arc::new(AtomicBool::new(false));
        let later_stopped_by_worker = later_stopped.clone();
        let earlier_sees_stop = later_stopped.clone();
        // The failure must not come before the later path is being worked on.
        let both_started = std::sync::Barrier::new(2);
        let error = run_blocking_with_limit(vec![0, 1, 2], 3, move |item, cancelled| match item {
            0 => {
                // The error is only returned after this, so the later path has to stop first.
                for _ in 0..10_000 {
                    if earlier_sees_stop.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                Ok(())
            }
            1 => {
                both_started.wait();
                panic!("injected worker panic")
            }
            2 => {
                both_started.wait();
                while !cancelled.is_cancelled() {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                later_stopped_by_worker.store(true, Ordering::SeqCst);
                Err(eyre!("cancelled later work"))
            }
            _ => unreachable!(),
        })
        .await
        .unwrap_err();
        assert!(error.to_string().contains("hash worker failed"));
        assert!(later_stopped.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn checksum_limit_one_matches_parallel_and_errors_do_not_partially_update() {
        let dir = tempfile::tempdir().unwrap();
        for (path, contents) in [("b", b"second".as_slice()), ("a", b"first".as_slice())] {
            tokio::fs::write(dir.path().join(path), contents)
                .await
                .unwrap();
        }
        let original = vec![
            DirEntryWithMeta::test_file_from_path(PathBuf::from("b"), &dir.path().join("b")),
            DirEntryWithMeta::test_file_from_path(PathBuf::from("a"), &dir.path().join("a")),
        ];
        let mut serial = original.clone();
        let mut parallel = original;
        hash_manifest_with_limit(&SyncRoot::open(dir.path()).unwrap(), &mut serial, 1)
            .await
            .unwrap();
        hash_manifest_with_limit(&SyncRoot::open(dir.path()).unwrap(), &mut parallel, 8)
            .await
            .unwrap();
        let hashes = |entries: &Entries| {
            entries
                .iter()
                .map(|entry| (entry.path().clone(), entry.checksum(), entry.digest()))
                .collect::<Vec<_>>()
        };
        assert_eq!(hashes(&serial), hashes(&parallel));

        let mut with_missing = vec![
            DirEntryWithMeta::test_file_from_path(PathBuf::from("a"), &dir.path().join("a")),
            DirEntryWithMeta::test_file(PathBuf::from("missing"), 0),
        ];
        assert!(hash_manifest_with_limit(
            &SyncRoot::open(dir.path()).unwrap(),
            &mut with_missing,
            2
        )
        .await
        .is_err());
        assert_eq!(with_missing[0].checksum(), 0);
        assert_eq!(with_missing[0].digest(), None);
    }

    #[tokio::test]
    async fn concurrent_scan_results_are_sorted_and_repeatable() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["z/file", "a/file", "m/file"] {
            tokio::fs::create_dir_all(dir.path().join(name).parent().unwrap())
                .await
                .unwrap();
            tokio::fs::write(dir.path().join(name), name.as_bytes())
                .await
                .unwrap();
        }
        let locations = vec![crate::scan::location::Location::Include(PathBuf::new())];
        let first = scan_entries(
            &SyncRoot::open(dir.path()).unwrap(),
            &PathBuf::new(),
            &locations,
            &Vec::new(),
        )
        .await
        .unwrap();
        let second = scan_entries(
            &SyncRoot::open(dir.path()).unwrap(),
            &PathBuf::new(),
            &locations,
            &Vec::new(),
        )
        .await
        .unwrap();
        let paths = |entries: Entries| {
            entries
                .into_iter()
                .map(|entry| entry.path().clone())
                .collect::<Vec<_>>()
        };
        let first = paths(first);
        let second = paths(second);
        assert!(first.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(first, second);
    }

    #[test]
    fn legacy_snapshot_is_headerless_and_round_trips_exactly() {
        let entries = vec![DirEntryWithMeta::test_file(PathBuf::from("a"), 0x12345678)];
        let bytes = encode_v1(&entries);
        assert!(!bytes.starts_with(SNAPSHOT_MAGIC));
        let loaded = decode_entries(&bytes).unwrap();
        assert_eq!(loaded.format, SnapshotFormat::LegacyV1);
        assert_eq!(loaded.entries[0].checksum(), 0x12345678);
        assert_eq!(loaded.entries[0].digest(), None);
    }

    #[test]
    fn legacy_snapshot_matches_immutable_v1_bytes() {
        const V1_BYTES: &[u8] = &[
            1, 0, 0, 0, 0, 0, 0, 0, // entry count
            1, 0, 0, 0, 0, 0, 0, 0, b'a', // path
            0, 0, 0, 0, 0, 0, 0, 0, // size
            0, 0, 0, 0, 0, 0, 0, 0, // mtime
            0, 0, 0, 0, 0, 0, 0, 0, // inode
            0xa4, 0x81, 0, 0, // mode 0100644
            0, // no symlink target
            0, // not a directory
            0x78, 0x56, 0x34, 0x12, // Adler-32
        ];
        let entries = vec![DirEntryWithMeta::test_file(PathBuf::from("a"), 0x12345678)];
        let encoded = encode_v1(&entries);

        assert_eq!(encoded, V1_BYTES);
        let decoded = decode_entries(V1_BYTES).unwrap();
        assert_eq!(decoded.format, SnapshotFormat::LegacyV1);
        assert_eq!(decoded.entries[0].path(), Path::new("a"));
    }

    #[tokio::test]
    async fn empty_legacy_snapshot_still_requires_v2_migration() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("state");
        std::fs::write(&state_path, encode_v1(&[])).unwrap();
        let locations = vec![crate::scan::location::Location::Include(PathBuf::new())];

        let context = old_and_changes(
            &SyncRoot::open(dir.path()).unwrap(),
            &scan::ScanScope::default(),
            &locations,
            &Vec::new(),
            &state_path,
            BaselineUse::Compare,
            false,
        )
        .await
        .unwrap();

        assert!(context.migration_needed);
    }

    #[test]
    fn v3_snapshot_preserves_digest() {
        let mut entry = DirEntryWithMeta::test_file(PathBuf::from("a"), 7);
        entry.set_digest(Some(ContentDigest([9; 32])));
        let mut bytes = Vec::new();
        write_entries(&mut bytes, &vec![entry], &test_header()).unwrap();
        assert!(bytes.starts_with(SNAPSHOT_MAGIC));
        let loaded = decode_entries(&bytes).unwrap();
        assert_eq!(loaded.format, SnapshotFormat::V3);
        assert_eq!(loaded.entries[0].digest(), Some(ContentDigest([9; 32])));
    }

    #[test]
    fn v3_header_round_trips_and_is_readable_without_the_entries() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        assert_eq!(load_summary(&state).unwrap(), None);
        let entries = vec![DirEntryWithMeta::test_file(PathBuf::from("a"), 7); 3];
        let header = SnapshotHeader {
            generation: 5,
            canonical_root: Some(PathBuf::from("/some/root")),
            saved_at: 1234,
            pending_checkpoint: Some("wave".to_string()),
            reconcile_required: true,
            ..test_header()
        };

        let mut bytes = Vec::new();
        write_entries(&mut bytes, &entries, &header).unwrap();
        assert_eq!(
            decode_entries(&bytes).unwrap().header.as_ref(),
            Some(&header)
        );
        std::fs::write(&state, &bytes).unwrap();
        let summary = |header| Some(SnapshotSummary { header });
        assert_eq!(load_summary(&state).unwrap(), summary(Some(header.clone())));

        std::fs::write(&state, encode_v1(&entries)).unwrap();
        assert_eq!(load_summary(&state).unwrap(), summary(None));

        for (pair_id, generation) in [("", 1), ("short", 1), (header.pair_id.as_str(), 0)] {
            let invalid = SnapshotHeader {
                pair_id: pair_id.to_string(),
                generation,
                ..header.clone()
            };
            assert!(write_entries(&mut Vec::new(), &entries, &invalid).is_err());
        }
    }

    #[test]
    fn verification_cutoff_is_the_earlier_of_scan_start_and_file_time() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let header = SnapshotHeader {
            saved_at: 1000,
            ..test_header()
        };
        for (file_time, cutoff) in [(5000, 1000), (900, 900)] {
            save_snapshot(&state, &Vec::new(), &header).unwrap();
            filetime::set_file_mtime(&state, filetime::FileTime::from_unix_time(file_time, 0))
                .unwrap();
            let loaded = load_entries_with_format(&state).unwrap();
            assert_eq!(loaded.saved_at, Some(cutoff));
        }
    }

    #[tokio::test]
    async fn saving_is_worthwhile_only_after_verifying_something() {
        let baseline = Baseline::new(b"contents").await;
        baseline.date_snapshot(1);
        assert!(!baseline.context().await.needs_save);

        // A racy entry was read again, but only a settled one can be trusted.
        baseline.date_snapshot(0);
        assert!(baseline.context().await.needs_save);
        let unsettled = baseline.context_since(0, scan::ScanScope::default()).await;
        assert!(!unsettled.needs_save);

        // So was one whose host-local identity changed.
        std::fs::hard_link(baseline.file(), baseline.dir.path().join("link")).unwrap();
        baseline.date_snapshot(1);
        assert!(baseline.context().await.needs_save);
    }

    #[test]
    fn v2_snapshot_from_released_versions_remains_readable() {
        let mut bytes = b"DUETSNP\0\x02".to_vec();
        bytes.extend([1, 0, 0, 0, 0, 0, 0, 0]); // entry count
        bytes.extend([1, 0, 0, 0, 0, 0, 0, 0, b'a']); // path
        bytes.extend([5, 0, 0, 0, 0, 0, 0, 0]); // size
        bytes.extend([6, 0, 0, 0, 0, 0, 0, 0]); // mtime
        bytes.extend([7, 0, 0, 0, 0, 0, 0, 0]); // inode
        bytes.extend([0xa4, 0x81, 0, 0]); // mode 0100644
        bytes.extend([0, 0]); // no symlink target, not a directory
        bytes.extend([0x78, 0x56, 0x34, 0x12]); // Adler-32
        bytes.push(1); // digest present
        bytes.extend([9; 32]);

        let loaded = decode_entries(&bytes).unwrap();

        assert_eq!(loaded.format, SnapshotFormat::V2);
        let entry = &loaded.entries[0];
        assert_eq!(entry.path(), Path::new("a"));
        assert_eq!((entry.size(), entry.mtime(), entry.ino()), (5, 6, 7));
        assert_eq!(entry.mode(), 0o100644);
        assert_eq!(entry.checksum(), 0x12345678);
        assert_eq!(entry.digest(), Some(ContentDigest([9; 32])));
        assert!(!entry.has_precise_identity());

        bytes.push(0);
        assert!(decode_entries(&bytes).is_err());
    }

    /// A synced root with one file whose snapshot was taken by a real scan.
    struct Baseline {
        dir: tempfile::TempDir,
        base: PathBuf,
        state: PathBuf,
    }

    impl Baseline {
        async fn new(contents: &[u8]) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join("base");
            let state = dir.path().join("state");
            std::fs::create_dir(&base).unwrap();
            std::fs::write(base.join("file"), contents).unwrap();
            let baseline = Self { dir, base, state };
            let mut entries = baseline.context().await.current;
            hash_manifest(&SyncRoot::open(&baseline.base).unwrap(), &mut entries)
                .await
                .unwrap();
            save_entries(&baseline.state, &entries).unwrap();
            baseline
        }

        fn file(&self) -> PathBuf {
            self.base.join("file")
        }

        async fn context(&self) -> ScanContext {
            self.scoped_context(scan::ScanScope::default()).await
        }

        /// Scan as if the file had settled well before the scan started.
        async fn scoped_context(&self, scope: scan::ScanScope) -> ScanContext {
            self.context_since(i64::MAX, scope).await
        }

        async fn context_since(&self, scan_started: i64, scope: scan::ScanScope) -> ScanContext {
            old_and_changes_since(
                scan_started,
                &SyncRoot::open(&self.base).unwrap(),
                &scope,
                &vec![crate::scan::location::Location::Include(PathBuf::new())],
                &Vec::new(),
                &self.state,
                BaselineUse::Compare,
                false,
            )
            .await
            .unwrap()
        }

        fn date_snapshot(&self, seconds_after_file: i64) {
            let file = self.file().metadata().unwrap();
            let seconds = file.mtime().max(file.ctime()) + seconds_after_file;
            filetime::set_file_mtime(&self.state, filetime::FileTime::from_unix_time(seconds, 0))
                .unwrap();
        }

        /// Make the snapshot claim that the live file has the given contents, as if
        /// a later edit had left no trace in the file's identity.
        fn record_as(&self, contents: &[u8], digest: bool) {
            let mut entry =
                DirEntryWithMeta::test_file_from_path(PathBuf::from("file"), &self.file());
            let mut recorded = DirEntryWithMeta::test_file_with_size(
                PathBuf::from("file"),
                contents.len() as u64,
                adler32::adler32(contents).unwrap(),
            );
            recorded.set_digest(digest.then(|| crate::sync::content_digest(contents)));
            entry.inherit_content_hashes(&recorded);
            save_entries(&self.state, &vec![entry]).unwrap();
        }
    }

    #[tokio::test]
    async fn same_second_same_size_in_place_edit_is_a_modification() {
        let baseline = Baseline::new(b"initial").await;
        let before = baseline.file().metadata().unwrap();

        std::fs::write(baseline.file(), b"updated").unwrap();
        filetime::set_file_mtime(
            baseline.file(),
            filetime::FileTime::from_unix_time(before.mtime(), before.mtime_nsec() as u32),
        )
        .unwrap();

        let context = baseline.context().await;
        let [Change::Modified(old, new)] = &context.changes[..] else {
            panic!("expected one modification, got {:?}", context.changes);
        };
        assert_eq!(old.digest(), Some(crate::sync::content_digest(b"initial")));
        assert_eq!(new.digest(), Some(crate::sync::content_digest(b"updated")));
    }

    #[tokio::test]
    async fn racily_clean_file_is_rehashed_and_promoted_when_contents_differ() {
        let baseline = Baseline::new(b"updated").await;
        for digest in [true, false] {
            baseline.record_as(b"initial", digest);
            for seconds_after_file in [-1, 0] {
                baseline.date_snapshot(seconds_after_file);
                let context = baseline.context().await;
                let [Change::Modified(old, new)] = &context.changes[..] else {
                    panic!("expected one modification, got {:?}", context.changes);
                };
                assert_ne!(old.checksum(), new.checksum());
                assert!(!old.same_contents(new));
                assert_eq!(new.checksum(), adler32::adler32(&b"updated"[..]).unwrap());
                assert!(new.digest().is_some());
                assert_eq!(context.all_old[0].checksum(), old.checksum());
            }
            // An older identity is trusted without reading the file, unless the baseline
            // still lacks a digest.
            baseline.date_snapshot(1);
            assert_eq!(baseline.context().await.changes.is_empty(), digest);
        }

        baseline.record_as(b"updated", true);
        baseline.date_snapshot(0);
        assert!(baseline.context().await.changes.is_empty());
    }

    #[tokio::test]
    async fn racy_edit_survives_later_snapshots_that_did_not_verify_it() {
        let baseline = Baseline::new(b"updated").await;
        let assert_edit_visible = |context: &ScanContext| {
            assert!(
                matches!(&context.changes[..], [Change::Modified(old, new)]
                    if old.path() == Path::new("file") && !old.same_contents(new)),
                "{:?}",
                context.changes
            );
        };
        // A restricted sync leaves the file out of scope. An unresolved conflict or
        // an intermediate checkpoint sees the change but keeps the old baseline.
        for scope in [
            scan::ScanScope::new(PathBuf::from("elsewhere"), Vec::new()),
            scan::ScanScope::new(PathBuf::new(), vec![PathBuf::from("file")]),
            scan::ScanScope::default(),
        ] {
            baseline.record_as(b"initial", true);
            baseline.date_snapshot(0);
            // Repeated saves must not lose the mark either.
            for _ in 0..2 {
                let context = baseline.scoped_context(scope.clone()).await;
                save_entries(&baseline.state, &context.all_old).unwrap();
                baseline.date_snapshot(10);
            }
            assert_edit_visible(&baseline.context().await);
        }

        // Verifying the file restores its precise identity.
        baseline.record_as(b"updated", true);
        baseline.date_snapshot(0);
        let context = baseline.context().await;
        assert!(context.changes.is_empty());
        assert!(context.all_old[0].has_precise_identity());
    }

    #[tokio::test]
    async fn previously_tracked_internal_artifacts_are_dropped_not_deleted() {
        let baseline = Baseline::new(b"contents").await;
        let mut entries = load_entries_with_format(&baseline.state).unwrap().entries;
        for path in [
            ".duet-stage-1-2-3",
            ".duet-stage-1-2-3/file",
            "dir/.duet-prune-1-2-x",
        ] {
            entries.push(DirEntryWithMeta::test_file(PathBuf::from(path), 1));
        }
        entries.sort();
        save_entries(&baseline.state, &entries).unwrap();

        let context = baseline.context().await;

        assert!(context.changes.is_empty(), "{:?}", context.changes);
        assert_eq!(context.all_old.len(), 1);
        assert_eq!(context.all_old[0].path(), Path::new("file"));
    }

    #[tokio::test]
    async fn host_local_identity_changes_are_not_reported() {
        let baseline = Baseline::new(b"contents").await;
        let mode = baseline.file().metadata().unwrap().permissions();
        std::fs::set_permissions(baseline.file(), std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(baseline.file(), mode).unwrap();
        std::fs::hard_link(baseline.file(), baseline.dir.path().join("link")).unwrap();

        let context = baseline.context().await;

        assert!(context.changes.is_empty(), "{:?}", context.changes);
        // The refreshed baseline describes the live file.
        let live = DirEntryWithMeta::test_file_from_path(PathBuf::from("file"), &baseline.file());
        assert!(context.all_old[0].same_disk_identity(&live));
        assert_eq!(
            context.all_old[0].digest(),
            Some(crate::sync::content_digest(b"contents"))
        );
    }

    #[test]
    fn entries_without_precise_identity_are_always_racy() {
        let precise = DirEntryWithMeta::test_file(PathBuf::from("a"), 1);
        let coarse = decode_entries(&encode_v1(&[precise.clone()]))
            .unwrap()
            .entries
            .remove(0);

        assert!(!is_racily_clean(&precise, &precise, Some(1)));
        assert!(is_racily_clean(&precise, &precise, Some(0)));
        assert!(is_racily_clean(&precise, &precise, None));
        assert!(is_racily_clean(&coarse, &precise, Some(1)));
    }

    #[tokio::test]
    async fn edit_after_verification_is_found_despite_delayed_snapshot() {
        let baseline = Baseline::new(b"updated").await;
        let file = baseline.file().metadata().unwrap();
        let touched = file.mtime().max(file.ctime());

        // `scan_started` is the second the file was last touched in, or the next.
        for (scan_started, settled) in [(touched, false), (touched + 1, true)] {
            baseline.record_as(b"updated", true);
            baseline.date_snapshot(0);
            let mut context = baseline
                .context_since(scan_started, scan::ScanScope::default())
                .await;
            assert!(context.changes.is_empty());
            for entries in [&context.current, &context.all_old] {
                assert_eq!(entries[0].has_precise_identity(), settled);
            }

            // Pretend the scan read other contents and that the edit to the live
            // ones left the same timestamps, then save much later.
            let mut verified = DirEntryWithMeta::test_file(
                PathBuf::from("file"),
                adler32::adler32(&b"initial"[..]).unwrap(),
            );
            verified.set_digest(Some(crate::sync::content_digest(b"initial")));
            context.all_old[0].inherit_content_hashes(&verified);
            save_entries(&baseline.state, &context.all_old).unwrap();
            baseline.date_snapshot(3600);

            let found = !baseline.context().await.changes.is_empty();
            // Once the second has passed, such an edit would have moved ctime.
            assert_eq!(found, !settled);
        }
    }

    #[tokio::test]
    async fn files_changed_during_the_scan_are_reported_without_a_precise_identity() {
        let baseline = Baseline::new(b"initial").await;
        std::fs::write(baseline.file(), b"longer update").unwrap();

        let context = baseline.context_since(0, scan::ScanScope::default()).await;

        // The changed entry becomes this side's new baseline once it is synced.
        assert!(
            matches!(&context.changes[..], [Change::Modified(_, new)]
                if !new.has_precise_identity() && new.digest().is_some()),
            "{:?}",
            context.changes
        );
    }

    #[test]
    fn snapshot_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let state_path = dir.path().join("nested/state");
        save_entries(&state_path, &Vec::new()).unwrap();
        assert_eq!(
            std::fs::metadata(state_path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[tokio::test]
    async fn restricted_migration_hashes_scope_and_preserves_outside_hybrid_entries() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("scope")).unwrap();
        std::fs::write(dir.path().join("scope/in"), b"inside").unwrap();
        std::fs::write(dir.path().join("outside"), b"outside").unwrap();
        let state_path = dir.path().join("state");
        let old = vec![
            DirEntryWithMeta::test_file(PathBuf::from("outside"), 1),
            DirEntryWithMeta::test_file(PathBuf::from("scope/in"), 2),
        ];
        std::fs::write(&state_path, encode_v1(&old)).unwrap();
        let locations = vec![crate::scan::location::Location::Include(PathBuf::new())];

        let context = old_and_changes(
            &SyncRoot::open(dir.path()).unwrap(),
            &scan::ScanScope::new(PathBuf::from("scope"), Vec::new()),
            &locations,
            &Vec::new(),
            &state_path,
            BaselineUse::Compare,
            false,
        )
        .await
        .unwrap();

        assert!(context.migration_needed);
        assert!(context
            .current
            .iter()
            .filter(|e| e.is_file())
            .all(|e| e.digest().is_some()));
        let mut migrated = context.all_old;
        replace_scope(
            &mut migrated,
            &scan::ScanScope::new(PathBuf::from("scope"), Vec::new()),
            &context.current,
        );
        assert_eq!(
            migrated
                .iter()
                .find(|e| e.path() == Path::new("outside"))
                .unwrap()
                .digest(),
            None
        );
        assert!(migrated
            .iter()
            .find(|e| e.path() == Path::new("scope/in"))
            .unwrap()
            .digest()
            .is_some());
    }

    #[tokio::test]
    async fn excluded_old_entries_are_preserved_and_discovered_on_unexcluded_rerun() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("tree")).unwrap();
        std::fs::write(dir.path().join("tree/keep"), b"keep").unwrap();
        std::fs::write(dir.path().join("tree/skip"), b"changed").unwrap();
        let state_path = dir.path().join("state");
        let old = vec![
            DirEntryWithMeta::test_file(PathBuf::from("tree/keep"), 1),
            DirEntryWithMeta::test_file(PathBuf::from("tree/skip"), 2),
        ];
        std::fs::write(&state_path, encode_v1(&old)).unwrap();
        let locations = vec![crate::scan::location::Location::Include(PathBuf::new())];
        let excluded_scope =
            scan::ScanScope::new(PathBuf::from("tree"), vec![PathBuf::from("tree/skip")]);

        let excluded = old_and_changes(
            &SyncRoot::open(dir.path()).unwrap(),
            &excluded_scope,
            &locations,
            &Vec::new(),
            &state_path,
            BaselineUse::Compare,
            false,
        )
        .await
        .unwrap();
        assert!(excluded
            .changes
            .iter()
            .all(|change| change.path() != Path::new("tree/skip")));
        let mut migrated = excluded.all_old;
        replace_scope(&mut migrated, &excluded_scope, &excluded.current);
        assert!(migrated
            .iter()
            .any(|entry| entry.path() == Path::new("tree/skip") && entry.digest().is_none()));
        save_entries(&state_path, &migrated).unwrap();

        let rerun = old_and_changes(
            &SyncRoot::open(dir.path()).unwrap(),
            &scan::ScanScope::new(PathBuf::from("tree"), Vec::new()),
            &locations,
            &Vec::new(),
            &state_path,
            BaselineUse::Compare,
            false,
        )
        .await
        .unwrap();
        assert!(rerun
            .changes
            .iter()
            .any(|change| change.path() == Path::new("tree/skip")));
    }

    fn digested_file(path: &str, contents: &[u8]) -> DirEntryWithMeta {
        let size = contents.len() as u64;
        let mut entry = DirEntryWithMeta::test_file_with_size(PathBuf::from(path), size, 0);
        entry.set_digest(Some(sync::content_digest(contents)));
        entry
    }

    #[test]
    fn pending_changes_are_the_ones_that_a_sync_applies() {
        let added = |path: &str| Change::Added(digested_file(path, b"new"));
        let actions = vec![
            Action::Local(added("a")),
            Action::Remote(added("b")),
            Action::Conflict(added("c"), added("c")),
            Action::Identical(added("d"), added("d")),
            Action::ResolvedLocal((added("e"), added("e")), added("e")),
            Action::ResolvedRemote((added("f"), added("f")), added("f")),
        ];

        let pending = pending_changes(&actions);

        let paths = pending.iter().map(|change| change.path().to_str().unwrap());
        assert_eq!(paths.collect::<Vec<_>>(), ["a", "b", "e", "f"]);
    }

    #[test]
    fn migration_baselines_keep_pending_changes_discoverable() {
        let file = digested_file;
        let current = vec![
            file("s/added-here", b"new"),
            file("s/edited-here", b"edited"),
            file("s/edited-there", b"old"),
            file("s/removed-there", b"old"),
            file("s/same", b"same"),
        ];
        let pending = vec![
            Change::Added(file("s/added-here", b"new")),
            Change::Added(file("s/added-there", b"new")),
            Change::Modified(
                file("s/edited-here", b"old"),
                file("s/edited-here", b"edited"),
            ),
            Change::Modified(
                file("s/edited-there", b"old"),
                file("s/edited-there", b"new"),
            ),
            Change::Removed(file("s/removed-here", b"old")),
            Change::Removed(file("s/removed-there", b"old")),
        ];
        // What a restricted sync does not look at stays as it was.
        let mut entries = vec![
            file("other", b"unrelated"),
            file("s/gone-on-both-sides", b"old"),
            file("s/same", b"stale"),
        ];
        let scope = scan::ScanScope::new(PathBuf::from("s"), Vec::new());

        set_migration_baseline(&mut entries, &scope, &current, &pending).unwrap();

        let found = entries
            .iter()
            .map(|entry| (entry.path().to_str().unwrap(), entry.digest().unwrap()))
            .collect::<Vec<_>>();
        let expected: [(&str, &[u8]); 6] = [
            ("other", b"unrelated"),
            ("s/edited-here", b"old"),
            ("s/edited-there", b"old"),
            ("s/removed-here", b"old"),
            ("s/removed-there", b"old"),
            ("s/same", b"same"),
        ];
        assert_eq!(
            found,
            expected.map(|(path, contents)| (path, sync::content_digest(contents)))
        );
        // The identity of an entry from the other side proves nothing about this one.
        for entry in &entries {
            let is_pending = pending.iter().any(|change| change.path() == entry.path());
            assert_eq!(entry.has_precise_identity(), !is_pending);
        }
    }

    #[test]
    fn changed_bytes_of_untrusted_sizes_do_not_overflow() {
        let huge = |path: &str| {
            let path = PathBuf::from(path);
            Change::Added(DirEntryWithMeta::test_file_with_size(path, u64::MAX, 0))
        };
        assert_eq!(changed_bytes(&vec![huge("a"), huge("b")]), u64::MAX);
    }

    #[tokio::test]
    async fn contents_are_read_from_the_scanned_root_after_it_was_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("file"), b"original").unwrap();
        let root = SyncRoot::open(&base).unwrap();
        let locations = vec![crate::scan::location::Location::Include(PathBuf::new())];
        let mut entries = scan_entries(&root, &PathBuf::new(), &locations, &Vec::new())
            .await
            .unwrap();

        std::fs::rename(&base, dir.path().join("moved")).unwrap();
        std::fs::create_dir(&base).unwrap();
        std::fs::write(base.join("file"), b"replaced").unwrap();
        hash_manifest(&root, &mut entries).await.unwrap();

        assert_eq!(entries[0].digest(), Some(sync::content_digest(b"original")));
    }

    async fn scan(
        baseline: &Baseline,
        scope: &str,
        ignore: &[&str],
        baseline_use: BaselineUse,
        full_digest: bool,
    ) -> ScanContext {
        old_and_changes_since(
            i64::MAX,
            &SyncRoot::open(&baseline.base).unwrap(),
            &scan::ScanScope::new(PathBuf::from(scope), Vec::new()),
            &vec![crate::scan::location::Location::Include(PathBuf::new())],
            &ignore.iter().map(ToString::to_string).collect(),
            &baseline.state,
            baseline_use,
            full_digest,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn scans_can_take_only_what_is_out_of_scope_from_the_snapshot() {
        let baseline = Baseline::new(b"updated").await;
        baseline.record_as(b"initial", true);
        let mut entries = load_entries_with_format(&baseline.state).unwrap().entries;
        entries.push(digested_file("other", b"unrelated"));
        save_entries(&baseline.state, &entries).unwrap();
        baseline.date_snapshot(3600);
        let updated = Some(crate::sync::content_digest(b"updated"));

        let trusting = scan(&baseline, "file", &[], BaselineUse::Compare, false).await;
        assert_ne!(trusting.current[0].digest(), updated);

        let context = scan(&baseline, "file", &[], BaselineUse::OutsideScope, false).await;
        assert_eq!(context.current[0].digest(), updated);
        assert!(context.changes.is_empty());
        let other = find_entry(&context.all_old, Path::new("other")).unwrap();
        let other = &context.all_old[other];
        assert_eq!(other.digest(), entries[1].digest());
        assert!(other.has_precise_identity());
        assert_eq!(
            context.scope_baseline_digest,
            trusting.scope_baseline_digest
        );

        let context = scan(&baseline, "", &[], BaselineUse::Ignore, false).await;
        assert_eq!(context.changes.len(), 1);
        assert!(context.all_old.is_empty());
        assert_eq!(context.scope_baseline_digest, baseline::digest([]));

        // The same for a scan that has already trusted the snapshot.
        let mut current = trusting.current;
        let root = SyncRoot::open(&baseline.base).unwrap();
        verify_current(&root, &mut current, i64::MAX).await.unwrap();
        assert_eq!(current[0].digest(), updated);
        assert!(current[0].has_precise_identity());
        verify_current(&root, &mut current, 0).await.unwrap();
        assert!(!current[0].has_precise_identity());
    }

    /// Such a file may have changed since the old snapshot without a visible trace. The new
    /// one is saved too late to tell, so it must not vouch for the file.
    #[tokio::test]
    async fn unsettled_files_out_of_scope_are_read_later() {
        for baseline_use in [BaselineUse::Compare, BaselineUse::OutsideScope] {
            let baseline = Baseline::new(b"scanned").await;
            let other = baseline.base.join("other");
            std::fs::write(&other, b"updated").unwrap();
            let mut entries = load_entries_with_format(&baseline.state).unwrap().entries;
            let mut entry = DirEntryWithMeta::test_file_from_path(PathBuf::from("other"), &other);
            entry.set_digest(Some(sync::content_digest(b"initial")));
            entries.push(entry);
            save_entries(&baseline.state, &entries).unwrap();

            for (seconds_after_file, settled) in [(3600, true), (-1, false)] {
                baseline.date_snapshot(seconds_after_file);
                let context = scan(&baseline, "file", &[], baseline_use, false).await;
                assert_eq!(context.all_old[1].has_precise_identity(), settled);
                assert_eq!(context.all_old[1].digest(), entries[1].digest());
                entries = context.all_old;
            }

            save_entries(&baseline.state, &entries).unwrap();
            baseline.date_snapshot(3600);
            let context = scan(&baseline, "", &[], BaselineUse::Compare, false).await;
            let [Change::Modified(_, new)] = &context.changes[..] else {
                panic!("expected one modification, got {:?}", context.changes);
            };
            assert_eq!(new.digest(), Some(sync::content_digest(b"updated")));
        }
    }

    #[test]
    fn unsorted_and_repeated_entries_are_neither_loaded_nor_saved() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        for paths in [["b", "a"], ["a", "a"], ["a-b", "a/b"]] {
            let entries: Entries = paths.map(|path| digested_file(path, b"contents")).into();
            std::fs::write(&state, encode_v1(&entries)).unwrap();
            let error = format!("{:?}", load_entries_with_format(&state).unwrap_err());
            assert!(error.contains("increasing path order"), "{}", error);
            assert!(save_entries(&state, &entries).is_err());
        }
        // Paths are ordered by component, and not byte by byte.
        let entries = ["a/b", "a-b"].map(|path| digested_file(path, b"contents"));
        save_entries(&state, &entries.into()).unwrap();
        assert_eq!(load_entries_with_format(&state).unwrap().entries.len(), 2);
    }

    #[test]
    fn pending_changes_out_of_scope_leave_the_baseline_alone() {
        let file = |path: &str| digested_file(path, b"old");
        let paths = ["other", "s-not", "s/in", "s/skip/a"].map(PathBuf::from);
        let mut entries: Entries = paths
            .iter()
            .map(|path| file(path.to_str().unwrap()))
            .collect();
        entries.sort();
        let before = baseline::digest(&entries);
        let excludes = vec![PathBuf::from("s/skip")];
        for (restrict, allowed) in [("s", &["s/in"][..]), ("", &["other", "s-not", "s/in"])] {
            let scope = scan::ScanScope::new(PathBuf::from(restrict), excludes.clone());
            for path in &paths {
                let path = path.to_str().unwrap();
                for change in [
                    Change::Added(file(path)),
                    Change::Removed(file(path)),
                    Change::Modified(file(path), digested_file(path, b"new")),
                ] {
                    let mut changed = entries.clone();
                    // Nothing else is replaced either.
                    let current = Vec::new();
                    let result =
                        set_migration_baseline(&mut changed, &scope, &current, &vec![change]);
                    assert_eq!(result.is_ok(), allowed.contains(&path), "{}", path);
                    if let Err(error) = result {
                        assert!(error.to_string().contains("outside the scope"));
                        assert_eq!(baseline::digest(&changed), before);
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn baseline_digests_cover_what_the_profile_still_includes() {
        let baseline = Baseline::new(b"contents").await;
        let listed = |paths: &[&str]| {
            let mut entries: Entries = paths
                .iter()
                .map(|path| digested_file(path, b"contents"))
                .collect();
            entries.sort();
            entries
        };
        let digests = |full_digest: bool, paths: &[&str], scope: &'static str| {
            save_entries(&baseline.state, &listed(paths)).unwrap();
            let baseline = &baseline;
            async move {
                let context = scan(
                    baseline,
                    scope,
                    &["*.tmp"],
                    BaselineUse::Compare,
                    full_digest,
                )
                .await;
                (context.scope_baseline_digest, context.full_baseline_digest)
            }
        };
        let base = ["dir/a", "file", "other"];
        let clutter = [&base[..], &["dir/.duet-stage-1/a", "dir/b.tmp", "x.tmp"]].concat();
        let elsewhere = [&base[..], &["another"]].concat();

        let (scope, full) = digests(false, &base, "dir").await;
        assert_eq!(scope, baseline::digest(&listed(&["dir/a"])));
        assert_eq!(full, None);
        assert_eq!(digests(false, &clutter, "dir").await.0, scope);
        assert_eq!(digests(false, &elsewhere, "dir").await.0, scope);
        assert_ne!(digests(false, &["file", "other"], "dir").await.0, scope);

        // On request, there is one about everything else, too.
        let (scope, full) = digests(true, &base, "dir").await;
        assert!(full.is_some());
        assert_eq!(digests(true, &clutter, "dir").await, (scope, full));
        let (same, other) = digests(true, &elsewhere, "dir").await;
        assert_eq!(same, scope);
        assert_ne!(other, full);
        assert_eq!(digests(true, &base, "").await, (full.unwrap(), full));
        assert_eq!(digests(true, &clutter, "").await, (full.unwrap(), full));
    }

    #[tokio::test]
    async fn newly_excluded_entries_leave_the_baseline() {
        let baseline = Baseline::new(b"contents").await;
        for name in ["ignored.tmp", "private", "temporary"] {
            std::fs::write(baseline.base.join(name), name).unwrap();
        }
        let root = SyncRoot::open(&baseline.base).unwrap();
        let mut entries = baseline.context().await.current;
        hash_manifest(&root, &mut entries).await.unwrap();
        save_entries(&baseline.state, &entries).unwrap();
        baseline.date_snapshot(3600);
        assert!(!baseline.context().await.needs_save);
        // This one is not even there anymore.
        std::fs::remove_file(baseline.base.join("private")).unwrap();

        let include = crate::scan::location::Location::Include(PathBuf::new());
        let exclude = crate::scan::location::Location::Exclude(PathBuf::from("private"));
        let scan = |scope: scan::ScanScope, ignore: Vec<String>| {
            let locations = vec![include.clone(), exclude.clone()];
            let (root, state) = (root.clone(), baseline.state.clone());
            async move {
                let context = old_and_changes_since(
                    i64::MAX,
                    &root,
                    &scope,
                    &locations,
                    &ignore,
                    &state,
                    BaselineUse::Compare,
                    false,
                )
                .await
                .unwrap();
                let listed: Vec<_> = context
                    .all_old
                    .iter()
                    .map(|entry| entry.path().display().to_string())
                    .collect();
                assert!(context.changes.is_empty(), "{:?}", context.changes);
                (listed, context.tracked.files, context.needs_save)
            }
        };
        let ignore = vec!["*.tmp".to_string()];
        let names = |names: &[&str]| names.iter().map(ToString::to_string).collect::<Vec<_>>();

        let everything = scan(scan::ScanScope::default(), ignore.clone()).await;
        assert_eq!(everything, (names(&["file", "temporary"]), 2, true));
        // What only this sync leaves out stays, whatever the rules say about it.
        let excludes = vec![PathBuf::from("temporary"), PathBuf::from("private")];
        let excluded = scan(
            scan::ScanScope::new(PathBuf::new(), excludes),
            ignore.clone(),
        )
        .await;
        let expected = names(&["file", "private", "temporary"]);
        assert_eq!(excluded, (expected, 1, true));
        let restricted = scan::ScanScope::new(PathBuf::from("file"), Vec::new());
        let (listed, tracked, needs_save) = scan(restricted, ignore).await;
        assert_eq!((listed.len(), tracked, needs_save), (4, 1, false));
    }
}
