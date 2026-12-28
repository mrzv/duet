use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::PathBuf;

use crate::journal::{self, journal_path};
use crate::recovery;
use crate::root::SyncRoot;
use crate::sync::apply::assign_local_result;
use crate::sync::capacity::staging_filesystem_info;
use crate::sync::output::{FilePublicationBatch, OutputBatchConfig};
use crate::sync::plan::{StagingPolicy, StagingReserve};
use crate::sync::removal::ApplyOptions;
use crate::sync::staging::StagingArea;
use crate::sync::stream::{DetailFrame, DetailPayload};
use crate::sync::testing::{
    assert_matches_disk, journal_of, marker_staged_paths, metadata_change, mode,
    prepared_added_file, prepared_test_output, stage_directories, start_attempt, stream_file,
    synced_existing_file_entry, test_applier, test_file_entry, test_staging, NoopSyncWorker,
    TEST_ATTEMPT_ID,
};
use crate::sync::validate::validate_staged_structure;
use crate::sync::verify::tests::TARGET_HASHES;
use crate::sync::verify::SETTLED_AFTER;

use super::*;

fn stream_diff(applier: &mut DetailApplier, action_index: usize, contents: &[u8]) -> Result<()> {
    let payloads = [
        DetailPayload::DiffBegin,
        DetailPayload::DiffBytes(contents.to_vec()),
        DetailPayload::DiffEnd,
    ];
    for payload in IntoIterator::into_iter(payloads) {
        applier.apply_frame(DetailFrame {
            action_index: action_index as u32,
            payload,
        })?;
    }
    Ok(())
}

#[test]
fn staged_manifest_merge_preserves_mixed_linear_semantics() {
    let old = IntoIterator::into_iter(["a", "b", "d", "f", "h", "z"])
        .map(|path| test_file_entry(path, path.as_bytes()))
        .collect::<Vec<_>>();
    let local_c = test_file_entry("c", b"local-c");
    let remote_d = test_file_entry("d", b"remote-d");
    let identical_e = test_file_entry("e", b"identical-e");
    let local_h = test_file_entry("h", b"local-h");
    let actions = vec![
        Action::Local(Change::Removed(old[1].clone())),
        Action::Local(Change::Added(local_c.clone())),
        Action::Remote(Change::Modified(old[2].clone(), remote_d.clone())),
        Action::Identical(
            Change::Added(identical_e.clone()),
            Change::Added(identical_e.clone()),
        ),
        Action::Conflict(
            Change::Modified(old[3].clone(), test_file_entry("f", b"left")),
            Change::Modified(old[3].clone(), test_file_entry("f", b"right")),
        ),
        Action::Remote(Change::Removed(test_file_entry("g", b"gone"))),
        Action::Local(Change::Modified(old[4].clone(), local_h.clone())),
    ];
    validate_staged_structure(&actions, &old).unwrap();
    let mut results = vec![None; actions.len()];
    results[1] = Some(local_c);
    results[6] = Some(local_h);

    let merged = merge_staged_manifest(old, actions, results).unwrap();
    let paths = merged
        .iter()
        .map(|entry| entry.path().to_string_lossy().into_owned())
        .collect::<Vec<_>>();

    assert_eq!(paths, ["a", "c", "d", "e", "f", "h", "z"]);
    assert_eq!(merged[2].checksum(), remote_d.checksum());
}

#[test]
fn staged_manifest_merge_orders_reverse_produced_directory_results_without_sorting() {
    let actions = IntoIterator::into_iter(["a", "b", "c"])
        .map(|path| Action::Local(Change::Added(Entry::test_dir(PathBuf::from(path)))))
        .collect::<Vec<_>>();
    let mut results = vec![None; actions.len()];
    for action_index in (0..actions.len()).rev() {
        assign_local_result(
            &actions,
            &mut results,
            action_index,
            Entry::test_dir(actions[action_index].path().clone()),
        )
        .unwrap();
    }

    let merged = merge_staged_manifest(Vec::new(), actions, results).unwrap();
    assert_eq!(
        merged.iter().map(Entry::path).collect::<Vec<_>>(),
        [Path::new("a"), Path::new("b"), Path::new("c")]
    );
}

