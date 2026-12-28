//! What the tests of several modules share.

use color_eyre::eyre::Result;
use std::fs;
use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

use crate::actions::Action;
use crate::journal::{self, journal_path, Phase};
use crate::recovery;
use crate::root::SyncRoot;
use crate::scan::location::Location;
use crate::scan::{Change, DirEntryWithMeta as Entry};
use crate::sync::apply::DetailApplier;
use crate::sync::capacity::StagingFilesystemInfo;
use crate::sync::change::{applied_change, apply_detail_kind};
use crate::sync::commit::PreparedApply;
use crate::sync::durability::MutationDurabilityLedger;
use crate::sync::metadata::{update_file_meta, update_meta_staged, SYNCED_MODE_MASK};
use crate::sync::output::{OutputPublication, OutputSyncWorker, PreparedOutput, TempOutput};
use crate::sync::plan::{StagingPolicy, StagingReserve};
use crate::sync::removal::{ApplyOptions, ApplyPreflightReport, ScanPolicy};
use crate::sync::staging::StagingArea;
use crate::sync::stream::{DetailFrame, DetailPayload};
use crate::sync::verify::content_digest;

pub(super) const TEST_ATTEMPT_ID: &str = "attempt-1";

/// Contains the temporary directories of all tests.
pub(super) fn test_root() -> SyncRoot {
    SyncRoot::open(&std::env::temp_dir()).unwrap()
}

pub(super) fn test_ledger() -> MutationDurabilityLedger {
    MutationDurabilityLedger::new(test_root())
}

pub(super) fn test_staging(base: &Path) -> Result<StagingArea> {
    StagingArea::new(&SyncRoot::open(base)?, None)
}

pub(super) fn update_meta(path: &Path, entry: &Entry) -> Result<Entry> {
    update_meta_staged(path, entry, &mut test_ledger())
}

/// A state path for tests that do not look at the recovery marker.
pub(super) fn test_state_path() -> PathBuf {
    thread_local! {
        static DIRECTORY: tempfile::TempDir = tempfile::tempdir().unwrap();
    }
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    let name = format!("{}.snp", NEXT.fetch_add(1, AtomicOrdering::Relaxed));
    DIRECTORY.with(|directory| directory.path().join(name))
}

/// An applier for an attempt that the test started, or for one of its own.
pub(super) fn start_attempt(state: &Path, base: &Path, actions: &[Action], attempt_id: &str) {
    journal::create_for_test(state, base, actions, attempt_id, Phase::Preparing);
}

pub(super) fn start_test_attempt(state: &Path, base: &Path, actions: &[Action]) {
    start_attempt(state, base, actions, TEST_ATTEMPT_ID);
}

pub(super) fn journal_of(state: &Path) -> journal::Contents {
    journal::read(&journal_path(state).unwrap()).unwrap()
}

pub(super) fn test_applier(
    base: PathBuf,
    actions: Vec<Action>,
    all_old: Vec<Entry>,
    attempt_state: Option<PathBuf>,
) -> DetailApplier {
    test_applier_with_policy(
        base,
        actions,
        all_old,
        attempt_state,
        None,
        ApplyOptions::default(),
    )
}

pub(super) fn test_applier_with_policy(
    base: PathBuf,
    actions: Vec<Action>,
    all_old: Vec<Entry>,
    attempt_state: Option<PathBuf>,
    scan_policy: Option<ScanPolicy>,
    apply_options: ApplyOptions,
) -> DetailApplier {
    let attempt_state = attempt_state.unwrap_or_else(|| {
        let state = test_state_path();
        start_test_attempt(&state, &base, &actions);
        state
    });
    let planned_hard_links = actions.iter().map(|action| action.path().clone()).collect();
    DetailApplier::new(
        SyncRoot::open(&base).unwrap(),
        actions,
        all_old,
        attempt_state,
        TEST_ATTEMPT_ID.to_string(),
        scan_policy,
        apply_options,
        StagingPolicy {
            limit_bytes: None,
            reserve: StagingReserve::Bytes(0),
        },
        planned_hard_links,
    )
}

pub(super) fn preflight_apply_with_policy(
    base: &Path,
    actions: &Vec<Action>,
    scan_policy: Option<&ScanPolicy>,
    apply_options: ApplyOptions,
) -> Result<()> {
    let root = SyncRoot::open(base)?;
    super::preflight_apply_with_policy(&root, actions, scan_policy, apply_options)
}

pub(super) fn preflight_apply_report(
    base: &Path,
    actions: &Vec<Action>,
    scan_policy: Option<&ScanPolicy>,
    apply_options: ApplyOptions,
) -> Result<ApplyPreflightReport> {
    let root = SyncRoot::open(base)?;
    super::preflight_apply_report(&root, actions, scan_policy, apply_options)
}

