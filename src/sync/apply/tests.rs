use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use crate::recovery;
use crate::sync::plan::StagingReserve;
use crate::sync::testing::{
    apply_details_with_policy, assert_matches_disk, marker_staged_paths, metadata_change, mode,
    preflight_apply, preflight_apply_report, stage_directories, start_attempt, start_test_attempt,
    stream_file, stream_literal_diff, synced_existing_dir_entry, synced_existing_file_entry,
    test_applier, test_file_entry, test_file_entry_with_mode, test_ledger, test_state_path,
    update_meta, TestDetail, TEST_ATTEMPT_ID,
};

use super::*;

/// Applies `actions` with one detail for each action that needs one.
fn apply_details(
    base: &Path,
    actions: &[Action],
    details: &[TestDetail],
    all_old: &mut Vec<Entry>,
) -> Result<()> {
    apply_details_with_policy(
        base,
        actions,
        details,
        all_old,
        None,
        ApplyOptions::default(),
    )
}

#[test]
fn applied_entries_record_the_identity_left_on_disk() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    fs::create_dir(&base).unwrap();
    let chmod_old = synced_existing_file_entry(&base, "b-chmod", b"same");
    let mut chmod_new = chmod_old.clone();
    chmod_new.set_mode(0o100600);
    let edit_old = synced_existing_file_entry(&base, "c-edit", b"old");
    let link_old = synced_existing_file_entry(&base, "e-link", b"file");
    let actions = [
        Change::Added(test_file_entry("a-add", b"added")),
        Change::Modified(chmod_old.clone(), chmod_new),
        Change::Modified(edit_old.clone(), test_file_entry("c-edit", b"newer")),
        Change::Added(Entry::test_dir(PathBuf::from("d-dir"))),
        Change::Modified(
            link_old.clone(),
            Entry::test_symlink(PathBuf::from("e-link"), PathBuf::from("a-add")),
        ),
    ]
    .map(Action::Local)
    .to_vec();
    let mut entries = vec![chmod_old, edit_old, link_old];
    let details = [TestDetail::Contents(b"added"), TestDetail::Diff(b"newer")];

    apply_details(&base, &actions, &details, &mut entries).unwrap();

    assert_eq!(fs::read(base.join("c-edit")).unwrap(), b"newer");
    assert_eq!(entries.len(), 5);
    for entry in &entries {
        assert_matches_disk(&base, entry);
    }
}

#[test]
fn local_result_slots_reject_mismatch_and_duplicate_assignment() {
    let actions = vec![Action::Local(Change::Added(test_file_entry("a", b"a")))];
    let mut results = vec![None];
    let mismatch =
        assign_local_result(&actions, &mut results, 0, test_file_entry("b", b"b")).unwrap_err();
    assert!(mismatch.to_string().contains("path mismatch"));
    assign_local_result(&actions, &mut results, 0, test_file_entry("a", b"a")).unwrap();
    let duplicate =
        assign_local_result(&actions, &mut results, 0, test_file_entry("a", b"a")).unwrap_err();
    assert!(duplicate.to_string().contains("duplicate"));
}

#[test]
fn streamed_files_publish_requested_modes() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let requested_modes = [0o600, 0o400, 0o000, 0o644];
    let entries = requested_modes
        .iter()
        .enumerate()
        .map(|(index, requested_mode)| {
            test_file_entry_with_mode(&format!("file-{}.txt", index), b"contents", *requested_mode)
        })
        .collect::<Vec<_>>();
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect::<Vec<_>>();
    let mut applier = test_applier(base.clone(), actions, Vec::new(), None);

    for (index, entry) in entries.iter().enumerate() {
        applier
            .apply_frame(DetailFrame {
                action_index: index as u32,
                payload: DetailPayload::FileBegin,
            })
            .unwrap();
        let output = match applier.state.as_ref().unwrap() {
            ApplyState::File { output, .. } => output,
            _ => panic!("expected streamed file state"),
        };
        assert_eq!(mode(output.temp_path()), 0o600);
        applier
            .apply_frame(DetailFrame {
                action_index: index as u32,
                payload: DetailPayload::FileBytes(b"contents".to_vec()),
            })
            .unwrap();
        applier
            .apply_frame(DetailFrame {
                action_index: index as u32,
                payload: DetailPayload::FileEnd,
            })
            .unwrap();
        assert!(!base.join(entry.path()).exists());
        let pending = &applier.output_batch.pending[index].prepared.output;
        assert_eq!(mode(pending.temp_path()), 0o600);
    }

    let final_entries = applier.finish().unwrap();
    assert_eq!(final_entries.len(), entries.len());
    for final_entry in final_entries {
        let metadata = fs::metadata(base.join(final_entry.path())).unwrap();
        assert_eq!(
            metadata.permissions().mode() & 0o777,
            final_entry.mode() & 0o777
        );
        assert_eq!(metadata.mtime(), final_entry.mtime());
        assert_matches_disk(&base, &final_entry);
    }
}