#[test]
fn staged_manifest_merge_scales_linearly_over_untouched_entries() {
    let old = (0..50_000)
        .map(|index| test_file_entry(&format!("entry-{index:05}"), b"x"))
        .collect::<Vec<_>>();

    let merged = merge_staged_manifest(old, Vec::new(), Vec::new()).unwrap();

    assert_eq!(merged.len(), 50_000);
    assert_eq!(merged[0].path(), Path::new("entry-00000"));
    assert_eq!(merged[49_999].path(), Path::new("entry-49999"));
}

#[test]
fn staged_commit_revalidates_target_after_explicit_validation() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let actions = vec![Action::Local(Change::Added(test_file_entry(
        "file", b"new",
    )))];
    let mut applier = test_applier(base.clone(), actions, Vec::new(), None);
    stream_file(&mut applier, 0, b"new").unwrap();
    let mut prepared = applier.prepare().unwrap();
    prepared.validate_commit().unwrap();
    fs::write(base.join("file"), b"race").unwrap();

    let error = prepared.commit_entries().unwrap_err();

    assert!(error
        .to_string()
        .contains("appeared after staged preparation"));
    assert_eq!(fs::read(base.join("file")).unwrap(), b"race");
}

#[test]
fn receipted_commit_still_full_hashes_existing_targets() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let old = synced_existing_file_entry(&base, "file", b"original");
    let mut new = old.clone();
    new.set_mode(0o100600);
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    let applier = test_applier(base.clone(), actions, vec![old], None);
    let mut prepared = applier.prepare().unwrap();
    prepared.validate_commit().unwrap();

    fs::write(base.join("file"), b"mutation").unwrap();
    let error = prepared.commit_entries().unwrap_err();

    assert!(error.to_string().contains("digest mismatch"), "{:#}", error);
    assert_eq!(fs::read(base.join("file")).unwrap(), b"mutation");
}

#[test]
fn full_staged_validation_returns_stable_fingerprint() {
    let dir = tempfile::tempdir().unwrap();
    let prepared = prepared_added_file(dir.path(), "file", b"contents");
    let output = prepared.inner.prepared_outputs[0].as_ref().unwrap();

    let before = output
        .output
        .verify_prepared_contents(&output.final_entry)
        .unwrap();
    let after = output
        .output
        .verify_prepared_contents(&output.final_entry)
        .unwrap();

    assert_eq!(before, after);
}

#[test]
fn receipt_skips_only_commit_start_staged_hash() {
    let dir = tempfile::tempdir().unwrap();
    let mut prepared = prepared_added_file(dir.path(), "file", b"contents");
    let hash_count = Arc::clone(&prepared.validation_hash_count);

    prepared.validate_commit().unwrap();
    assert_eq!(hash_count.load(AtomicOrdering::SeqCst), 1);
    prepared.commit_entries().unwrap();

    assert_eq!(hash_count.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"contents");
}

#[test]
fn invalid_receipt_generation_falls_back_to_full_validation() {
    let dir = tempfile::tempdir().unwrap();
    let mut prepared = prepared_added_file(dir.path(), "file", b"contents");
    let hash_count = Arc::clone(&prepared.validation_hash_count);
    prepared.validate_commit().unwrap();
    prepared.validation_receipt.as_mut().unwrap().generation += 1;

    prepared.commit_entries().unwrap();

    assert_eq!(hash_count.load(AtomicOrdering::SeqCst), 2);
    assert_eq!(fs::read(dir.path().join("file")).unwrap(), b"contents");
}

#[test]
fn failed_receipted_validation_clears_previous_generation() {
    let dir = tempfile::tempdir().unwrap();
    let mut prepared = prepared_added_file(dir.path(), "file", b"contents");
    let hash_count = Arc::clone(&prepared.validation_hash_count);

    prepared.validate_commit().unwrap();
    let first_generation = prepared.validation_receipt.as_ref().unwrap().generation;
    prepared.validate_commit().unwrap();
    let second_generation = prepared.validation_receipt.as_ref().unwrap().generation;
    assert!(second_generation > first_generation);

    fs::write(dir.path().join("file"), b"race").unwrap();
    assert!(prepared.validate_commit().is_err());
    assert!(prepared.validation_receipt.is_none());
    fs::remove_file(dir.path().join("file")).unwrap();

    prepared.commit_entries().unwrap();
    assert_eq!(hash_count.load(AtomicOrdering::SeqCst), 4);
}

