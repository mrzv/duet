use std::io::{Read, Seek, SeekFrom};
use std::os::unix::ffi::OsStrExt;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::actions::Action;
use crate::journal::{journal_path, Phase};
use crate::recovery;
use crate::scan::Change;
use crate::sync::commit::{validate_prepared_outputs, FinalMetadataSyncer};
use crate::sync::metadata::SYNCED_MODE_MASK;
use crate::sync::stream::{DetailFrame, DetailPayload};
use crate::sync::testing::{
    changes_after_delayed_save, journal_of, mode, prepared_test_output, start_attempt,
    start_test_attempt, stream_file, synced_existing_file_entry, test_applier, test_file_entry,
    test_file_entry_with_mode, test_ledger, test_root, test_staging, NoopSyncWorker,
};
use crate::sync::verify::content_digest_reader;

use super::*;

#[tokio::test]
async fn edits_racing_publication_are_found_despite_delayed_snapshot() {
    let edits: [(&str, fn(&Path), bool); 3] = [
        ("none", |_| {}, false),
        (
            "same size and mtime",
            |path| {
                let mtime = fs::metadata(path).unwrap().modified().unwrap();
                fs::write(path, b"EDITED").unwrap();
                filetime::set_file_mtime(path, mtime.into()).unwrap();
            },
            true,
        ),
        (
            "mode",
            |path| fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap(),
            true,
        ),
    ];
    for (name, edit, expected) in edits {
        for replace in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let base = dir.path().join("base");
            fs::create_dir(&base).unwrap();
            let final_path = base.join("file");
            let old = replace.then(|| synced_existing_file_entry(&base, "file", b"old"));
            let staging = test_staging(&base).unwrap();
            let mut output = TempOutput::new(final_path.clone(), staging.shared()).unwrap();
            let entry = test_file_entry("file", b"synced");
            output.file.as_mut().unwrap().write_all(b"synced").unwrap();
            let prepared = output.prepare_metadata(&entry).unwrap();
            output.sync_all().unwrap();

            // Edit after publication, but before the entry is recorded.
            let on_commit = || {
                edit(&final_path);
                Ok(())
            };
            let mut ledger = test_ledger();
            let published = match &old {
                Some(old) => output.publish_replacing(prepared, old, None, &mut ledger, on_commit),
                None => output.publish_without_replacing(prepared, "test", &mut ledger, on_commit),
            }
            .unwrap();
            drop(staging);

            let changes = changes_after_delayed_save(&base, published).await;
            let found = matches!(&changes[..], [Change::Modified(_, _)]);
            assert_eq!(found, expected, "{} {:?}", name, changes);
            assert_eq!(changes.is_empty(), !expected, "{}", name);
        }
    }
}

#[test]
fn regular_publication_ledger_records_descriptor_identity_for_add_and_replace() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let staging = test_staging(base).unwrap();
    let expected_parent = directory_path_identity(&test_root(), base, "test parent").unwrap();
    let added = test_file_entry("added", b"new");
    let PreparedOutput {
        output,
        final_entry,
        ..
    } = prepared_test_output(base, &staging, &added, b"new");
    let mut ledger = test_ledger();

    output
        .publish_without_replacing(final_entry, "test target", &mut ledger, || Ok(()))
        .unwrap();
    assert_eq!(ledger.dirty.get(base), Some(&expected_parent));

    let old = synced_existing_file_entry(base, "replaced", b"old");
    let replacement = test_file_entry("replaced", b"replacement");
    let mut output = TempOutput::new(base.join("replaced"), staging.shared()).unwrap();
    output
        .file
        .as_mut()
        .unwrap()
        .write_all(b"replacement")
        .unwrap();
    output.verify_contents(&replacement, "test output").unwrap();
    let prepared = output
        .prepare(
            &replacement,
            OutputPublication::Replace {
                expected: old.clone(),
            },
        )
        .unwrap();
    prepared
        .output
        .publish_replacing(prepared.final_entry, &old, None, &mut ledger, || Ok(()))
        .unwrap();
    assert_eq!(ledger.dirty.get(base), Some(&expected_parent));
}

struct OverlapSyncWorker {
    expected_overlap: usize,
    state: Mutex<(usize, usize)>,
    changed: Condvar,
}

impl OutputSyncWorker for OverlapSyncWorker {
    fn sync(&self, _batch_index: usize, _output: &TempOutput) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        state.0 += 1;
        state.1 = state.1.max(state.0);
        self.changed.notify_all();
        let deadline = Instant::now() + Duration::from_secs(2);
        while state.1 < self.expected_overlap {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "sync workers did not overlap",
                ));
            }
            state = self.changed.wait_timeout(state, remaining).unwrap().0;
        }
        state.0 -= 1;
        self.changed.notify_all();
        Ok(())
    }
}

struct ReverseCompletionSyncWorker {
    state: Mutex<(bool, Vec<usize>)>,
    changed: Condvar,
}

impl OutputSyncWorker for ReverseCompletionSyncWorker {
    fn sync(&self, batch_index: usize, _output: &TempOutput) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if batch_index == 0 {
            let deadline = Instant::now() + Duration::from_secs(2);
            while !state.0 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "later sync worker did not complete",
                    ));
                }
                state = self.changed.wait_timeout(state, remaining).unwrap().0;
            }
        } else if batch_index == 1 {
            state.0 = true;
            self.changed.notify_all();
        }
        state.1.push(batch_index);
        Ok(())
    }
}

struct PathFailureSyncWorker;

impl OutputSyncWorker for PathFailureSyncWorker {
    fn sync(&self, _batch_index: usize, output: &TempOutput) -> io::Result<()> {
        match output.final_path.file_name().and_then(|name| name.to_str()) {
            Some("a.txt") | Some("c.txt") => Err(io::Error::new(
                io::ErrorKind::Other,
                format!("sync failed for {}", output.final_path.display()),
            )),
            Some("b.txt") | Some("d.txt") => Err(io::Error::new(
                io::ErrorKind::Other,
                format!("later sync failed for {}", output.final_path.display()),
            )),
            _ => Ok(()),
        }
    }
}