#[test]
fn streamed_files_share_one_stage_until_phase_finish() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entries = vec![
        test_file_entry_with_mode("first.txt", b"first", 0o644),
        test_file_entry_with_mode("second.txt", b"second", 0o644),
    ];
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect::<Vec<_>>();
    start_test_attempt(&state, &base, &actions);
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
    let mut stage_path = None;

    for (index, contents) in [b"first".as_slice(), b"second".as_slice()]
        .iter()
        .copied()
        .enumerate()
    {
        applier
            .apply_frame(DetailFrame {
                action_index: index as u32,
                payload: DetailPayload::FileBegin,
            })
            .unwrap();
        let output = match applier.state.as_ref().unwrap() {
            ApplyState::File { output, .. } => output,
            _ => panic!("expected streamed file state"),
        };
        assert_eq!(mode(output.temp_path()), 0o600);
        assert_eq!(mode(output.stage_path()), 0o700);
        match &stage_path {
            Some(stage_path) => assert_eq!(output.stage_path(), stage_path),
            None => stage_path = Some(output.stage_path().to_path_buf()),
        }
        assert_eq!(
            marker_staged_paths(&state),
            vec![stage_path.clone().unwrap()]
        );
        applier
            .apply_frame(DetailFrame {
                action_index: index as u32,
                payload: DetailPayload::FileBytes(contents.to_vec()),
            })
            .unwrap();
        applier
            .apply_frame(DetailFrame {
                action_index: index as u32,
                payload: DetailPayload::FileEnd,
            })
            .unwrap();
        assert!(stage_path.as_ref().unwrap().exists());
        assert!(!base.join(entries[index].path()).exists());
    }

    let stage_path = stage_path.unwrap();
    let final_entries = applier.finish().unwrap();

    assert!(!stage_path.exists());
    assert_eq!(marker_staged_paths(&state), vec![stage_path]);
    for entry in final_entries {
        assert_eq!(
            entry.ino(),
            fs::symlink_metadata(base.join(entry.path())).unwrap().ino()
        );
    }
}

#[test]
fn streamed_stage_cleanup_preserves_restrictive_parent_modes() {
    for requested_mode in [0o000, 0o300] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        fs::create_dir(&base).unwrap();
        let mut parent_entry = Entry::test_dir(PathBuf::from("parent"));
        parent_entry.set_mode(requested_mode);
        let file_entry = test_file_entry("parent/file.txt", b"contents");
        let actions = vec![
            Action::Local(Change::Added(parent_entry)),
            Action::Local(Change::Added(file_entry)),
        ];
        let mut applier = test_applier(base.clone(), actions, Vec::new(), None);
        applier
            .apply_frame(DetailFrame {
                action_index: 1,
                payload: DetailPayload::FileBegin,
            })
            .unwrap();
        let stage_path = applier.staging.as_ref().unwrap().path().to_path_buf();
        applier
            .apply_frame(DetailFrame {
                action_index: 1,
                payload: DetailPayload::FileBytes(b"contents".to_vec()),
            })
            .unwrap();
        applier
            .apply_frame(DetailFrame {
                action_index: 1,
                payload: DetailPayload::FileEnd,
            })
            .unwrap();

        applier.finish().unwrap();

        let parent = base.join("parent");
        assert_eq!(mode(&parent), requested_mode);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!stage_path.exists());
        assert_eq!(fs::read(parent.join("file.txt")).unwrap(), b"contents");
    }
}