#[test]
fn receipt_rejects_same_inode_same_size_mutation_with_restored_mtime() {
    let dir = tempfile::tempdir().unwrap();
    let mut prepared = prepared_added_file(dir.path(), "file", b"contents");
    let output_path = prepared.inner.prepared_outputs[0]
        .as_ref()
        .unwrap()
        .output
        .temp_path
        .clone();
    prepared.validate_commit().unwrap();
    let metadata = fs::metadata(&output_path).unwrap();
    let mtime = filetime::FileTime::from_unix_time(metadata.mtime(), metadata.mtime_nsec() as u32);

    fs::write(&output_path, b"mutated!").unwrap();
    filetime::set_file_mtime(&output_path, mtime).unwrap();
    let error = prepared.commit_entries().unwrap_err();

    assert!(
        error.to_string().contains("changed after validation"),
        "{:#}",
        error
    );
    assert!(!dir.path().join("file").exists());
}

#[test]
fn receipt_rejects_staged_path_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let mut prepared = prepared_added_file(dir.path(), "file", b"contents");
    let output_path = prepared.inner.prepared_outputs[0]
        .as_ref()
        .unwrap()
        .output
        .temp_path
        .clone();
    prepared.validate_commit().unwrap();

    fs::remove_file(&output_path).unwrap();
    fs::write(&output_path, b"contents").unwrap();
    let error = prepared.commit_entries().unwrap_err();

    assert!(
        error.to_string().contains("prepared output file")
            || error.to_string().contains("changed after validation"),
        "{:#}",
        error
    );
    assert!(!dir.path().join("file").exists());
}

#[test]
fn publication_hash_catches_mutation_after_receipt_check() {
    let dir = tempfile::tempdir().unwrap();
    let mut prepared = prepared_added_file(dir.path(), "file", b"contents");
    let output_path = prepared.inner.prepared_outputs[0]
        .as_ref()
        .unwrap()
        .output
        .temp_path
        .clone();
    prepared.validate_commit().unwrap();
    prepared.after_receipt_check_hook = Some(Arc::new(move || {
        fs::write(&output_path, b"mutated!").unwrap();
    }));

    let error = prepared.commit_entries().unwrap_err();

    assert!(error.to_string().contains("digest mismatch"), "{:#}", error);
    assert!(!dir.path().join("file").exists());
}

/// Validate the replacement, the removal, and a metadata change of a file.
fn validated_targets(base: &Path, settle: bool) -> PreparedApply {
    let old = |name: &str| synced_existing_file_entry(base, name, b"old");
    let (changed, replaced, removed) = (old("changed"), old("replaced"), old("removed"));
    let mut private = changed.clone();
    private.set_mode(0o100600);
    let new = test_file_entry("replaced", b"new");
    let actions = vec![
        Action::Local(Change::Modified(changed.clone(), private)),
        Action::Local(Change::Removed(removed.clone())),
        Action::Local(Change::Modified(replaced.clone(), new)),
    ];
    if settle {
        thread::sleep(SETTLED_AFTER + Duration::from_millis(100));
    }
    let all_old = vec![changed, removed, replaced];
    let mut applier = test_applier(base.to_path_buf(), actions, all_old, None);
    stream_diff(&mut applier, 2, b"new").unwrap();
    let mut prepared = applier.prepare().unwrap();
    TARGET_HASHES.with(|hashes| hashes.set(0));
    prepared.validate_commit().unwrap();
    assert_eq!(TARGET_HASHES.with(|hashes| hashes.get()), 3);
    prepared
}

