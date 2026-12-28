use std::os::unix::fs::OpenOptionsExt;

use crate::actions::Action;
use crate::journal::journal_path;
use crate::scan::Change;
use crate::sync::stream::{DetailFrame, DetailPayload};
use crate::sync::testing::{
    marker_staged_paths, mode, start_test_attempt, test_applier, test_file_entry, test_staging,
};

use super::*;

#[test]
fn stage_mode_normalization_is_descriptor_relative() {
    let dir = tempfile::tempdir().unwrap();
    let parent = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir.path())
        .unwrap();
    let name = std::ffi::CString::new("stage").unwrap();
    cvt(unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), 0o000) }).unwrap();
    let created = fstatat_nofollow(parent.as_raw_fd(), &name).unwrap();
    let retained =
        open_new_stage_for_access(&parent, &name, &created, &dir.path().join("stage")).unwrap();

    normalize_stage_directory_mode(
        &parent,
        &name,
        &retained,
        &created,
        &dir.path().join("stage"),
    )
    .unwrap();

    assert_eq!(mode(&dir.path().join("stage")) & 0o7777, 0o700);
}

#[test]
fn stage_parent_permissions_are_restored_immediately_after_creation() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    fs::create_dir(&parent).unwrap();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o500)).unwrap();

    let staging = test_staging(&parent).unwrap();

    assert_eq!(mode(&parent), 0o500);
    assert!(staging.path().exists());
    staging.finish().unwrap();
    assert_eq!(mode(&parent), 0o500);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn stage_drop_cleans_up_under_restrictive_parent_mode() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let staging = test_staging(&parent).unwrap();
    let stage_path = staging.path().to_path_buf();
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o000)).unwrap();

    drop(staging);

    assert_eq!(mode(&parent), 0o000);
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(!stage_path.exists());
}

#[test]
fn parent_path_swap_after_staging_cannot_report_success_and_keeps_marker() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let parent = base.join("parent");
    let moved_parent = base.join("moved-parent");
    let state = dir.path().join("profile.snp");
    fs::create_dir_all(&parent).unwrap();
    let entry = test_file_entry("parent/out.txt", b"contents");
    let actions = vec![Action::Local(Change::Added(entry.clone()))];
    start_test_attempt(&state, &base, &actions);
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
            payload: DetailPayload::FileBytes(b"contents".to_vec()),
        })
        .unwrap();
    fs::rename(&parent, &moved_parent).unwrap();
    fs::create_dir(&parent).unwrap();

    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileEnd,
        })
        .unwrap();
    let error = applier.finish().unwrap_err();

    assert!(
        error.to_string().contains("output parent directory path"),
        "{}",
        error
    );
    assert!(!parent.join("out.txt").exists());
    assert!(!moved_parent.join("out.txt").exists());
    let marker = fs::read_to_string(journal_path(&state).unwrap()).unwrap();
    assert!(marker.contains("stage-entry: "), "{}", marker);
    assert!(
        !marker.contains("committed-step: rename-file"),
        "{}",
        marker
    );
}

#[test]
fn published_parent_swap_before_phase_finish_keeps_marker() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let stable_parent = base.join("stable");
    let swapped_parent = base.join("swapped");
    let moved_parent = base.join("moved-swapped");
    let state = dir.path().join("profile.snp");
    fs::create_dir_all(&stable_parent).unwrap();
    fs::create_dir(&swapped_parent).unwrap();
    let entries = [
        test_file_entry("stable/first.txt", b"first"),
        test_file_entry("swapped/second.txt", b"second"),
    ];
    let actions = entries
        .iter()
        .cloned()
        .map(|entry| Action::Local(Change::Added(entry)))
        .collect::<Vec<_>>();
    start_test_attempt(&state, &base, &actions);
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
    applier.output_batch.config.max_files = 1;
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
    }
    fs::rename(&swapped_parent, &moved_parent).unwrap();
    fs::create_dir(&swapped_parent).unwrap();

    let error = applier.finish().unwrap_err();

    assert!(
        error.to_string().contains("output parent directory path"),
        "{}",
        error
    );
    assert!(!moved_parent.join("second.txt").exists());
    assert!(!swapped_parent.join("second.txt").exists());
    assert!(journal_path(&state).unwrap().exists());
    let marker = fs::read_to_string(journal_path(&state).unwrap()).unwrap();
    assert!(marker.contains("stage-entry: "), "{}", marker);
}

#[test]
fn streamed_stage_path_swap_rejects_publication_and_keeps_phase_marker() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let entry = test_file_entry("out.txt", b"contents");
    let actions = vec![Action::Local(Change::Added(entry))];
    start_test_attempt(&state, &base, &actions);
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
            payload: DetailPayload::FileBytes(b"contents".to_vec()),
        })
        .unwrap();
    let stage_path = applier.staging.as_ref().unwrap().path().to_path_buf();
    let moved_stage = base.join("moved-stage");
    fs::rename(&stage_path, &moved_stage).unwrap();
    fs::create_dir(&stage_path).unwrap();

    applier
        .apply_frame(DetailFrame {
            action_index: 0,
            payload: DetailPayload::FileEnd,
        })
        .unwrap();
    let error = applier.finish().unwrap_err();

    assert!(
        error
            .to_string()
            .contains("no longer refers to the retained directory"),
        "{}",
        error
    );
    assert!(!base.join("out.txt").exists());
    assert_eq!(marker_staged_paths(&state), vec![stage_path.clone()]);
    assert!(journal_path(&state).unwrap().exists());
    // The marker keeps owning the output, wherever its directory went.
    assert_eq!(fs::read_dir(moved_stage).unwrap().count(), 1);
}