struct ParentModeSyncWorker {
    parent: PathBuf,
    expected_mode: u32,
}

struct PanicAndErrorSyncWorker;

impl OutputSyncWorker for PanicAndErrorSyncWorker {
    fn sync(&self, batch_index: usize, _output: &TempOutput) -> io::Result<()> {
        if batch_index == 0 {
            panic!("injected first worker panic");
        }
        Err(io::Error::new(
            io::ErrorKind::Other,
            "injected later worker error",
        ))
    }
}

impl OutputSyncWorker for ParentModeSyncWorker {
    fn sync(&self, _batch_index: usize, _output: &TempOutput) -> io::Result<()> {
        let actual = fs::symlink_metadata(&self.parent)?.mode() & SYNCED_MODE_MASK;
        if actual != self.expected_mode {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                format!(
                    "destination parent mode changed during sync: expected {:04o}, got {:04o}",
                    self.expected_mode, actual
                ),
            ));
        }
        Ok(())
    }
}

#[test]
fn output_batch_config_validates_env_overrides_and_caps_resources() {
    let baseline = OutputBatchConfig {
        max_files: 12,
        max_bytes: 34,
        workers: 5,
    };
    let invalid = baseline.with_env_overrides_from(|_| Some("invalid".to_string()));
    assert_eq!(invalid, baseline);

    let capped = baseline.with_env_overrides_from(|name| match name {
        ENV_OUTPUT_BATCH_FILES => Some(usize::MAX.to_string()),
        ENV_OUTPUT_BATCH_BYTES => Some(u64::MAX.to_string()),
        ENV_OUTPUT_SYNC_WORKERS => Some("0".to_string()),
        _ => None,
    });
    assert_eq!(capped.max_files, output_batch_file_limit());
    assert_eq!(capped.max_bytes, MAX_OUTPUT_BATCH_BYTES);
    assert_eq!(capped.workers, 1);

    let low_fd_limit = OutputBatchConfig {
        max_files: usize::MAX,
        max_bytes: 1,
        workers: 1,
    }
    .normalized_with_file_limit(17);
    assert_eq!(low_fd_limit.max_files, 17);
    assert_eq!(
        OutputBatchConfig {
            max_files: usize::MAX,
            max_bytes: 1,
            workers: 1,
        }
        .normalized_with_file_limit(usize::MAX)
        .max_files,
        MAX_OUTPUT_BATCH_FILES
    );

    let host = OutputBatchConfig::default_for_host().normalized();
    assert!((1..=MAX_OUTPUT_SYNC_WORKERS).contains(&host.workers));
    assert!(host.max_files <= output_batch_file_limit());
}

#[test]
fn publication_failure_records_each_prior_publication_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state_path = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entries = [
        test_file_entry("a.txt", b"a"),
        test_file_entry("b.txt", b"b"),
    ];
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect::<Vec<_>>();
    start_test_attempt(&state_path, &base, &actions);
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state_path.clone()));
    let racing = base.join("b.txt");
    applier.output_batch.post_commit_hook = Some(Arc::new(move |action_index| {
        if action_index == 0 {
            fs::write(&racing, b"racing destination")?;
        }
        Ok(())
    }));
    stream_file(&mut applier, 0, b"a").unwrap();
    stream_file(&mut applier, 1, b"b").unwrap();

    let error = applier.finish().unwrap_err();

    assert!(error.to_string().contains("already exists"), "{}", error);
    assert_eq!(fs::read(base.join("a.txt")).unwrap(), b"a");
    assert_eq!(fs::read(base.join("b.txt")).unwrap(), b"racing destination");
    let marker = fs::read_to_string(journal_path(&state_path).unwrap()).unwrap();
    assert!(marker.contains("done: add-file \"a.txt\""));
    assert!(!marker.contains("done: add-file \"b.txt\""));
}

#[test]
fn streamed_validation_failure_publishes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state_path = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    fs::write(&state_path, b"old snapshot").unwrap();
    fs::write(base.join("b.txt"), b"racing destination").unwrap();
    let entries = [
        test_file_entry("a.txt", b"a"),
        test_file_entry("b.txt", b"b"),
    ];
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect::<Vec<_>>();
    start_test_attempt(&state_path, &base, &actions);
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state_path.clone()));
    applier.output_batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 2,
            max_bytes: 1024,
            workers: 2,
        },
        Arc::new(NoopSyncWorker),
    );

    stream_file(&mut applier, 0, b"a").unwrap();
    stream_file(&mut applier, 1, b"b").unwrap();
    let publication_error = applier.finish().unwrap_err();
    assert!(
        publication_error
            .to_string()
            .contains("appeared after staged preparation"),
        "{}",
        publication_error
    );
    assert!(!base.join("a.txt").exists());
    assert_eq!(fs::read(base.join("b.txt")).unwrap(), b"racing destination");
    assert_eq!(fs::read(&state_path).unwrap(), b"old snapshot");
    let marker = fs::read_to_string(journal_path(&state_path).unwrap()).unwrap();
    assert!(!marker.contains("done: add-file \"a.txt\""));
    assert!(!marker.contains("done: add-file \"b.txt\""));
}

