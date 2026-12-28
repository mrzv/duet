use std::path::PathBuf;
use std::sync::Arc;

use crate::actions::Action;
use crate::scan::Change;
use crate::sync::change::change_output_entry;
use crate::sync::testing::{
    changes_after_delayed_save, metadata_change, mode, synced_existing_file_entry, test_applier,
    test_file_entry, test_file_entry_with_mode, test_ledger, test_root, update_meta,
};

use super::*;

#[tokio::test]
async fn touches_racing_metadata_updates_are_found_despite_delayed_snapshot() {
    let touch = |path: &Path| {
        filetime::set_symlink_file_times(
            path,
            filetime::FileTime::zero(),
            filetime::FileTime::from_unix_time(1234, 0),
        )
        .unwrap();
    };
    let dir = tempfile::tempdir().unwrap();
    for (name, entry) in [("file", test_file_entry("target", b"synced"))] {
        for touched in [false, true] {
            let base = dir.path().join(format!("{}-{}", name, touched));
            fs::create_dir(&base).unwrap();
            let path = base.join("target");
            fs::write(&path, b"synced").unwrap();

            // Touch after the update, but before the entry is recorded.
            let updated = update_file_meta_with_hook(&test_root(), &path, &entry, || {
                if touched {
                    touch(&path);
                }
                Ok(())
            })
            .unwrap();

            assert_eq!(updated.mtime(), entry.mtime(), "{}", name);
            let changes = changes_after_delayed_save(&base, updated).await;
            if touched {
                assert!(
                    matches!(&changes[..], [Change::Modified(_, new)] if new.mtime() == 1234),
                    "{} {:?}",
                    name,
                    changes
                );
            } else {
                assert!(changes.is_empty(), "{} {:?}", name, changes);
            }
        }
    }

    // Staged updates of directories keep the requested mtime too, and those of
    // symlinks fail.
    let mut ledger = test_ledger();
    ledger.after_namespace_mutation_hook = Some(Arc::new(move |path: &Path| {
        touch(path);
        Ok(())
    }));
    let directory = dir.path().join("directory");
    fs::create_dir(&directory).unwrap();
    let entry = Entry::test_dir(PathBuf::from("directory"));
    let updated = update_meta_staged(&directory, &entry, &mut ledger).unwrap();
    assert_eq!(fs::metadata(&directory).unwrap().mtime(), 1234);
    assert_eq!(updated.mtime(), entry.mtime());
    let link = dir.path().join("link");
    std::os::unix::fs::symlink("elsewhere", &link).unwrap();
    let entry = Entry::test_symlink(PathBuf::from("link"), PathBuf::from("elsewhere"));
    let error = update_meta_staged(&link, &entry, &mut ledger).unwrap_err();
    assert!(error.to_string().contains("requested mtime"), "{:#}", error);
}

#[test]
fn metadata_update_syncs_targets_with_restrictive_modes() {
    let dir = tempfile::tempdir().unwrap();
    let file_path = dir.path().join("file");
    fs::write(&file_path, b"contents").unwrap();
    let file_entry = test_file_entry_with_mode("file", b"contents", 0o000);
    update_meta(&file_path, &file_entry).unwrap();
    assert_eq!(mode(&file_path), 0o000);

    let directory_path = dir.path().join("directory");
    fs::create_dir(&directory_path).unwrap();
    let mut directory_entry = Entry::test_dir(PathBuf::from("directory"));
    directory_entry.set_mode(0o000);
    update_meta(&directory_path, &directory_entry).unwrap();
    assert_eq!(mode(&directory_path), 0o000);

    let unreadable_path = dir.path().join("unreadable");
    fs::write(&unreadable_path, b"contents").unwrap();
    fs::set_permissions(&unreadable_path, fs::Permissions::from_mode(0o000)).unwrap();
    let unreadable_entry = test_file_entry_with_mode("unreadable", b"contents", 0o400);
    update_meta(&unreadable_path, &unreadable_entry).unwrap();
    assert_eq!(mode(&unreadable_path), 0o400);
}

#[test]
fn synced_mode_masks_file_type_bits() {
    assert_eq!(synced_mode(0o100644), 0o644);
    assert_eq!(synced_mode(0o40755), 0o755);
    assert_eq!(synced_mode(0o104755), 0o4755);
}

#[test]
fn metadata_updates_refuse_hard_links_made_during_the_commit() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let removed = synced_existing_file_entry(base, "earlier", b"x");
    let change = metadata_change(base, "file", b"x", 0o600);
    let new = change_output_entry(&change).unwrap().clone();
    let original = mode(&base.join("file"));
    let actions = vec![
        Action::Local(Change::Removed(removed)),
        Action::Local(change),
    ];
    let mut prepared = test_applier(base.to_path_buf(), actions, Vec::new(), None)
        .prepare()
        .unwrap();
    let (file, alias) = (base.join("file"), base.join("alias"));
    prepared.after_namespace_mutation_hook = Some(Arc::new({
        let (file, alias) = (file.clone(), alias.clone());
        move |path| {
            if path.ends_with("earlier") {
                fs::hard_link(&file, &alias)?;
            }
            Ok(())
        }
    }));

    let error = prepared.commit_entries().unwrap_err();

    assert!(error.to_string().contains("another hard link"), "{}", error);
    assert_eq!(mode(&alias), original);
    // Updating the metadata in place repeats that check.
    let error = update_meta(&file, &new).unwrap_err();
    assert!(error.to_string().contains("another hard link"), "{}", error);
    fs::set_permissions(&file, fs::Permissions::from_mode(0o000)).unwrap();
    assert!(update_meta(&file, &new).is_err());
    assert_eq!(mode(&alias), 0o000);
}

#[test]
fn metadata_can_be_set_on_files_their_owner_cannot_access() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, b"contents").unwrap();
    for requested in [0o000, 0o644] {
        fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
        let mut entry = test_file_entry("file", b"contents");
        entry.set_mode(0o100000 | requested);

        update_meta(&path, &entry).unwrap();

        let metadata = fs::metadata(&path).unwrap();
        assert_eq!(metadata.mode() & 0o7777, requested);
        assert_eq!(metadata.mtime(), entry.mtime());
    }
}