#[test]
fn streamed_diff_stays_private_until_final_metadata_is_ready() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let old = synced_existing_file_entry(&base, "file.txt", b"old");
    let new = test_file_entry_with_mode("file.txt", b"new!", 0o400);
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    let mut applier = test_applier(base.clone(), actions, vec![old], None);

    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::DiffBegin,
        })
        .unwrap();
    let output = match applier.state.as_ref().unwrap() {
        ApplyState::Diff { output, .. } => output,
        _ => panic!("expected streamed diff state"),
    };
    assert_eq!(mode(output.temp_path()), 0o600);
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::DiffBytes(b"new!".to_vec()),
        })
        .unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::DiffEnd,
        })
        .unwrap();

    assert_eq!(mode(&base.join("file.txt")), 0o644);
    assert_eq!(
        mode(applier.output_batch.pending[0].prepared.output.temp_path()),
        0o600
    );
    applier.finish().unwrap();
    assert_eq!(mode(&base.join("file.txt")), 0o400);
    assert_eq!(fs::metadata(base.join("file.txt")).unwrap().mtime(), 0);
}

#[test]
fn contents_publish_requested_modes() {
    let requested_modes = [0o600, 0o400, 0o000, 0o644];
    for requested_mode in requested_modes {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_path_buf();
        let entry = test_file_entry_with_mode("file.txt", b"contents", requested_mode);
        let actions = vec![Action::Local(Change::Added(entry))];
        let details = vec![TestDetail::Contents(b"contents")];
        let mut all_old = Vec::new();

        apply_details(&base, &actions, &details, &mut all_old).unwrap();

        assert_eq!(mode(&base.join("file.txt")), requested_mode);
        assert_eq!(fs::metadata(base.join("file.txt")).unwrap().mtime(), 0);
        assert_ne!(fs::metadata(base.join("file.txt")).unwrap().ino(), 0);
    }
}

#[test]
fn nested_writable_destination_does_not_broaden_nonwritable_root() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let nested = base.join("nested");
    fs::create_dir_all(&nested).unwrap();
    fs::set_permissions(&base, fs::Permissions::from_mode(0o500)).unwrap();
    let entry = test_file_entry("nested/file.txt", b"contents");
    let actions = vec![Action::Local(Change::Added(entry))];
    let details = vec![TestDetail::Contents(b"contents")];
    let mut all_old = Vec::new();

    let result = apply_details(&base, &actions, &details, &mut all_old);

    assert_eq!(mode(&base), 0o500);
    assert_eq!(fs::read(nested.join("file.txt")).unwrap(), b"contents");
    fs::set_permissions(&base, fs::Permissions::from_mode(0o700)).unwrap();
    result.unwrap();
}

#[test]
fn files_share_one_phase_stage_marker() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entries = vec![
        test_file_entry_with_mode("first.txt", b"first", 0o644),
        test_file_entry_with_mode("second.txt", b"second", 0o644),
    ];
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect::<Vec<_>>();
    start_test_attempt(&state, &base, &actions);
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
    stream_file(&mut applier, 0, b"first").unwrap();
    stream_file(&mut applier, 1, b"second").unwrap();

    let all_old = applier.finish().unwrap();

    let staged_paths = marker_staged_paths(&state);
    assert_eq!(staged_paths.len(), 1);
    assert!(!staged_paths[0].exists());
    for entry in all_old {
        assert_matches_disk(&base, &entry);
        assert_eq!(mode(&base.join(entry.path())), 0o644);
    }
}

#[test]
fn content_free_apply_paths_create_no_stage() {
    for remove in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let state = dir.path().join("profile.snp");
        fs::create_dir(&base).unwrap();
        let old = synced_existing_file_entry(&base, "file.txt", b"old");
        let change = if remove {
            Change::Removed(old.clone())
        } else {
            let mut new = old.clone();
            new.set_mode(0o600);
            Change::Modified(old.clone(), new)
        };
        let actions = vec![Action::Local(change)];
        start_test_attempt(&state, &base, &actions);

        test_applier(base.clone(), actions, vec![old], Some(state.clone()))
            .finish()
            .unwrap();

        assert!(marker_staged_paths(&state).is_empty());
        assert!(stage_directories(&base).is_empty());
    }
}