#[test]
fn post_publication_failure_records_commit_and_poisons_stream() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state_path = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    fs::write(&state_path, b"old snapshot").unwrap();
    let entry = test_file_entry("a.txt", b"a");
    let actions = vec![Action::Local(Change::Added(entry))];
    start_test_attempt(&state_path, &base, &actions);
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state_path.clone()));
    let mut batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 1,
            max_bytes: 1024,
            workers: 1,
        },
        Arc::new(NoopSyncWorker),
    );
    batch.post_commit_hook = Some(Arc::new(|_| {
        Err(eyre!("injected post-publication failure"))
    }));
    applier.output_batch = batch;

    stream_file(&mut applier, 0, b"a").unwrap();
    let error = applier.finish().unwrap_err();

    assert!(
        error
            .to_string()
            .contains("injected post-publication failure"),
        "{}",
        error
    );
    assert_eq!(fs::read(base.join("a.txt")).unwrap(), b"a");
    assert_eq!(fs::read(&state_path).unwrap(), b"old snapshot");
    let marker = fs::read_to_string(journal_path(&state_path).unwrap()).unwrap();
    assert!(marker.contains("done: add-file \"a.txt\""));
}

#[test]
fn post_publication_parent_substitution_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let parent = base.join("parent");
    let moved_parent = base.join("moved-parent");
    fs::create_dir_all(&parent).unwrap();
    let entry = test_file_entry("parent/a.txt", b"a");
    let actions = vec![Action::Local(Change::Added(entry))];
    let mut applier = test_applier(base, actions, Vec::new(), None);
    let hook_parent = parent.clone();
    let hook_moved_parent = moved_parent.clone();
    applier.output_batch.post_commit_hook = Some(Arc::new(move |_| {
        fs::rename(&hook_parent, &hook_moved_parent)?;
        fs::create_dir(&hook_parent)?;
        Ok(())
    }));
    stream_file(&mut applier, 0, b"a").unwrap();

    let error = applier.finish().unwrap_err();

    assert!(
        error
            .to_string()
            .contains("no longer refers to the retained directory"),
        "{}",
        error
    );
    assert!(moved_parent.join("a.txt").exists());
    assert!(!parent.join("a.txt").exists());
}

#[test]
fn replacement_parent_is_rejected_before_publication_widening() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let parent = base.join("parent");
    let moved_parent = base.join("moved-parent");
    fs::create_dir_all(&parent).unwrap();
    let entry = test_file_entry("parent/a.txt", b"a");
    let actions = vec![Action::Local(Change::Added(entry))];
    let mut applier = test_applier(base, actions, Vec::new(), None);
    stream_file(&mut applier, 0, b"a").unwrap();
    let prepared = applier.prepare().unwrap();
    fs::rename(&parent, &moved_parent).unwrap();
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();

    let error = prepared.commit_entries().unwrap_err();

    assert!(
        error.to_string().contains("recorded directory"),
        "{}",
        error
    );
    assert_eq!(mode(&parent), 0o500);
    assert!(!parent.join("a.txt").exists());
    assert!(!moved_parent.join("a.txt").exists());
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn worker_panics_are_indexed_errors_and_publish_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let entries = [
        test_file_entry("a.txt", b"a"),
        test_file_entry("b.txt", b"b"),
    ];
    let mut batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 2,
            max_bytes: 1024,
            workers: 2,
        },
        Arc::new(PanicAndErrorSyncWorker),
    );
    batch.push(
        0,
        prepared_test_output(dir.path(), &staging, &entries[0], b"a"),
    );
    batch.push(
        1,
        prepared_test_output(dir.path(), &staging, &entries[1], b"b"),
    );

    let error = batch.seal_into(&mut [None, None], None).unwrap_err();
    let error_chain = format!("{:#}", error);

    assert!(error.to_string().contains("a.txt"), "{}", error);
    assert!(
        error_chain.contains("sync worker panicked"),
        "{}",
        error_chain
    );
    assert!(!dir.path().join("a.txt").exists());
    assert!(!dir.path().join("b.txt").exists());
    staging.finish().unwrap();
}

#[test]
fn pending_batches_do_not_widen_restrictive_destination_parents() {
    let requested_mode = 0o300;
    for fail_second_publication in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let parent = base.join("parent");
        fs::create_dir_all(&parent).unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(requested_mode)).unwrap();
        let entries = [
            test_file_entry("parent/a.txt", b"a"),
            test_file_entry("parent/b.txt", b"b"),
        ];
        let actions = entries
            .iter()
            .cloned()
            .map(|entry| Action::Local(Change::Added(entry)))
            .collect::<Vec<_>>();
        let mut applier = test_applier(base, actions, Vec::new(), None);
        applier.output_batch = FilePublicationBatch::with_worker(
            OutputBatchConfig {
                max_files: 2,
                max_bytes: 1024,
                workers: 2,
            },
            Arc::new(ParentModeSyncWorker {
                parent: parent.clone(),
                expected_mode: requested_mode,
            }),
        );
        applier.output_batch.post_commit_hook = Some(Arc::new({
            let racing = parent.join("b.txt");
            move |action_index| {
                if action_index == 0 && fail_second_publication {
                    fs::write(&racing, b"racing destination")?;
                }
                Ok(())
            }
        }));
        stream_file(&mut applier, 0, b"a").unwrap();
        stream_file(&mut applier, 1, b"b").unwrap();

        assert_eq!(mode(&parent), requested_mode);
        let result = applier.finish();
        assert_eq!(
            result.is_err(),
            fail_second_publication,
            "mode {:04o}, fail_second_publication {}: {:?}",
            requested_mode,
            fail_second_publication,
            result
        );
        assert_eq!(mode(&parent), requested_mode);

        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(fs::read(parent.join("a.txt")).unwrap(), b"a");
        if fail_second_publication {
            assert_eq!(
                fs::read(parent.join("b.txt")).unwrap(),
                b"racing destination"
            );
        } else {
            assert_eq!(fs::read(parent.join("b.txt")).unwrap(), b"b");
        }
    }
}