#[test]
fn unchanged_targets_are_hashed_once() {
    for (settle, hashes) in [(true, 3), (false, 9)] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path();
        let prepared = validated_targets(base, settle);

        prepared.commit_entries().unwrap();

        assert_eq!(TARGET_HASHES.with(|hashes| hashes.get()), hashes);
        assert_eq!(fs::read(base.join("replaced")).unwrap(), b"new");
        assert_eq!(mode(&base.join("changed")), 0o600);
        assert!(!base.join("removed").exists());
    }
}

#[test]
fn targets_that_changed_after_validation_are_hashed_again() {
    for name in ["changed", "removed", "replaced"] {
        for contents in [b"bad", b"old"] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            let prepared = validated_targets(dir.path(), true);
            let mtime =
                filetime::FileTime::from_last_modification_time(&fs::metadata(&path).unwrap());
            fs::write(&path, contents).unwrap();
            filetime::set_file_mtime(&path, mtime).unwrap();

            let result = prepared.commit_entries();

            let unchanged = contents == b"old";
            assert_eq!(result.is_ok(), unchanged, "{}", name);
            if !unchanged {
                let error = format!("{:#}", result.unwrap_err());
                assert!(error.contains("staged commit target"), "{}", error);
                assert_eq!(fs::read(&path).unwrap(), contents);
            }
        }
    }
}

#[test]
fn targets_that_change_during_the_commit_are_hashed_again() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("replaced");
    let mut prepared = validated_targets(dir.path(), true);
    let mtime = filetime::FileTime::from_last_modification_time(&fs::metadata(&path).unwrap());
    prepared.after_namespace_mutation_hook = Some({
        let path = path.clone();
        Arc::new(move |_| {
            fs::write(&path, b"bad")?;
            Ok(filetime::set_file_mtime(&path, mtime)?)
        })
    });

    let error = format!("{:#}", prepared.commit_entries().unwrap_err());

    assert!(error.contains("rename target"), "{}", error);
    assert_eq!(fs::read(&path).unwrap(), b"bad");
}

struct TestPreparedOutputValidator {
    failures: HashSet<usize>,
    panic_at: Option<usize>,
    delay: Duration,
    active: AtomicUsize,
    max_active: AtomicUsize,
}

impl PreparedOutputValidator for TestPreparedOutputValidator {
    fn validate(&self, action_index: usize, output: &PreparedOutput) -> Result<FileFingerprint> {
        if self.panic_at == Some(action_index) {
            panic!("injected validation panic");
        }
        let active = self.active.fetch_add(1, AtomicOrdering::SeqCst) + 1;
        self.max_active.fetch_max(active, AtomicOrdering::SeqCst);
        thread::sleep(self.delay);
        self.active.fetch_sub(1, AtomicOrdering::SeqCst);
        if self.failures.contains(&action_index) {
            Err(eyre!("validation failed at action {}", action_index))
        } else {
            let metadata = fs::metadata(&output.output.temp_path).unwrap();
            Ok(FileFingerprint::from_metadata(&metadata))
        }
    }
}

fn test_validator(failures: &[usize], panic_at: Option<usize>) -> TestPreparedOutputValidator {
    TestPreparedOutputValidator {
        failures: failures.iter().copied().collect(),
        panic_at,
        delay: Duration::from_millis(25),
        active: AtomicUsize::new(0),
        max_active: AtomicUsize::new(0),
    }
}

fn validation_test_outputs(
    base: &Path,
    staging: &StagingArea,
    count: usize,
) -> Vec<Option<PreparedOutput>> {
    (0..count)
        .map(|index| {
            let path = format!("{index}.txt");
            let contents = path.as_bytes();
            let entry = test_file_entry(&path, contents);
            Some(prepared_test_output(base, staging, &entry, contents))
        })
        .collect()
}

#[test]
fn validation_worker_configuration_is_bounded_and_normalized() {
    assert_eq!(validation_worker_limit_from(None, 8, 8), 8);
    assert_eq!(validation_worker_limit_from(Some("0"), 8, 8), 8);
    assert_eq!(validation_worker_limit_from(Some("invalid"), 8, 8), 8);
    assert_eq!(validation_worker_limit_from(Some("1000"), 4, 8), 4);
    assert_eq!(validation_worker_limit_from(Some("1000"), 100, 3), 3);
    assert_eq!(validation_worker_limit_from(Some("1000"), 100, 100), 16);
    assert_eq!(validation_worker_limit_from(Some("2"), 0, 0), 1);
}