#[test]
fn diffs_and_directory_replacement_apply_metadata_before_publication() {
    let diff_dir = tempfile::tempdir().unwrap();
    let diff_base = diff_dir.path().to_path_buf();
    let old = synced_existing_file_entry(&diff_base, "file.txt", b"old");
    let new = test_file_entry_with_mode("file.txt", b"new!", 0o000);
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    let details = vec![TestDetail::Diff(b"new!")];
    let mut all_old = vec![old];

    apply_details(&diff_base, &actions, &details, &mut all_old).unwrap();
    assert_eq!(mode(&diff_base.join("file.txt")), 0o000);
    assert_eq!(fs::metadata(diff_base.join("file.txt")).unwrap().mtime(), 0);

    let replacement_dir = tempfile::tempdir().unwrap();
    let replacement_base = replacement_dir.path().to_path_buf();
    fs::create_dir(replacement_base.join("path")).unwrap();
    let old = synced_existing_dir_entry(&replacement_base, "path");
    let new = test_file_entry_with_mode("path", b"replacement", 0o400);
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    let details = vec![TestDetail::Contents(b"replacement")];
    let mut all_old = vec![old];

    apply_details(&replacement_base, &actions, &details, &mut all_old).unwrap();
    assert_eq!(mode(&replacement_base.join("path")), 0o400);
    assert_eq!(
        fs::metadata(replacement_base.join("path")).unwrap().mtime(),
        0
    );
}

#[test]
fn apply_parent_directories_are_created_private_without_broadening_existing_ones() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    fs::set_permissions(base, fs::Permissions::from_mode(0o711)).unwrap();

    ensure_parent_directory_staged(&base.join("one/two/file.txt"), &mut test_ledger()).unwrap();

    assert_eq!(mode(base), 0o711);
    assert_eq!(mode(&base.join("one")), 0o700);
    assert_eq!(mode(&base.join("one/two")), 0o700);
}

#[test]
fn apply_verifies_diff_source_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::write(base.join("file.txt"), b"bad").unwrap();
    let old = test_file_entry("file.txt", b"old");
    let new = test_file_entry("file.txt", b"new!");
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    let details = vec![TestDetail::Diff(b"new!")];
    let mut all_old = vec![old];

    let error = apply_details(&base, &actions, &details, &mut all_old)
        .unwrap_err()
        .to_string();

    assert!(error.contains("diff source"), "{}", error);
    assert_eq!(fs::read(base.join("file.txt")).unwrap(), b"bad");
}

#[test]
fn apply_verifies_diff_output_before_rename() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::write(base.join("file.txt"), b"old").unwrap();
    let old = test_file_entry("file.txt", b"old");
    let new = test_file_entry("file.txt", b"new!");
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    let details = vec![TestDetail::Diff(b"bad!")];
    let mut all_old = vec![old];

    let error = apply_details(&base, &actions, &details, &mut all_old)
        .unwrap_err()
        .to_string();

    assert!(error.contains("file output"), "{}", error);
    assert_eq!(fs::read(base.join("file.txt")).unwrap(), b"old");
}

#[test]
fn apply_rechecks_removed_file_before_delete() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let old = synced_existing_file_entry(&base, "file.txt", b"old");
    fs::write(base.join("file.txt"), b"bad").unwrap();
    let actions = vec![Action::Local(Change::Removed(old.clone()))];
    let mut all_old = vec![old];

    let error = apply_details(&base, &actions, &Vec::new(), &mut all_old)
        .unwrap_err()
        .to_string();

    assert!(error.contains("staged commit target"), "{}", error);
    assert_eq!(fs::read(base.join("file.txt")).unwrap(), b"bad");
}

#[test]
fn apply_ignores_symlink_mode_when_rechecking_removed_target() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    std::os::unix::fs::symlink("target", base.join("link")).unwrap();
    let meta = fs::symlink_metadata(base.join("link")).unwrap();
    let mismatched_mode = meta.mode() ^ 0o022;
    let old = Entry::test_symlink_with_mode_and_mtime(
        PathBuf::from("link"),
        PathBuf::from("target"),
        mismatched_mode,
        meta.mtime(),
    );
    let actions = vec![Action::Local(Change::Removed(old.clone()))];
    let mut all_old = vec![old];

    apply_details(&base, &actions, &Vec::new(), &mut all_old).unwrap();

    assert!(fs::symlink_metadata(base.join("link")).is_err());
    assert!(all_old.is_empty());
}