#[test]
fn output_sync_workers_overlap_and_respect_the_worker_bound() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let entries = (0..4)
        .map(|index| test_file_entry(&format!("{}.txt", index), b"x"))
        .collect::<Vec<_>>();
    let worker = Arc::new(OverlapSyncWorker {
        expected_overlap: 2,
        state: Mutex::new((0, 0)),
        changed: Condvar::new(),
    });
    let mut batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 4,
            max_bytes: 1024,
            workers: 2,
        },
        worker.clone(),
    );
    for (index, entry) in entries.iter().enumerate() {
        batch.push(
            index,
            prepared_test_output(dir.path(), &staging, entry, b"x"),
        );
    }

    batch
        .seal_into(&mut [None, None, None, None], None)
        .unwrap();

    assert_eq!(worker.state.lock().unwrap().1, 2);
    staging.finish().unwrap();
}

#[test]
fn output_batches_flush_at_count_and_byte_thresholds() {
    let count_dir = tempfile::tempdir().unwrap();
    let count_entries = [
        test_file_entry("a.txt", b"aaa"),
        test_file_entry("b.txt", b"bbb"),
    ];
    let count_actions = count_entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect();
    let mut count_applier = test_applier(
        count_dir.path().to_path_buf(),
        count_actions,
        Vec::new(),
        None,
    );
    count_applier.output_batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 2,
            max_bytes: 1024,
            workers: 1,
        },
        Arc::new(NoopSyncWorker),
    );
    stream_file(&mut count_applier, 0, b"aaa").unwrap();
    assert!(!count_dir.path().join("a.txt").exists());
    stream_file(&mut count_applier, 1, b"bbb").unwrap();
    assert!(!count_dir.path().join("a.txt").exists());
    assert!(!count_dir.path().join("b.txt").exists());
    count_applier.finish().unwrap();
    assert!(count_dir.path().join("a.txt").exists());
    assert!(count_dir.path().join("b.txt").exists());

    let byte_dir = tempfile::tempdir().unwrap();
    let byte_actions = count_entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect();
    let mut byte_applier = test_applier(
        byte_dir.path().to_path_buf(),
        byte_actions,
        Vec::new(),
        None,
    );
    byte_applier.output_batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 10,
            max_bytes: 5,
            workers: 1,
        },
        Arc::new(NoopSyncWorker),
    );
    stream_file(&mut byte_applier, 0, b"aaa").unwrap();
    byte_applier
        .apply_frame(DetailFrame {
            action_index: 1,
            payload: DetailPayload::FileBegin,
        })
        .unwrap();
    assert!(!byte_dir.path().join("a.txt").exists());
    assert!(!byte_dir.path().join("b.txt").exists());
    byte_applier
        .apply_frame(DetailFrame {
            action_index: 1,
            payload: DetailPayload::FileBytes(b"bbb".to_vec()),
        })
        .unwrap();
    byte_applier
        .apply_frame(DetailFrame {
            action_index: 1,
            payload: DetailPayload::FileEnd,
        })
        .unwrap();
    assert!(!byte_dir.path().join("b.txt").exists());
    byte_applier.finish().unwrap();
    assert!(byte_dir.path().join("b.txt").exists());
}

#[test]
fn output_publication_and_recovery_records_follow_action_order() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state_path = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entries = [
        test_file_entry("a.txt", b"a"),
        test_file_entry("b.txt", b"b"),
    ];
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect::<Vec<_>>();
    start_test_attempt(&state_path, &base, &actions);
    let worker = Arc::new(ReverseCompletionSyncWorker {
        state: Mutex::new((false, Vec::new())),
        changed: Condvar::new(),
    });
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state_path.clone()));
    applier.output_batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 2,
            max_bytes: 1024,
            workers: 2,
        },
        worker.clone(),
    );

    stream_file(&mut applier, 0, b"a").unwrap();
    stream_file(&mut applier, 1, b"b").unwrap();

    assert_eq!(worker.state.lock().unwrap().1, vec![1, 0]);
    let marker = fs::read_to_string(journal_path(&state_path).unwrap()).unwrap();
    let committed = marker
        .lines()
        .filter(|line| line.starts_with("done: "))
        .collect::<Vec<_>>();
    assert!(committed.is_empty());
    assert!(applier.local_results.iter().all(Option::is_none));
    let entries = applier.finish().unwrap();
    assert_eq!(entries[0].path(), Path::new("a.txt"));
    assert_eq!(entries[1].path(), Path::new("b.txt"));
    let marker = fs::read_to_string(journal_path(&state_path).unwrap()).unwrap();
    let committed = marker
        .lines()
        .filter(|line| line.starts_with("done: "))
        .collect::<Vec<_>>();
    assert_eq!(committed.len(), 2);
    assert!(committed[0].starts_with("done: add-file \"a.txt\" "));
    assert!(committed[1].starts_with("done: add-file \"b.txt\" "));
}

#[test]
fn sync_failure_publishes_nothing_and_reports_earliest_batch_item() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state_path = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    fs::write(&state_path, b"old snapshot").unwrap();
    fs::write(base.join("a.txt"), b"unchanged-a").unwrap();
    fs::write(base.join("b.txt"), b"unchanged-b").unwrap();
    let entries = [
        test_file_entry("a.txt", b"new-a"),
        test_file_entry("b.txt", b"new-b"),
    ];
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect::<Vec<_>>();
    start_test_attempt(&state_path, &base, &actions);
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state_path.clone()));
    applier.output_batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 2,
            max_bytes: 1024,
            workers: 2,
        },
        Arc::new(PathFailureSyncWorker),
    );

    stream_file(&mut applier, 0, b"new-a").unwrap();
    let error = stream_file(&mut applier, 1, b"new-b").unwrap_err();

    assert!(error.to_string().contains("a.txt"), "{}", error);
    assert_eq!(fs::read(base.join("a.txt")).unwrap(), b"unchanged-a");
    assert_eq!(fs::read(base.join("b.txt")).unwrap(), b"unchanged-b");
    assert!(applier.local_results.iter().all(Option::is_none));
    assert_eq!(fs::read(&state_path).unwrap(), b"old snapshot");
    let marker_path = journal_path(&state_path).unwrap();
    assert!(marker_path.exists());
    let marker = fs::read_to_string(marker_path).unwrap();
    assert!(!marker.contains("committed-operation:"), "{}", marker);
}