#[test]
fn final_metadata_workers_respect_the_descriptor_limit() {
    assert_eq!(final_metadata_worker_limit(8, 960), 8);
    assert_eq!(final_metadata_worker_limit(64, 5), 5);
    assert_eq!(final_metadata_worker_limit(8, 0), 1);
    assert_eq!(final_metadata_worker_limit(0, 8), 1);
}

#[test]
fn prepared_output_validation_workers_overlap() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let outputs = validation_test_outputs(dir.path(), &staging, 4);
    let mut validator = test_validator(&[], None);
    // Long enough for another worker to start on a busy machine.
    validator.delay = Duration::from_millis(250);

    validate_prepared_outputs(&outputs, 4, &validator).unwrap();

    assert!(validator.max_active.load(AtomicOrdering::SeqCst) > 1);
}

#[test]
fn prepared_output_validation_reports_lowest_action_failure() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let outputs = validation_test_outputs(dir.path(), &staging, 4);
    let validator = test_validator(&[1, 3], None);

    let error = validate_prepared_outputs(&outputs, 4, &validator).unwrap_err();

    assert!(error.to_string().contains("action 1"), "{}", error);
}

#[test]
fn prepared_output_validation_converts_worker_panic() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let outputs = validation_test_outputs(dir.path(), &staging, 2);
    let validator = test_validator(&[], Some(0));

    let error = validate_prepared_outputs(&outputs, 2, &validator).unwrap_err();

    assert!(
        error.to_string().contains("panicked for action 0"),
        "{}",
        error
    );
    assert!(
        error.to_string().contains("injected validation panic"),
        "{}",
        error
    );
}

#[test]
fn prepared_output_validation_converts_worker_spawn_failure() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let outputs = validation_test_outputs(dir.path(), &staging, 1);
    let validator = test_validator(&[], None);

    let error = validate_prepared_outputs_with_spawn_failure(
        &outputs,
        1,
        &validator,
        Some(io::ErrorKind::WouldBlock),
    )
    .unwrap_err();

    assert!(
        error
            .to_string()
            .contains("unable to create prepared output validation worker"),
        "{}",
        error
    );
}

#[test]
fn staged_multi_batch_abort_cleans_exact_marker_entries() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let actions = IntoIterator::into_iter([b"a".as_slice(), b"b", b"c"])
        .enumerate()
        .map(|(index, contents)| {
            Action::Local(Change::Added(test_file_entry(
                &format!("{index}.txt"),
                contents,
            )))
        })
        .collect::<Vec<_>>();
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
    applier.output_batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 1,
            max_bytes: 1024,
            workers: 1,
        },
        Arc::new(NoopSyncWorker),
    );
    for (index, contents) in IntoIterator::into_iter([b"a".as_slice(), b"b", b"c"]).enumerate() {
        stream_file(&mut applier, index, contents).unwrap();
    }
    let prepared = applier.prepare().unwrap();
    assert_eq!(journal_of(&state).stage_entries.len(), 3);

    prepared.abort().unwrap();

    assert!(!journal_path(&state).unwrap().exists());
    assert!(stage_directories(&base).is_empty());
}

#[test]
fn attempts_without_staged_files_can_be_aborted() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    start_attempt(&state, &base, &[], "attempt-1");
    let applier = test_applier(base, Vec::new(), Vec::new(), Some(state.clone()));

    let prepared = applier.prepare().unwrap();

    assert_eq!(journal_of(&state).phase, Phase::Prepared);
    prepared.abort().unwrap();
}