#[test]
fn removing_directory_does_not_follow_removed_child_symlink() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let target = dir.path().join("target");
    fs::create_dir_all(base.join("removed")).unwrap();
    fs::create_dir(&target).unwrap();
    fs::write(target.join("keep.txt"), b"keep").unwrap();
    std::os::unix::fs::symlink(&target, base.join("removed/link")).unwrap();

    let removed_dir = synced_existing_dir_entry(&base, "removed");
    let link_metadata = fs::symlink_metadata(base.join("removed/link")).unwrap();
    let removed_link = Entry::test_symlink_with_mode_and_mtime(
        PathBuf::from("removed/link"),
        target.clone(),
        link_metadata.mode(),
        link_metadata.mtime(),
    );
    let actions = vec![
        Action::Local(Change::Removed(removed_dir.clone())),
        Action::Local(Change::Removed(removed_link.clone())),
    ];

    preflight_apply(&base, &actions).unwrap();
    let report = preflight_apply_report(&base, &actions, None, ApplyOptions::default()).unwrap();
    assert!(report.blockers.is_empty());

    let mut all_old = vec![removed_dir, removed_link];
    apply_details(&base, &actions, &Vec::new(), &mut all_old).unwrap();

    assert!(!base.join("removed").exists());
    assert_eq!(fs::read(target.join("keep.txt")).unwrap(), b"keep");
    assert!(all_old.is_empty());
}

#[test]
fn staged_directory_symlink_replacement_preserves_late_entries() {
    for replace_after_removal in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let target = dir.path().join("outside");
        fs::create_dir_all(base.join("runs")).unwrap();
        fs::create_dir(&target).unwrap();
        fs::write(target.join("keep"), b"outside contents").unwrap();
        let old = synced_existing_dir_entry(&base, "runs");
        let new = Entry::test_symlink(PathBuf::from("runs"), target.clone());
        let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
        let mut prepared = test_applier(base.clone(), actions, vec![old], None)
            .prepare()
            .unwrap();
        assert!(fs::symlink_metadata(base.join("runs")).unwrap().is_dir());

        let late_entry = if replace_after_removal {
            let path = base.join("runs");
            let replacement = path.clone();
            prepared.after_namespace_mutation_hook = Some(Arc::new(move |mutated| {
                if mutated == replacement {
                    fs::write(&replacement, b"racing entry")?;
                }
                Ok(())
            }));
            path
        } else {
            let path = base.join("runs/late-child");
            fs::write(&path, b"racing entry").unwrap();
            path
        };

        assert!(prepared.commit_entries().is_err());
        assert_eq!(fs::read(late_entry).unwrap(), b"racing entry");
        assert_eq!(fs::read(target.join("keep")).unwrap(), b"outside contents");
    }
}

#[test]
fn apply_rechecks_added_file_destination_before_rename() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::write(base.join("file.txt"), b"race").unwrap();
    let entry = test_file_entry("file.txt", b"new");
    let actions = vec![Action::Local(Change::Added(entry))];
    let details = vec![TestDetail::Contents(b"new")];
    let mut all_old = Vec::new();

    let error = apply_details(&base, &actions, &details, &mut all_old)
        .unwrap_err()
        .to_string();

    assert!(
        error.contains("appeared after staged preparation"),
        "{}",
        error
    );
    assert_eq!(fs::read(base.join("file.txt")).unwrap(), b"race");
}

/// Targets are checked again when their turn comes, after the whole plan was.
#[test]
fn commits_recheck_targets_changed_by_others_in_the_meantime() {
    type Case = (fn(Entry) -> Change, &'static str);
    let cases: [Case; 3] = [
        (Change::Removed, "remove target"),
        (
            |old| {
                let mut new = old.clone();
                new.set_mode(0o100600);
                Change::Modified(old, new)
            },
            "metadata target",
        ),
        (
            |old| Change::Modified(old, test_file_entry("target", b"new")),
            "rename target",
        ),
    ];
    for (change, expected) in cases {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().to_path_buf();
        let earlier = synced_existing_file_entry(&base, "earlier", b"x");
        let old = synced_existing_file_entry(&base, "target", b"old");
        let actions = vec![
            Action::Local(Change::Removed(earlier)),
            Action::Local(change(old)),
        ];
        let edits_contents = apply_detail_kind(&actions[1]).is_some();
        let mut applier = test_applier(base.clone(), actions, Vec::new(), None);
        if edits_contents {
            stream_literal_diff(&mut applier, 1, b"new").unwrap();
        }
        let mut prepared = applier.prepare().unwrap();
        let target = base.join("target");
        prepared.after_namespace_mutation_hook = Some(Arc::new({
            let target = target.clone();
            move |path| {
                if path.ends_with("earlier") {
                    fs::write(&target, b"race")?;
                }
                Ok(())
            }
        }));

        let error = prepared.commit_entries().unwrap_err();

        assert!(error.to_string().contains(expected), "{:#}", error);
        assert_eq!(fs::read(&target).unwrap(), b"race");
    }
}

#[test]
fn apply_rechecks_directory_metadata_target_before_update() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let dirname = base.join("dir");
    fs::create_dir(&dirname).unwrap();
    let old = update_meta(&dirname, &Entry::test_dir(PathBuf::from("dir"))).unwrap();
    let new = old.clone();
    let mut perms = fs::metadata(&dirname).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&dirname, perms).unwrap();
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    let mut all_old = vec![old];

    let error = apply_details(&base, &actions, &Vec::new(), &mut all_old)
        .unwrap_err()
        .to_string();

    assert!(error.contains("staged commit target"), "{}", error);
    assert_eq!(
        fs::metadata(&dirname).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn streaming_diff_rechecks_destination_before_rename() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let old = synced_existing_file_entry(&base, "file.txt", b"old");
    let new = test_file_entry("file.txt", b"new!");
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    let mut applier = test_applier(base.clone(), actions, vec![old], None);

    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::DiffBegin,
        })
        .unwrap();
    fs::write(base.join("file.txt"), b"race").unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::DiffBytes(b"new!".to_vec()),
        })
        .unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::DiffEnd,
        })
        .unwrap();
    let error = applier.finish().unwrap_err().to_string();

    assert!(error.contains("staged commit target"), "{}", error);
    assert_eq!(fs::read(base.join("file.txt")).unwrap(), b"race");
}