#[test]
fn later_batch_sync_failure_keeps_prior_publications_without_advancing_state() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state_path = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    fs::write(&state_path, b"old snapshot").unwrap();
    let entries = [
        test_file_entry("first.txt", b"first"),
        test_file_entry("second.txt", b"second"),
        test_file_entry("c.txt", b"third"),
        test_file_entry("d.txt", b"fourth"),
    ];
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect::<Vec<_>>();
    start_test_attempt(&state_path, &base, &actions);
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state_path.clone()));
    applier.output_batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 2,
            max_bytes: 1024,
            workers: 2,
        },
        Arc::new(PathFailureSyncWorker),
    );

    stream_file(&mut applier, 0, b"first").unwrap();
    stream_file(&mut applier, 1, b"second").unwrap();
    assert!(!base.join("first.txt").exists());
    assert!(!base.join("second.txt").exists());
    stream_file(&mut applier, 2, b"third").unwrap();
    let error = stream_file(&mut applier, 3, b"fourth").unwrap_err();

    assert!(error.to_string().contains("c.txt"), "{}", error);
    assert!(!base.join("c.txt").exists());
    assert!(!base.join("d.txt").exists());
    assert_eq!(fs::read(&state_path).unwrap(), b"old snapshot");
    let marker_path = journal_path(&state_path).unwrap();
    assert!(marker_path.exists());
    let marker = fs::read_to_string(marker_path).unwrap();
    assert!(!marker.contains("done: add-file first.txt"));
    assert!(!marker.contains("done: add-file second.txt"));
    assert!(!marker.contains("done: add-file c.txt"));
}

#[test]
fn temp_output_is_private_and_readable_through_its_handle() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let mut output = TempOutput::new(dir.path().join("out.txt"), staging.shared()).unwrap();

    assert_eq!(mode(output.temp_path().parent().unwrap()) & 0o777, 0o700);
    assert_eq!(mode(output.temp_path()), 0o600);
    let file = output.file.as_mut().unwrap();
    file.write_all(b"private").unwrap();
    file.seek(SeekFrom::Start(0)).unwrap();
    let mut contents = Vec::new();
    file.read_to_end(&mut contents).unwrap();

    assert_eq!(contents, b"private");
}

#[test]
fn temp_output_stays_hidden_after_final_mode_is_applied() {
    let dir = tempfile::tempdir().unwrap();
    let final_path = dir.path().join("out.txt");
    let staging = test_staging(dir.path()).unwrap();
    let mut output = TempOutput::new(final_path.clone(), staging.shared()).unwrap();
    let stage_dir = output.temp_path().parent().unwrap().to_path_buf();
    output.file.as_mut().unwrap().write_all(b"public").unwrap();
    let entry = test_file_entry_with_mode("out.txt", b"public", 0o644);

    output.prepare_metadata(&entry).unwrap();

    assert_eq!(mode(output.temp_path()), 0o644);
    assert_eq!(mode(&stage_dir) & 0o777, 0o700);
    output.finish(&entry).unwrap();
    assert_eq!(mode(&final_path), 0o644);
    assert!(stage_dir.exists());
    staging.finish().unwrap();
    assert!(!stage_dir.exists());
}

#[test]
fn temp_output_drop_removes_only_its_staged_file() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let stage_dir = staging.path().to_path_buf();
    let first = TempOutput::new(dir.path().join("first.txt"), staging.shared()).unwrap();
    let first_path = first.temp_path().to_path_buf();
    let second = TempOutput::new(dir.path().join("second.txt"), staging.shared()).unwrap();
    let second_path = second.temp_path().to_path_buf();
    assert_ne!(first_path, second_path);

    drop(first);

    assert!(stage_dir.exists());
    assert!(!first_path.exists());
    assert!(second_path.exists());
    drop(second);
    assert!(stage_dir.exists());
    staging.finish().unwrap();
    assert!(!stage_dir.exists());
}

#[test]
fn temp_output_cached_identity_survives_sealing_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let mut output = TempOutput::new(dir.path().join("out.txt"), staging.shared()).unwrap();
    let identity = output.identity;
    output
        .file
        .as_mut()
        .unwrap()
        .write_all(b"contents")
        .unwrap();
    let entry = test_file_entry("out.txt", b"contents");
    output.file.as_ref().unwrap().sync_all().unwrap();

    output.close_after_sync().unwrap();
    assert_eq!(output.identity, identity);
    output.verify_prepared_contents(&entry).unwrap();
    output
        .reopen_and_verify_contents(&entry, "staged output")
        .unwrap();
    let reopened = output.file.as_ref().unwrap().metadata().unwrap();
    assert_eq!(
        (reopened.dev(), reopened.ino()),
        (identity.dev, identity.ino)
    );
}

#[test]
fn temp_output_drop_refuses_substituted_stage_entry() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let output = TempOutput::new(dir.path().join("out.txt"), staging.shared()).unwrap();
    let output_path = output.temp_path().to_path_buf();
    let displaced = output_path.with_extension("displaced");
    fs::rename(&output_path, &displaced).unwrap();
    fs::write(&output_path, b"substitute").unwrap();

    drop(output);

    assert_eq!(fs::read(&output_path).unwrap(), b"substitute");
    assert!(displaced.exists());
    fs::remove_file(output_path).unwrap();
    fs::remove_file(displaced).unwrap();
    staging.finish().unwrap();
}