#[test]
fn staged_prepare_mutates_no_targets_and_commit_applies_the_plan() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let removed = synced_existing_file_entry(&base, "z-remove.txt", b"old");
    let added_dir = Entry::test_dir(PathBuf::from("a-dir"));
    let added_file = test_file_entry("b-file.txt", b"new");
    let added_link = Entry::test_symlink(PathBuf::from("c-link"), PathBuf::from("b-file.txt"));
    let actions = vec![
        Action::Local(Change::Added(added_dir)),
        Action::Local(Change::Added(added_file)),
        Action::Local(Change::Added(added_link)),
        Action::Local(Change::Removed(removed.clone())),
    ];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base.clone(), actions, vec![removed], Some(state.clone()));

    stream_file(&mut applier, 1, b"new").unwrap();
    let (prepared, prepare_profile) = applier.finish_preparation().unwrap();

    assert_eq!(prepared.report().prepared_file_count, 1);
    assert!(!base.join("a-dir").exists());
    assert!(!base.join("b-file.txt").exists());
    assert!(!base.join("c-link").exists());
    assert_eq!(fs::read(base.join("z-remove.txt")).unwrap(), b"old");
    assert_eq!(journal_of(&state).phase, Phase::Prepared);
    assert!(prepare_profile.preparing_to_prepared_us > 0);

    let (entries, profile) = prepared.commit().unwrap();
    assert!(profile.committed_marker_transition_us > 0);
    assert!(base.join("a-dir").is_dir());
    assert_eq!(fs::read(base.join("b-file.txt")).unwrap(), b"new");
    assert_eq!(
        fs::read_link(base.join("c-link")).unwrap(),
        Path::new("b-file.txt")
    );
    assert!(!base.join("z-remove.txt").exists());
    assert_eq!(entries.len(), 3);
    for entry in &entries {
        assert_matches_disk(&base, entry);
    }
    assert_eq!(journal_of(&state).phase, Phase::Committed);
    let state_save_profile = journal::start_state_save(&state, "attempt-1").unwrap();
    assert_eq!(journal_of(&state).phase, Phase::StateSave);
    assert!(state_save_profile.committed_to_state_save_us > 0);
    let finish_profile = journal::finish(&state, "attempt-1").unwrap();
    assert!(finish_profile.state_save_to_finished_us > 0);
    assert!(finish_profile.marker_unlink_us > 0);
    assert!(finish_profile.marker_parent_sync_us > 0);
    assert!(!journal_path(&state).unwrap().exists());
}

#[test]
fn staged_commit_validation_rechecks_reserve_after_preparation() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let actions = vec![Action::Local(Change::Added(test_file_entry(
        "file.txt",
        b"contents",
    )))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base, actions, Vec::new(), Some(state.clone()));
    stream_file(&mut applier, 0, b"contents").unwrap();
    let mut prepared = applier.prepare().unwrap();
    prepared.inner.staging_space_monitor.policy = StagingPolicy {
        limit_bytes: None,
        reserve: StagingReserve::Bytes(u64::MAX),
    };

    let error = prepared.validate_commit().unwrap_err();
    assert!(
        error.to_string().contains("aborted before commit"),
        "{}",
        error
    );
    prepared.abort().unwrap();
    assert!(!journal_path(&state).unwrap().exists());
}

#[test]
fn staged_abort_removes_stage_and_marker_and_checks_attempt_id() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entry = test_file_entry("file.txt", b"contents");
    let actions = vec![Action::Local(Change::Added(entry))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
    stream_file(&mut applier, 0, b"contents").unwrap();
    let prepared = applier.prepare().unwrap();
    let stage = prepared
        .inner
        .staging
        .as_ref()
        .unwrap()
        .path()
        .to_path_buf();

    assert!(recovery::abort(&state, "wrong-attempt").is_err());
    assert!(stage.exists());
    prepared.abort().unwrap();
    assert!(!stage.exists());
    assert!(!journal_path(&state).unwrap().exists());
    assert!(!base.join("file.txt").exists());
}

#[test]
fn staged_abort_cleans_up_below_a_read_only_root() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o555)).unwrap();
    let entry = test_file_entry("file.txt", b"contents");
    let actions = vec![Action::Local(Change::Added(entry))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
    stream_file(&mut applier, 0, b"contents").unwrap();
    applier.prepare().unwrap().abort().unwrap();

    assert_eq!(fs::read_dir(&base).unwrap().count(), 0);
    assert_eq!(mode(&base), 0o555);
    assert!(!journal_path(&state).unwrap().exists());
}