#[test]
fn streaming_diff_allows_empty_source_copy_at_eof() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let old = synced_existing_file_entry(&base, "file.txt", b"");
    let new = test_file_entry("file.txt", b"new");
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    let mut applier = test_applier(base.clone(), actions, vec![old], None);

    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::DiffBegin,
        })
        .unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::DiffBytes(b"new".to_vec()),
        })
        .unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::DiffCopy { offset: 0, len: 4 },
        })
        .unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::DiffEnd,
        })
        .unwrap();

    let new_entries = applier.finish().unwrap();
    assert_eq!(fs::read(base.join("file.txt")).unwrap(), b"new");
    assert_eq!(new_entries.len(), 1);
}

#[test]
fn streaming_file_rechecks_added_destination_before_rename() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::write(base.join("file.txt"), b"race").unwrap();
    let entry = test_file_entry("file.txt", b"new");
    let actions = vec![Action::Local(Change::Added(entry))];
    let mut applier = test_applier(base.clone(), actions, Vec::new(), None);

    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileBegin,
        })
        .unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileBytes(b"new".to_vec()),
        })
        .unwrap();
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileEnd,
        })
        .unwrap();
    let error = applier.finish().unwrap_err().to_string();

    assert!(
        error.contains("appeared after staged preparation"),
        "{}",
        error
    );
    assert_eq!(fs::read(base.join("file.txt")).unwrap(), b"race");
}

#[test]
fn detail_applier_rejects_backward_action_indices() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let first = test_file_entry("a.txt", b"a");
    let second = test_file_entry("b.txt", b"b");
    let actions = vec![
        Action::Local(Change::Added(first)),
        Action::Local(Change::Added(second)),
    ];
    let state = test_state_path();
    start_test_attempt(&state, &base, &actions);
    let mut applier = test_applier(base, actions, Vec::new(), Some(state.clone()));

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
    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileEnd,
        })
        .unwrap();
    let stage_path = applier
        .staging
        .as_ref()
        .expect("staging area exists while output is pending")
        .path()
        .to_path_buf();
    let error = applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileBegin,
        })
        .unwrap_err()
        .to_string();

    assert!(error.contains("already processed"), "{}", error);
    drop(applier);
    recovery::abort(&state, TEST_ATTEMPT_ID).unwrap();
    assert!(!stage_path.exists());
}

#[test]
fn detail_applier_rejects_file_frames_for_diff_actions() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::write(base.join("a.txt"), b"old").unwrap();
    let old = test_file_entry("a.txt", b"old");
    let new = test_file_entry("a.txt", b"new!");
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    let mut applier = test_applier(base, actions, vec![old], None);

    let error = applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileBegin,
        })
        .unwrap_err()
        .to_string();

    assert!(error.contains("unexpected detail kind"), "{}", error);
}

#[test]
fn apply_added_file_creates_missing_parent_directories() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let path = PathBuf::from(".git/refs/remotes/origin/main");
    let contents = b"commit-id\n";
    let actions = vec![Action::Local(Change::Added(test_file_entry(
        ".git/refs/remotes/origin/main",
        contents,
    )))];
    let details = [TestDetail::Contents(contents)];
    let mut all_old = Vec::new();

    preflight_apply(&base, &actions).unwrap();
    apply_details(&base, &actions, &details, &mut all_old).unwrap();

    assert_eq!(fs::read(base.join(path)).unwrap(), contents);
}

