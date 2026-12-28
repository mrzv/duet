use crate::scan::{Change, DirEntryWithMeta as Entry};
use crate::sync::directory::WritableDirGuard;
use crate::sync::testing::{
    metadata_change, preflight_apply, preflight_apply_report, test_file_entry, test_root,
    update_meta,
};

use super::*;

#[test]
fn preflight_allows_creatable_parent_for_added_file() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let actions = vec![Action::Local(Change::Added(Entry::test_file(
        PathBuf::from(".git/refs/remotes/origin/main"),
        0,
    )))];

    preflight_apply(&base, &actions).unwrap();
}

#[test]
fn preflight_checks_the_parents_of_hard_links_that_are_replaced() {
    let link = |mtime| {
        Entry::test_symlink_with_mode_and_mtime(
            PathBuf::from("dir/entry"),
            PathBuf::from("target"),
            0o120777,
            mtime,
        )
    };
    for symlink in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let parent = base.join("dir");
        fs::create_dir_all(&parent).unwrap();
        let change = if symlink {
            std::os::unix::fs::symlink("target", parent.join("entry")).unwrap();
            let old = update_meta(&parent.join("entry"), &link(111)).unwrap();
            Change::Modified(old, link(222))
        } else {
            metadata_change(&base, "dir/entry", b"x", 0o600)
        };
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o555)).unwrap();
        // The other side is to take over that this directory is read-only.
        let old = Entry::test_dir(PathBuf::from("dir"));
        let mut new = old.clone();
        new.set_mode(libc::S_IFDIR as u32 | 0o555);
        let actions = vec![
            Action::Remote(Change::Modified(old, new)),
            Action::Local(change),
        ];

        preflight_apply(&base, &actions).unwrap();
        fs::hard_link(parent.join("entry"), base.join("alias")).unwrap();
        let error = preflight_apply(&base, &actions).unwrap_err();

        assert!(error.to_string().contains("is not writable"), "{}", error);
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[test]
fn preflight_respects_the_owner_of_a_parent() {
    let parent = |path: &str| {
        let path = fs::canonicalize(path).unwrap();
        let metadata = SyncRoot::open(&path).unwrap().stat(&path).unwrap();
        // Without another user's directory, or as root, there is nothing to test.
        let usable = !is_owned(&metadata) && unsafe { libc::geteuid() } != 0;
        usable.then_some((path, metadata))
    };
    let preflight = |base: &PathBuf| {
        let entry = test_file_entry("duet-preflight-test-entry", b"x");
        preflight_apply(base, &vec![Action::Local(Change::Added(entry))])
    };
    // At least /usr usually is writable for its owner, but not for others.
    for path in ["/", "/usr"] {
        let Some((path, _)) = parent(path) else {
            continue;
        };
        let error = preflight(&path).unwrap_err();
        assert!(error.to_string().contains("not writable"), "{}", error);
        assert!(preflight_existing_writable_directory(&path, "directory").is_err());
    }
    if let Some((path, _)) = parent("/tmp") {
        preflight(&path).unwrap();
        preflight_existing_writable_directory(&path, "directory").unwrap();
        let (_, guard) = WritableDirGuard::new(&test_root(), &path, None).unwrap();
        assert!(guard.is_none());
    }
}

#[test]
fn preflight_never_looks_below_a_symlink_that_becomes_a_directory() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let outside = dir.path().join("outside");
    fs::create_dir_all(outside.join("sub")).unwrap();
    fs::create_dir(&base).unwrap();
    fs::write(outside.join("sub/file"), b"x").unwrap();
    fs::write(outside.join("sub/untracked"), b"x").unwrap();
    std::os::unix::fs::symlink(&outside, base.join("item")).unwrap();
    let replacement = Change::Modified(
        Entry::test_symlink_with_mode_and_mtime(
            PathBuf::from("item"),
            outside.clone(),
            0o120777,
            1,
        ),
        Entry::test_dir(PathBuf::from("item")),
    );
    let file = test_file_entry("item/sub/file", b"x");
    let edited = test_file_entry("item/sub/file", b"changed");
    let sub = Entry::test_dir(PathBuf::from("item/sub"));
    let conflict = |change: &Change| (change.clone(), change.clone());
    let actions = |below: Action| vec![Action::Local(replacement.clone()), below];
    let added = Change::Added(file.clone());
    let removed = Change::Removed(file.clone());

    for below in [
        Action::Local(added.clone()),
        Action::ResolvedLocal(conflict(&removed), added.clone()),
        // The directory stays on the other side, but this entry in it does not.
        Action::Remote(removed.clone()),
        Action::Identical(removed.clone(), removed.clone()),
    ] {
        preflight_apply(&base, &actions(below)).unwrap();
    }
    for below in [
        Action::Local(Change::Removed(sub)),
        Action::Local(removed.clone()),
        Action::ResolvedLocal(conflict(&added), removed),
        Action::Local(Change::Modified(file.clone(), file.clone())),
        Action::Local(Change::Modified(file.clone(), edited.clone())),
        Action::Remote(added.clone()),
        Action::Remote(Change::Modified(file, edited)),
        Action::Identical(added.clone(), added),
    ] {
        let actions = actions(below);
        for actions in [crate::actions::reverse(&actions), actions] {
            let options = ApplyOptions::default();
            for error in [
                preflight_apply(&base, &actions).unwrap_err(),
                preflight_apply_report(&base, &actions, None, options).unwrap_err(),
            ] {
                assert!(error.to_string().contains("cannot exist"), "{}", error);
            }
        }
    }
}