impl DetailApplier {
    pub(super) fn prepare(self) -> Result<PreparedApply> {
        self.finish_preparation().map(|(prepared, _)| prepared)
    }

    pub(super) fn finish(self) -> Result<Vec<Entry>> {
        self.prepare()?.commit_entries()
    }
}

impl PreparedApply {
    pub(super) fn commit_entries(self) -> Result<Vec<Entry>> {
        self.commit().map(|(entries, _)| entries)
    }

    pub(super) fn abort(self) -> Result<()> {
        let journal = self.inner.journal.clone();
        let attempt_id = self.inner.attempt_id.clone();
        drop(self);
        recovery::abort(journal.state(), &attempt_id)
    }
}

impl TempOutput {
    pub(super) fn finish(self, entry: &Entry) -> Result<Entry> {
        let description = "rename target";
        let prepared = self.prepare(
            entry,
            OutputPublication::NoReplace {
                description: description.to_string(),
            },
        )?;
        prepared.output.sync_all()?;
        prepared.output.publish_without_replacing(
            prepared.final_entry,
            description,
            &mut test_ledger(),
            || Ok(()),
        )
    }
}

impl StagingArea {
    pub(super) fn finish(self) -> Result<()> {
        self.finish_staged(&mut test_ledger())
    }
}

/// What the other side sends for one action.
pub(super) enum TestDetail {
    Contents(&'static [u8]),
    /// A diff without anything to copy from the old file.
    Diff(&'static [u8]),
}

pub(super) fn apply_details_with_policy(
    base: &Path,
    actions: &[Action],
    details: &[TestDetail],
    all_old: &mut Vec<Entry>,
    scan_policy: Option<&ScanPolicy>,
    apply_options: ApplyOptions,
) -> Result<()> {
    let mut applier = test_applier_with_policy(
        base.to_path_buf(),
        actions.to_vec(),
        all_old.clone(),
        None,
        scan_policy.cloned(),
        apply_options,
    );
    let indices = (0..actions.len()).filter(|index| {
        applied_change(&actions[*index]).is_some() && apply_detail_kind(&actions[*index]).is_some()
    });
    let indices = indices.collect::<Vec<_>>();
    assert_eq!(indices.len(), details.len());
    for (index, detail) in indices.into_iter().zip(details) {
        match detail {
            TestDetail::Contents(contents) => stream_file(&mut applier, index, contents)?,
            TestDetail::Diff(contents) => stream_literal_diff(&mut applier, index, contents)?,
        }
    }
    *all_old = applier.finish()?;
    Ok(())
}

pub(super) fn stream_literal_diff(
    applier: &mut DetailApplier,
    action_index: usize,
    contents: &[u8],
) -> Result<()> {
    for payload in [
        DetailPayload::DiffBegin,
        DetailPayload::DiffBytes(contents.to_vec()),
        DetailPayload::DiffEnd,
    ] {
        applier.apply_frame(DetailFrame {
            action_index: action_index as u32,
            payload,
        })?;
    }
    Ok(())
}

pub(super) fn preflight_apply(base: &PathBuf, actions: &Vec<Action>) -> Result<()> {
    preflight_apply_with_policy(base, actions, None, ApplyOptions::default())
}

pub(super) fn filesystem_info(total_bytes: u64, available_bytes: u64) -> StagingFilesystemInfo {
    StagingFilesystemInfo {
        total_bytes,
        available_bytes,
        available_inodes: 0,
        block_size: 4096,
        cow_clone_supported: false,
    }
}

pub(super) fn test_file_entry(path: &str, contents: &[u8]) -> Entry {
    let mut entry = Entry::test_file_with_size(
        PathBuf::from(path),
        contents.len() as u64,
        adler32::adler32(contents).unwrap(),
    );
    entry.set_digest(Some(content_digest(contents)));
    entry
}

pub(super) fn test_file_entry_with_mode(path: &str, contents: &[u8], mode: u32) -> Entry {
    let mut entry = test_file_entry(path, contents);
    entry.set_mode(mode);
    entry
}

pub(super) fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & SYNCED_MODE_MASK
}

/// The staging directory that the journal names, if any.
pub(super) fn marker_staged_paths(state: &Path) -> Vec<PathBuf> {
    let journal = journal_of(state);
    let stage = journal.stage_name.as_ref();
    stage
        .map(|stage| journal.root.join(stage))
        .into_iter()
        .collect()
}

pub(super) fn stage_directories(base: &Path) -> Vec<PathBuf> {
    fs::read_dir(base)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(".duet-stage-")
        })
        .collect()
}