#[test]
fn temp_output_initialization_refuses_to_unlink_substituted_stage_entry() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let shared = staging.shared();
    let (output_path, output_name, file) = shared.create_output().unwrap();
    let displaced = output_path.with_extension("displaced");
    fs::rename(&output_path, &displaced).unwrap();
    fs::write(&output_path, b"substitute").unwrap();

    let error = match TempOutput::from_created(
        dir.path().join("out.txt"),
        shared,
        (output_path.clone(), output_name, file),
        false,
    ) {
        Ok(_) => panic!("substituted temporary output unexpectedly initialized"),
        Err(error) => error,
    };

    assert!(error.to_string().contains("no longer refers"), "{}", error);
    assert_eq!(fs::read(&output_path).unwrap(), b"substitute");
    assert!(displaced.exists());
    fs::remove_file(output_path).unwrap();
    fs::remove_file(displaced).unwrap();
    staging.finish().unwrap();
}

#[test]
fn temp_output_create_new_does_not_clobber_destination() {
    let dir = tempfile::tempdir().unwrap();
    let final_path = dir.path().join("out.txt");
    fs::write(&final_path, b"existing").unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let mut output = TempOutput::new(final_path.clone(), staging.shared()).unwrap();
    let stage_dir = output.stage_path().to_path_buf();
    output.file.as_mut().unwrap().write_all(b"new").unwrap();
    let entry = test_file_entry("out.txt", b"new");

    let error = output.finish(&entry).unwrap_err();

    assert!(error.to_string().contains("already exists"), "{}", error);
    assert_eq!(fs::read(&final_path).unwrap(), b"existing");
    assert!(stage_dir.exists());
    staging.finish().unwrap();
    assert!(!stage_dir.exists());
}

#[test]
fn temp_output_verifies_mode_zero_final_inode_relative_to_parent() {
    let dir = tempfile::tempdir().unwrap();
    let final_path = dir.path().join("out.txt");
    let staging = test_staging(dir.path()).unwrap();
    let mut output = TempOutput::new(final_path.clone(), staging.shared()).unwrap();
    output.file.as_mut().unwrap().write_all(b"private").unwrap();
    let entry = test_file_entry_with_mode("out.txt", b"private", 0o000);

    output.finish(&entry).unwrap();
    staging.finish().unwrap();

    assert_eq!(mode(&final_path), 0o000);
}

#[test]
fn temp_output_supports_writable_unreadable_parent() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o300)).unwrap();

    let result = (|| -> Result<()> {
        let staging = test_staging(dir.path())?;
        let final_path = parent.join("out.txt");
        let mut output = TempOutput::new(final_path.clone(), staging.shared())?;
        output.file.as_mut().unwrap().write_all(b"contents")?;
        output.finish(&test_file_entry("out.txt", b"contents"))?;
        staging.finish()?;
        assert_eq!(fs::read(final_path)?, b"contents");
        Ok(())
    })();

    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    result.unwrap();
}

#[test]
fn temp_output_does_not_follow_swapped_stage_path() {
    let dir = tempfile::tempdir().unwrap();
    let final_path = dir.path().join("out.txt");
    let staging = test_staging(dir.path()).unwrap();
    let mut output = TempOutput::new(final_path.clone(), staging.shared()).unwrap();
    let stage_dir = output.stage_path().to_path_buf();
    let output_name = output.temp_path().file_name().unwrap().to_owned();
    let moved_stage = dir.path().join("moved-stage");
    output
        .file
        .as_mut()
        .unwrap()
        .write_all(b"retained")
        .unwrap();
    fs::rename(&stage_dir, &moved_stage).unwrap();
    fs::create_dir(&stage_dir).unwrap();
    fs::write(stage_dir.join(&output_name), b"substitute").unwrap();
    let entry = test_file_entry("out.txt", b"retained");

    let error = output.finish(&entry).unwrap_err();

    assert!(
        error
            .to_string()
            .contains("no longer refers to the retained directory"),
        "{}",
        error
    );
    assert!(!final_path.exists());
    assert_eq!(
        fs::read(stage_dir.join(&output_name)).unwrap(),
        b"substitute"
    );
    drop(staging);
    fs::remove_dir(&moved_stage).unwrap();
    fs::remove_file(stage_dir.join(output_name)).unwrap();
    fs::remove_dir(stage_dir).unwrap();
}

#[test]
fn temp_output_name_stays_short_for_long_destination_names() {
    let dir = tempfile::tempdir().unwrap();
    let final_path = dir.path().join(format!("{}.txt", "a".repeat(250)));
    let staging = test_staging(dir.path()).unwrap();

    let output = TempOutput::new(final_path.clone(), staging.shared()).unwrap();
    let temp_name = output.temp_path.file_name().unwrap().to_string_lossy();

    assert!(temp_name.len() < 64, "temp name was {}", temp_name);
    assert!(output.temp_path.exists());

    output
        .finish(&test_file_entry(
            final_path.file_name().unwrap().to_str().unwrap(),
            b"",
        ))
        .unwrap();
    staging.finish().unwrap();
    assert!(final_path.exists());
}

#[test]
fn temp_output_does_not_clobber_predictable_existing_file() {
    let dir = tempfile::tempdir().unwrap();
    let final_path = dir.path().join("out.txt");
    let old_predictable = dir
        .path()
        .join(format!(".duet-part-{}-0", std::process::id()));
    fs::write(&old_predictable, b"do not touch").unwrap();
    let staging = test_staging(dir.path()).unwrap();

    let output = TempOutput::new(final_path, staging.shared()).unwrap();

    assert_ne!(output.temp_path, old_predictable);
    assert_eq!(fs::read(&old_predictable).unwrap(), b"do not touch");
}