#[test]
fn staged_commit_refuses_hard_links_made_after_preparation() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let actions = vec![Action::Local(metadata_change(base, "file", b"x", 0o600))];
    let original = mode(&base.join("file"));
    let mut prepared = test_applier(base.to_path_buf(), actions, Vec::new(), None)
        .prepare()
        .unwrap();
    assert!(prepared.inner.prepared_outputs[0].is_none());
    prepared.validate_commit().unwrap();
    fs::hard_link(base.join("file"), base.join("alias")).unwrap();

    let error = prepared.commit_entries().unwrap_err();

    assert!(error.to_string().contains("another hard link"), "{}", error);
    assert_eq!(mode(&base.join("alias")), original);
}

#[test]
fn staged_validation_rejects_in_place_output_modification() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entry = test_file_entry("file.txt", b"contents");
    let actions = vec![Action::Local(Change::Added(entry))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base, actions, Vec::new(), Some(state.clone()));
    stream_file(&mut applier, 0, b"contents").unwrap();
    let mut prepared = applier.prepare().unwrap();
    let output = prepared.inner.prepared_outputs[0]
        .as_ref()
        .unwrap()
        .output
        .temp_path
        .clone();

    fs::write(&output, b"mutated!").unwrap();
    let error = prepared.validate_commit().unwrap_err();
    assert!(error.to_string().contains("digest mismatch"), "{}", error);
    prepared.abort().unwrap();
}

#[test]
fn staged_abort_is_idempotent_after_partial_stage_cleanup() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let actions = vec![
        Action::Local(Change::Added(test_file_entry("a.txt", b"a"))),
        Action::Local(Change::Added(test_file_entry("b.txt", b"b"))),
    ];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
    stream_file(&mut applier, 0, b"a").unwrap();
    stream_file(&mut applier, 1, b"b").unwrap();
    let prepared = applier.prepare().unwrap();
    let first_output = prepared.inner.prepared_outputs[0]
        .as_ref()
        .unwrap()
        .output
        .temp_path
        .clone();
    let stage = prepared
        .inner
        .staging
        .as_ref()
        .unwrap()
        .path()
        .to_path_buf();

    fs::remove_file(first_output).unwrap();
    prepared.abort().unwrap();
    assert!(!stage.exists());
    assert!(!journal_path(&state).unwrap().exists());

    let state2 = dir.path().join("profile2.snp");
    let actions = vec![Action::Local(Change::Added(test_file_entry("c.txt", b"c")))];
    start_attempt(&state2, &base, &actions, TEST_ATTEMPT_ID);
    let mut applier = test_applier(base, actions, Vec::new(), Some(state2.clone()));
    stream_file(&mut applier, 0, b"c").unwrap();
    let prepared = applier.prepare().unwrap();
    let output = prepared.inner.prepared_outputs[0]
        .as_ref()
        .unwrap()
        .output
        .temp_path
        .clone();
    let stage = prepared
        .inner
        .staging
        .as_ref()
        .unwrap()
        .path()
        .to_path_buf();
    fs::remove_file(output).unwrap();
    fs::remove_dir(stage).unwrap();

    prepared.abort().unwrap();
    assert!(!journal_path(&state2).unwrap().exists());
}

#[test]
fn staged_cleanup_fails_closed_for_substitution_and_committing_phase() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entry = test_file_entry("file.txt", b"contents");
    let actions = vec![Action::Local(Change::Added(entry))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
    stream_file(&mut applier, 0, b"contents").unwrap();
    let prepared = applier.prepare().unwrap();
    let output = prepared.inner.prepared_outputs[0]
        .as_ref()
        .unwrap()
        .output
        .temp_path
        .clone();
    fs::remove_file(&output).unwrap();
    fs::write(&output, b"substitute").unwrap();
    assert!(recovery::abort(&state, "attempt-1").is_err());
    assert!(journal_path(&state).unwrap().exists());
    drop(prepared);

    let state2 = dir.path().join("profile2.snp");
    start_attempt(&state2, &base, &[], "attempt-2");
    let mut journal = journal::Journal::open(&state2, "attempt-2").unwrap();
    journal.advance(Phase::Preparing).unwrap();
    journal.advance(Phase::Prepared).unwrap();
    assert!(recovery::abort(&state2, "attempt-2").is_err());
    recovery::clear(&state2).unwrap();
    assert!(!journal_path(&state2).unwrap().exists());
}