/// Check an applied entry against the disk. Another process may have edited a
/// file before its final identity could be read, so files must not record it.
pub(super) fn assert_matches_disk(base: &Path, entry: &Entry) {
    let metadata = fs::symlink_metadata(base.join(entry.path())).unwrap();
    let mut expected = entry.clone();
    expected.set_disk_identity(&metadata);
    assert_eq!(entry.has_precise_identity(), !entry.is_file());
    assert_eq!(entry.mtime(), metadata.mtime());
    if entry.is_file() {
        assert_eq!(entry.ino(), metadata.ino());
    } else {
        assert!(
            entry.same_disk_identity(&expected),
            "recorded {:?}, but disk has {:?}",
            entry,
            expected
        );
    }
}

/// Record an entry in a snapshot saved long after it was applied, then scan.
pub(super) async fn changes_after_delayed_save(base: &PathBuf, entry: Entry) -> Vec<Change> {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    crate::state::save_entries(&state, &vec![entry]).unwrap();
    let later = crate::state::unix_seconds() + 3600;
    filetime::set_file_mtime(&state, filetime::FileTime::from_unix_time(later, 0)).unwrap();
    crate::state::old_and_changes(
        &SyncRoot::open(base).unwrap(),
        &crate::scan::ScanScope::default(),
        &vec![Location::Include(PathBuf::new())],
        &Vec::new(),
        &state,
        crate::baseline::BaselineUse::Compare,
        false,
    )
    .await
    .unwrap()
    .changes
}

pub(super) fn synced_existing_file_entry(base: &Path, path: &str, contents: &[u8]) -> Entry {
    let filename = base.join(path);
    fs::write(&filename, contents).unwrap();
    let root = SyncRoot::open(base).unwrap();
    update_file_meta(&root, &filename, &test_file_entry(path, contents)).unwrap()
}

pub(super) fn synced_existing_dir_entry(base: &Path, path: &str) -> Entry {
    let mut ledger = MutationDurabilityLedger::new(SyncRoot::open(base).unwrap());
    let entry = Entry::test_dir(PathBuf::from(path));
    update_meta_staged(&base.join(path), &entry, &mut ledger).unwrap()
}

pub(super) fn stream_file(
    applier: &mut DetailApplier,
    action_index: usize,
    contents: &[u8],
) -> Result<()> {
    applier.apply_frame(DetailFrame {
        action_index: action_index as u32,
        payload: DetailPayload::FileBegin,
    })?;
    applier.apply_frame(DetailFrame {
        action_index: action_index as u32,
        payload: DetailPayload::FileBytes(contents.to_vec()),
    })?;
    applier.apply_frame(DetailFrame {
        action_index: action_index as u32,
        payload: DetailPayload::FileEnd,
    })
}

pub(super) fn prepared_added_file(base: &Path, path: &str, contents: &[u8]) -> PreparedApply {
    let actions = vec![Action::Local(Change::Added(test_file_entry(
        path, contents,
    )))];
    let mut applier = test_applier(base.to_path_buf(), actions, Vec::new(), None);
    stream_file(&mut applier, 0, contents).unwrap();
    applier.prepare().unwrap()
}

pub(super) fn prepared_test_output(
    base: &Path,
    staging: &StagingArea,
    entry: &Entry,
    contents: &[u8],
) -> PreparedOutput {
    let mut output = TempOutput::new(base.join(entry.path()), staging.shared()).unwrap();
    output.file.as_mut().unwrap().write_all(contents).unwrap();
    output.verify_contents(entry, "test output").unwrap();
    output
        .prepare(
            entry,
            OutputPublication::NoReplace {
                description: "test target".to_string(),
            },
        )
        .unwrap()
}

pub(super) struct NoopSyncWorker;

impl OutputSyncWorker for NoopSyncWorker {
    fn sync(&self, _batch_index: usize, _output: &TempOutput) -> io::Result<()> {
        Ok(())
    }
}

pub(super) fn metadata_change(base: &Path, path: &str, contents: &[u8], mode: u32) -> Change {
    let old = synced_existing_file_entry(base, path, contents);
    let mut new = old.clone();
    new.set_mode(libc::S_IFREG as u32 | mode);
    Change::Modified(old, new)
}

/// A sync root whose `dir` leads to a directory outside of it with one `file`.
pub(super) fn root_with_an_escape() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let (base, outside) = (dir.path().join("base"), dir.path().join("outside"));
    fs::create_dir(&base).unwrap();
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), b"private").unwrap();
    std::os::unix::fs::symlink(&outside, base.join("dir")).unwrap();
    (dir, base, outside)
}