#[test]
fn preparing_marker_retains_one_identity_across_entries_and_batches() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entries = [
        test_file_entry("a.txt", b"a"),
        test_file_entry("b.txt", b"bb"),
        test_file_entry("c.txt", b"ccc"),
    ];
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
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

    let journal_identity = || {
        let metadata = fs::symlink_metadata(journal_path(&state).unwrap()).unwrap();
        (metadata.dev(), metadata.ino())
    };
    let created = journal_identity();
    for (index, contents) in IntoIterator::into_iter([b"a".as_slice(), b"bb", b"ccc"]).enumerate() {
        stream_file(&mut applier, index, contents).unwrap();
        assert_eq!(journal_identity(), created);
    }

    let journal = journal_of(&state);
    assert_eq!(journal.attempt_id, "attempt-1");
    assert_eq!(journal.phase, Phase::Preparing);
    let staging = applier.staging.as_ref().unwrap();
    assert_eq!(
        journal.stage_name.as_deref(),
        Some(staging.shared.name.to_str().unwrap())
    );
    let stage_metadata = staging.shared.directory.metadata().unwrap();
    assert_eq!(
        journal.stage,
        Some(DirectoryIdentity {
            dev: stage_metadata.dev(),
            ino: stage_metadata.ino(),
        })
    );
    assert_eq!(journal.stage_entries.len(), entries.len());
    for output in applier.prepared_outputs.iter().flatten() {
        assert_eq!(
            journal.stage_entries[output.output.output_name.to_str().unwrap()],
            output.output.identity
        );
    }

    let prepared = applier.prepare().unwrap();
    prepared.abort().unwrap();
}

#[test]
fn preparing_marker_path_substitution_is_rejected_after_output_sync() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entries = [
        test_file_entry("a.txt", b"a"),
        test_file_entry("b.txt", b"b"),
    ];
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect::<Vec<_>>();
    start_attempt(&state, &base, &actions, "attempt-1");
    let synced = Arc::new(AtomicUsize::new(0));
    struct CountingSyncWorker(Arc<AtomicUsize>);
    impl OutputSyncWorker for CountingSyncWorker {
        fn sync(&self, _batch_index: usize, output: &TempOutput) -> io::Result<()> {
            output.file.as_ref().unwrap().sync_all()?;
            self.0.fetch_add(1, AtomicOrdering::SeqCst);
            Ok(())
        }
    }
    let mut applier = test_applier(base, actions, Vec::new(), Some(state.clone()));
    applier.output_batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 2,
            max_bytes: 1024,
            workers: 2,
        },
        Arc::new(CountingSyncWorker(Arc::clone(&synced))),
    );
    stream_file(&mut applier, 0, b"a").unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 1,
            payload: DetailPayload::FileBegin,
        })
        .unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 1,
            payload: DetailPayload::FileBytes(b"b".to_vec()),
        })
        .unwrap();
    let marker_path = journal_path(&state).unwrap();
    let displaced = marker_path.with_extension("displaced");
    fs::rename(&marker_path, &displaced).unwrap();
    fs::write(&marker_path, b"replacement must remain unchanged\n").unwrap();

    let error = applier
        .apply_frame(DetailFrame {
            action_index: 1,
            payload: DetailPayload::FileEnd,
        })
        .unwrap_err();

    assert_eq!(synced.load(AtomicOrdering::SeqCst), 2);
    assert!(
        format!("{error:#}").contains("was changed or replaced during the sync"),
        "{:#}",
        error
    );
    assert_eq!(
        fs::read(&marker_path).unwrap(),
        b"replacement must remain unchanged\n"
    );
    assert!(applier.prepared_outputs.iter().all(Option::is_none));
    assert!(fs::read_dir(applier.staging.as_ref().unwrap().path())
        .unwrap()
        .next()
        .is_none());
    fs::remove_file(marker_path).unwrap();
    fs::rename(displaced, journal_path(&state).unwrap()).unwrap();
    drop(applier);
    recovery::abort(&state, "attempt-1").unwrap();
}

#[test]
fn preparing_marker_rejects_same_length_content_corruption_before_handoff() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entry = test_file_entry("a.txt", b"a");
    let actions = vec![Action::Local(Change::Added(entry))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base, actions, Vec::new(), Some(state.clone()));
    applier.output_batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 2,
            max_bytes: 1024,
            workers: 1,
        },
        Arc::new(NoopSyncWorker),
    );
    stream_file(&mut applier, 0, b"a").unwrap();

    let marker_path = journal_path(&state).unwrap();
    let original = fs::read_to_string(&marker_path).unwrap();
    let corrupted = original.replace("0 pending", "0 applied");
    assert_ne!(original, corrupted);
    assert_eq!(original.len(), corrupted.len());
    let before = fs::symlink_metadata(&marker_path).unwrap();
    let mut marker_file = fs::OpenOptions::new()
        .write(true)
        .open(&marker_path)
        .unwrap();
    marker_file.write_all(corrupted.as_bytes()).unwrap();
    marker_file.sync_all().unwrap();
    let after = fs::symlink_metadata(&marker_path).unwrap();
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));

    let error = applier.prepare().err().unwrap();
    assert!(
        format!("{error:#}").contains("record of the current phase is damaged"),
        "{:#}",
        error
    );
    assert_eq!(fs::read_to_string(&marker_path).unwrap(), corrupted);
}