#[test]
fn staging_refuses_hard_links_that_no_wave_has_space_for() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let actions = vec![Action::Local(metadata_change(&base, "file", b"x", 0o600))];
    fs::hard_link(base.join("file"), base.join("alias")).unwrap();
    for (planned, refused) in [
        (HashSet::new(), true),
        (HashSet::from([PathBuf::from("file")]), false),
    ] {
        start_attempt(&state, &base, &actions, "attempt");
        let prepared = DetailApplier::new(
            SyncRoot::open(&base).unwrap(),
            actions.clone(),
            Vec::new(),
            state.clone(),
            "attempt".to_string(),
            None,
            ApplyOptions::default(),
            StagingPolicy {
                limit_bytes: None,
                reserve: StagingReserve::Bytes(0),
            },
            planned,
        )
        .prepare();
        assert_eq!(prepared.is_err(), refused);
        match prepared {
            Ok(prepared) => prepared.abort().unwrap(),
            Err(error) => {
                assert!(error.to_string().contains("staging space"), "{}", error);
                // Nothing was staged.
                assert_eq!(fs::read_dir(&base).unwrap().count(), 2);
                recovery::abort(&state, "attempt").unwrap();
            }
        }
    }
}

#[test]
fn hard_linked_metadata_changes_verify_the_copied_contents() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let actions = vec![Action::Local(metadata_change(base, "file", b"old", 0o600))];
    fs::hard_link(base.join("file"), base.join("alias")).unwrap();
    fs::write(base.join("alias"), b"new").unwrap();

    let state = test_state_path();
    start_test_attempt(&state, base, &actions);
    let error = test_applier(base.to_path_buf(), actions, Vec::new(), Some(state.clone()))
        .prepare()
        .err()
        .unwrap();

    assert!(format!("{error:#}").contains("mismatch"), "{:#}", error);
    recovery::abort(&state, TEST_ATTEMPT_ID).unwrap();
    assert_eq!(fs::read_dir(base).unwrap().count(), 2);
}

#[test]
fn metadata_changes_isolate_hard_linked_symlinks() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    std::os::unix::fs::symlink("target", base.join("link")).unwrap();
    let link = |mtime| {
        Entry::test_symlink_with_mode_and_mtime(
            PathBuf::from("link"),
            PathBuf::from("target"),
            0o120777,
            mtime,
        )
    };
    let old = update_meta(&base.join("link"), &link(111)).unwrap();
    fs::hard_link(base.join("link"), base.join("alias")).unwrap();
    let error = update_meta(&base.join("link"), &link(333)).unwrap_err();
    assert!(error.to_string().contains("another hard link"), "{}", error);
    let actions = vec![Action::Local(Change::Modified(old, link(222)))];

    test_applier(base.to_path_buf(), actions, Vec::new(), None)
        .finish()
        .unwrap();

    let mtime = |name: &str| fs::symlink_metadata(base.join(name)).unwrap().mtime();
    assert_eq!((mtime("link"), mtime("alias")), (222, 111));
}