#[test]
fn dropped_preparing_applier_leaves_marker_owned_stage_for_abort() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entry = test_file_entry("file.txt", b"contents");
    let actions = vec![Action::Local(Change::Added(entry))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileBegin,
        })
        .unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileBytes(b"partial".to_vec()),
        })
        .unwrap();
    let stage = marker_staged_paths(&state).remove(0);

    drop(applier);

    assert!(stage.exists());
    recovery::abort(&state, "attempt-1").unwrap();
    assert!(!journal_path(&state).unwrap().exists());
    assert!(fs::read_dir(&base).unwrap().next().is_none());
}

#[test]
fn nothing_is_applied_to_a_replaced_root() {
    // Before anything is staged, and after everything is.
    for prepare_first in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let (base, moved) = (dir.path().join("base"), dir.path().join("moved"));
        fs::create_dir(&base).unwrap();
        let old = synced_existing_file_entry(&base, "old", b"old");
        let actions = vec![
            Action::Local(Change::Added(test_file_entry("new", b"new"))),
            Action::Local(Change::Removed(old.clone())),
        ];
        let mut applier = test_applier(base.clone(), actions, vec![old], None);
        let replace_root = || {
            fs::rename(&base, &moved).unwrap();
            fs::create_dir(&base).unwrap();
            fs::write(base.join("old"), b"old").unwrap();
        };

        let error = if prepare_first {
            stream_file(&mut applier, 0, b"new").unwrap();
            let prepared = applier.prepare().unwrap();
            replace_root();
            prepared.commit_entries().unwrap_err()
        } else {
            replace_root();
            stream_file(&mut applier, 0, b"new").unwrap_err()
        };

        let error = format!("{:#}", error);
        let expected = ["was replaced during the sync", "no longer refers to"];
        assert!(expected.iter().any(|e| error.contains(e)), "{}", error);
        for root in [&base, &moved] {
            assert_eq!(fs::read(root.join("old")).unwrap(), b"old");
            assert!(!root.join("new").exists());
        }
        assert_eq!(fs::read_dir(&base).unwrap().count(), 1);
    }
}

#[test]
fn a_replaced_root_is_noticed_without_local_changes() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    fs::create_dir(&base).unwrap();
    let sent = synced_existing_file_entry(&base, "sent", b"sent");
    let actions = vec![Action::Remote(Change::Added(sent))];
    let prepared = test_applier(base.clone(), actions, Vec::new(), None)
        .prepare()
        .unwrap();

    fs::rename(&base, dir.path().join("moved")).unwrap();
    fs::create_dir(&base).unwrap();

    // The snapshot would otherwise claim that the new directory has the file.
    let error = prepared.commit_entries().unwrap_err().to_string();
    assert!(error.contains("was replaced during the sync"), "{}", error);
}

#[test]
fn permissions_of_a_replaced_root_do_not_matter() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    fs::create_dir_all(base.join("dir")).unwrap();
    let root = SyncRoot::open(&base).unwrap();
    fs::rename(&base, dir.path().join("moved")).unwrap();
    std::os::unix::fs::symlink("/", &base).unwrap();

    let actions = vec![
        Action::Local(Change::Added(test_file_entry("dir/new", b"new"))),
        Action::Local(Change::Added(test_file_entry("new", b"new"))),
    ];
    let options = ApplyOptions::default();
    crate::sync::preflight::preflight_apply_with_policy(&root, &actions, None, options).unwrap();
    let info = staging_filesystem_info(&root).unwrap();
    assert!(info.total_bytes > 0);
}