#[test]
fn output_sync_failure_precedes_preparing_marker_identity_check() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let actions = vec![Action::Local(Change::Added(test_file_entry("a.txt", b"a")))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base, actions, Vec::new(), Some(state.clone()));
    applier.output_batch = FilePublicationBatch::with_worker(
        OutputBatchConfig {
            max_files: 1,
            max_bytes: 1024,
            workers: 1,
        },
        Arc::new(PathFailureSyncWorker),
    );
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileBegin,
        })
        .unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileBytes(b"a".to_vec()),
        })
        .unwrap();
    let marker_path = journal_path(&state).unwrap();
    let displaced = marker_path.with_extension("displaced");
    fs::rename(&marker_path, &displaced).unwrap();
    fs::write(&marker_path, b"replacement must remain unchanged\n").unwrap();

    let error = applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileEnd,
        })
        .unwrap_err();

    assert!(
        format!("{error:#}").contains("sync failed for"),
        "{:#}",
        error
    );
    assert!(!format!("{error:#}").contains("changed or replaced"));
    assert_eq!(
        fs::read(&marker_path).unwrap(),
        b"replacement must remain unchanged\n"
    );
    assert!(applier.prepared_outputs.iter().all(Option::is_none));
    fs::remove_file(marker_path).unwrap();
    fs::rename(displaced, journal_path(&state).unwrap()).unwrap();
    drop(applier);
    recovery::abort(&state, "attempt-1").unwrap();
}

#[test]
fn publication_syncs_final_metadata_before_naming_the_output() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let added = test_file_entry_with_mode("added", b"added", 0o640);
    let old = synced_existing_file_entry(base, "replaced", b"old");
    let new = test_file_entry_with_mode("replaced", b"new", 0o400);
    let staging = test_staging(base).unwrap();
    PUBLICATION_SYNCS.with(|syncs| syncs.borrow_mut().clear());
    for (entry, contents, expected) in [(&added, &b"added"[..], None), (&new, b"new", Some(&old))] {
        let mut output = TempOutput::new(base.join(entry.path()), staging.shared()).unwrap();
        output.file.as_mut().unwrap().write_all(contents).unwrap();
        let prepared = output
            .prepare(
                entry,
                OutputPublication::NoReplace {
                    description: "target".to_string(),
                },
            )
            .unwrap();
        match expected {
            None => prepared.output.publish_without_replacing(
                prepared.final_entry,
                "target",
                &mut test_ledger(),
                || Ok(()),
            ),
            Some(expected) => prepared.output.publish_replacing(
                prepared.final_entry,
                expected,
                None,
                &mut test_ledger(),
                || Ok(()),
            ),
        }
        .unwrap();
    }

    PUBLICATION_SYNCS.with(|syncs| {
        assert_eq!(
            *syncs.borrow(),
            [
                (base.join("added"), 0o640, added.mtime(), true),
                (base.join("replaced"), 0o400, new.mtime(), true),
            ]
        );
    });
    staging.finish().unwrap();
}

#[test]
fn final_metadata_is_synced_ahead_of_publication() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    // The second one can only be opened for reading while its mode is private.
    let modes = [0o440, 0o200];
    let actions: Vec<Action> = ["a", "b"]
        .iter()
        .zip(modes)
        .map(|(path, mode)| {
            Action::Local(Change::Added(test_file_entry_with_mode(path, b"x", mode)))
        })
        .collect();
    let mut applier = test_applier(base.to_path_buf(), actions, Vec::new(), None);
    for action_index in 0..2 {
        stream_file(&mut applier, action_index, b"x").unwrap();
    }
    let prepared = applier.prepare().unwrap();
    let outputs = &prepared.inner.prepared_outputs;
    let staged = |index: usize| {
        let output = outputs[index].as_ref().unwrap();
        FileFingerprint::from_metadata(&fs::metadata(&output.output.temp_path).unwrap())
    };
    assert_eq!([staged(0).mode & 0o777, staged(1).mode & 0o777], [0o600; 2]);

    let synced = validate_prepared_outputs(outputs, 2, &FinalMetadataSyncer).unwrap();

    assert_eq!(
        [staged(0).mode & 0o777, staged(1).mode & 0o777],
        [0o440, 0o600]
    );
    assert_eq!([synced[0], synced[1]], [Some(staged(0)), Some(staged(1))]);
    // Hashing a finished output and setting its metadata again changes nothing.
    let output = outputs[0].as_ref().unwrap();
    let atime = || fs::metadata(&output.output.temp_path).unwrap().atime_nsec();
    let before = atime();
    let mut file =
        open_without_atime_updates(&output.output.staging.directory, &output.output.output_name)
            .unwrap();
    content_digest_reader(&mut file).unwrap();
    set_final_metadata(&file, &output.output.temp_path, &output.final_entry).unwrap();
    assert_eq!(synced[0], Some(staged(0)));
    if cfg!(target_os = "linux") {
        assert_eq!(atime(), before);
    }

    prepared.commit_entries().unwrap();
    assert_eq!([mode(&base.join("a")), mode(&base.join("b"))], modes);
}

fn make_fifo(path: &Path) {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
}

#[test]
fn staged_outputs_replaced_with_a_fifo_are_refused_without_waiting() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let entry = test_file_entry("file", b"contents");
    let mut output = TempOutput::new(dir.path().join("file"), staging.shared()).unwrap();
    output
        .file
        .as_mut()
        .unwrap()
        .write_all(b"contents")
        .unwrap();
    output.close_after_sync().unwrap();
    fs::remove_file(&output.temp_path).unwrap();
    make_fifo(&output.temp_path);

    // Opening it for reading would wait for a writer.
    let (done, finished) = mpsc::channel();
    let temp_path = output.temp_path.clone();
    let worker = thread::spawn(move || {
        let errors = [
            output.reopen_prepared(&entry).map(|_| ()).unwrap_err(),
            output
                .reopen_and_verify_contents(&entry, "staged output")
                .unwrap_err(),
        ];
        done.send(()).unwrap();
        errors.map(|error| format!("{:#}", error))
    });
    let result = finished.recv_timeout(Duration::from_secs(10));
    if result.is_err() {
        // Let the worker continue.
        let _ = fs::OpenOptions::new().write(true).open(&temp_path);
    }
    let errors = worker.join().unwrap();
    result.unwrap();
    for error in errors {
        assert!(error.contains("not a regular file"), "{}", error);
    }
    fs::remove_file(&temp_path).unwrap();
}