#[test]
fn applies_change_metadata_and_remove_entries_below_a_read_only_directory() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    fs::create_dir_all(base.join("dir/removed-dir")).unwrap();
    let link = |mtime| {
        Entry::test_symlink_with_mode_and_mtime(
            PathBuf::from("dir/link"),
            PathBuf::from("target"),
            0o120777,
            mtime,
        )
    };
    std::os::unix::fs::symlink("target", base.join("dir/link")).unwrap();
    let old_link = update_meta(&base.join("dir/link"), &link(111)).unwrap();
    let link_inode = fs::symlink_metadata(base.join("dir/link")).unwrap().ino();
    let file = metadata_change(&base, "dir/file", b"contents", 0o600);
    let alias = metadata_change(&base, "dir/file-alias", b"contents", 0o640);
    fs::remove_file(base.join("dir/file-alias")).unwrap();
    fs::hard_link(base.join("dir/file"), base.join("dir/file-alias")).unwrap();
    fs::hard_link(base.join("dir/file"), base.join("excluded")).unwrap();
    let excluded = fs::metadata(base.join("excluded")).unwrap();
    let removed = synced_existing_file_entry(&base, "dir/removed", b"x");
    let removed_dir = synced_existing_dir_entry(&base, "dir/removed-dir");
    let mut new_link = link(333);
    new_link = Entry::test_symlink_with_mode_and_mtime(
        PathBuf::from("dir/new-link"),
        PathBuf::from("target"),
        new_link.mode(),
        333,
    );
    let actions = vec![
        Action::Local(file),
        Action::Local(alias),
        Action::Local(Change::Modified(old_link, link(222))),
        Action::Local(Change::Added(Entry::test_dir(PathBuf::from("dir/new-dir")))),
        Action::Local(Change::Added(new_link)),
        Action::Local(Change::Removed(removed)),
        Action::Local(Change::Removed(removed_dir)),
    ];
    fs::set_permissions(base.join("dir"), fs::Permissions::from_mode(0o555)).unwrap();
    preflight_apply(&base, &actions).unwrap();

    apply_details(&base, &actions, &Vec::new(), &mut Vec::new()).unwrap();

    assert_eq!(mode(&base.join("dir")), 0o555);
    fs::set_permissions(base.join("dir"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(mode(&base.join("dir/file")), 0o600);
    assert_eq!(mode(&base.join("dir/file-alias")), 0o640);
    let after = fs::metadata(base.join("excluded")).unwrap();
    assert_eq!(
        (after.mode(), after.ino(), after.nlink()),
        (excluded.mode(), excluded.ino(), 1)
    );
    let updated = fs::symlink_metadata(base.join("dir/link")).unwrap();
    assert_eq!((updated.mtime(), updated.ino()), (222, link_inode));
    assert!(base.join("dir/new-dir").is_dir());
    assert!(base.join("dir/new-link").symlink_metadata().is_ok());
    assert!(!base.join("dir/removed").exists());
    assert!(!base.join("dir/removed-dir").exists());
}

#[test]
fn applies_replace_nested_directories_with_files_and_symlinks() {
    for symlink in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let outside = dir.path().join("outside");
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::create_dir_all(base.join("item/sub")).unwrap();
        let file = synced_existing_file_entry(&base, "item/sub/file", b"old");
        let sub = synced_existing_dir_entry(&base, "item/sub");
        let item = synced_existing_dir_entry(&base, "item");
        let (new, details) = if symlink {
            let link = Entry::test_symlink(PathBuf::from("item"), outside.clone());
            (link, Vec::new())
        } else {
            let contents = TestDetail::Contents(b"new");
            (test_file_entry("item", b"new"), vec![contents])
        };
        let actions = vec![
            Action::Local(Change::Modified(item, new)),
            Action::Local(Change::Removed(sub)),
            Action::Local(Change::Removed(file)),
        ];
        preflight_apply(&base, &actions).unwrap();

        let mut entries = Vec::new();
        apply_details(&base, &actions, &details, &mut entries).unwrap();

        assert_eq!(entries.len(), 1);
        if symlink {
            assert_eq!(fs::read_link(base.join("item")).unwrap(), outside);
        } else {
            assert_eq!(fs::read(base.join("item")).unwrap(), b"new");
        }
    }
}

#[test]
fn directories_replaced_during_a_sync_do_not_redirect_it() {
    let dir = tempfile::tempdir().unwrap();
    let (base, outside) = (dir.path().join("base"), dir.path().join("outside"));
    fs::create_dir_all(base.join("dir/sub")).unwrap();
    fs::create_dir_all(outside.join("sub")).unwrap();
    let (contents, entry) = (b"synced", test_file_entry("dir/sub/file", b"synced"));
    let actions = vec![Action::Local(Change::Added(entry))];
    let state = test_state_path();
    start_test_attempt(&state, &base, &actions);
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state));
    for payload in [
        DetailPayload::FileBegin,
        DetailPayload::FileBytes(contents.to_vec()),
        DetailPayload::FileEnd,
    ] {
        applier
            .apply_frame(DetailFrame {
                action_index: 0,
                payload,
            })
            .unwrap();
    }
    let prepared = applier.prepare().unwrap();

    fs::rename(base.join("dir"), base.join("moved")).unwrap();
    std::os::unix::fs::symlink(&outside, base.join("dir")).unwrap();

    let error = prepared.commit_entries().unwrap_err();
    assert!(format!("{error:#}").contains("symlink"), "{:#}", error);
    assert!(!outside.join("sub/file").exists());
    assert!(!base.join("moved/sub/file").exists());
}
