use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};
use std::sync::Mutex;
use std::time::Duration;

use crate::journal::{self, journal_path, Phase};
use crate::recovery;
use crate::scan::DirEntryWithMeta as Entry;
use crate::sync::directory::directory_path_identity;
use crate::sync::metadata::{update_directory_meta_staged, update_meta_staged};
use crate::sync::output::TempOutput;
use crate::sync::plan::CommitPlan;
use crate::sync::removal::{
    prune_ignored_removal_blockers, remove_ignored_dir_all_same_device,
    remove_quarantined_ignored_path, ApplyOptions, RemovalBlockerPolicy, ScanPolicy,
};
use crate::sync::staging::StagingArea;
use crate::sync::testing::{
    journal_of, mode, preflight_apply, prepared_added_file, root_with_an_escape, stage_directories,
    start_attempt, stream_file, synced_existing_dir_entry, synced_existing_file_entry,
    test_applier, test_file_entry, test_ledger, test_root, update_meta, TEST_ATTEMPT_ID,
};

use super::*;

thread_local! {
    pub(super) static FAILING_REOPEN_STEPS: std::cell::Cell<&'static [ReopenStep]> =
        std::cell::Cell::new(&[]);
}

fn ledger_paths(ledger: &MutationDurabilityLedger) -> HashSet<PathBuf> {
    ledger.dirty.keys().cloned().collect()
}

fn dirty_directory(ledger: &mut MutationDurabilityLedger, directory: &Path) {
    let child = directory.join("ledger-child");
    let token = ledger.prepare_parent(&child).unwrap();
    fs::write(&child, b"x").unwrap();
    ledger.arm(token).unwrap();
    let token = ledger.prepare_parent(&child).unwrap();
    fs::remove_file(&child).unwrap();
    ledger.arm(token).unwrap();
}

fn install_parent_aba(
    ledger: &mut MutationDurabilityLedger,
    trigger: PathBuf,
    parent: PathBuf,
    saved: PathBuf,
    replacement: PathBuf,
    inspected_replacement: PathBuf,
) {
    let state = Arc::new(AtomicUsize::new(0));
    ledger.before_namespace_mutation_hook = Some({
        let state = Arc::clone(&state);
        let trigger = trigger.clone();
        let parent = parent.clone();
        let saved = saved.clone();
        let replacement = replacement.clone();
        Arc::new(move |path| {
            if path == trigger
                && state
                    .compare_exchange(0, 1, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
                    .is_ok()
            {
                fs::rename(&parent, &saved)?;
                fs::rename(&replacement, &parent)?;
            }
            Ok(())
        })
    });
    ledger.after_namespace_mutation_hook = Some({
        let state = Arc::clone(&state);
        Arc::new(move |path| {
            if path == trigger
                && state
                    .compare_exchange(1, 2, AtomicOrdering::SeqCst, AtomicOrdering::SeqCst)
                    .is_ok()
            {
                fs::rename(&parent, &inspected_replacement)?;
                fs::rename(&saved, &parent)?;
            }
            Ok(())
        })
    });
}

#[test]
fn staged_descriptor_relative_remove_defeats_parent_aba() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    let replacement = dir.path().join("replacement");
    let saved = dir.path().join("saved");
    let inspected = dir.path().join("inspected");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&replacement).unwrap();
    fs::write(parent.join("file"), b"a").unwrap();
    fs::write(replacement.join("file"), b"b").unwrap();
    let path = parent.join("file");
    let mut ledger = test_ledger();
    let token = ledger.prepare_parent(&path).unwrap();
    install_parent_aba(
        &mut ledger,
        path.clone(),
        parent.clone(),
        saved,
        replacement,
        inspected.clone(),
    );

    ledger.unlink_staged(token, 0).unwrap();

    assert!(!path.exists());
    assert_eq!(fs::read(inspected.join("file")).unwrap(), b"b");
    assert!(ledger.dirty.contains_key(&parent));
}

#[test]
fn staged_descriptor_relative_symlink_create_defeats_parent_aba() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    let replacement = dir.path().join("replacement");
    let saved = dir.path().join("saved");
    let inspected = dir.path().join("inspected");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&replacement).unwrap();
    let path = parent.join("link");
    let mut ledger = test_ledger();
    let token = ledger.prepare_parent(&path).unwrap();
    install_parent_aba(
        &mut ledger,
        path.clone(),
        parent.clone(),
        saved,
        replacement,
        inspected.clone(),
    );

    ledger.symlink_staged(token, Path::new("target")).unwrap();

    assert_eq!(fs::read_link(&path).unwrap(), Path::new("target"));
    assert!(!inspected.join("link").exists());
    assert!(ledger.dirty.contains_key(&parent));
}

#[test]
fn staged_descriptor_relative_symlink_metadata_defeats_parent_aba() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    let replacement = dir.path().join("replacement");
    let saved = dir.path().join("saved");
    let inspected = dir.path().join("inspected");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&replacement).unwrap();
    let path = parent.join("link");
    let replacement_path = replacement.join("link");
    std::os::unix::fs::symlink("target", &path).unwrap();
    std::os::unix::fs::symlink("target", &replacement_path).unwrap();
    filetime::set_symlink_file_times(
        &path,
        filetime::FileTime::from_unix_time(111, 0),
        filetime::FileTime::from_unix_time(111, 0),
    )
    .unwrap();
    filetime::set_symlink_file_times(
        &replacement_path,
        filetime::FileTime::from_unix_time(222, 0),
        filetime::FileTime::from_unix_time(222, 0),
    )
    .unwrap();
    let entry = Entry::test_symlink_with_mode_and_mtime(
        PathBuf::from("link"),
        PathBuf::from("target"),
        0o120777,
        333,
    );
    let mut ledger = test_ledger();
    install_parent_aba(
        &mut ledger,
        path.clone(),
        parent.clone(),
        saved,
        replacement,
        inspected.clone(),
    );

    update_meta_staged(&path, &entry, &mut ledger).unwrap();

    let updated = fs::symlink_metadata(&path).unwrap();
    let untouched = fs::symlink_metadata(inspected.join("link")).unwrap();
    assert_eq!(updated.atime(), 111);
    assert_eq!(updated.mtime(), 333);
    assert_eq!(untouched.mtime(), 222);
    assert!(ledger.dirty.contains_key(&parent));
}

#[test]
fn staged_symlink_metadata_rejects_final_component_aba_before_arm() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let path = parent.join("link");
    let saved = parent.join("saved-link");
    let replacement = parent.join("replacement-link");
    std::os::unix::fs::symlink("original", &path).unwrap();
    std::os::unix::fs::symlink("replacement", &replacement).unwrap();
    filetime::set_symlink_file_times(
        &replacement,
        filetime::FileTime::from_unix_time(222, 0),
        filetime::FileTime::from_unix_time(222, 0),
    )
    .unwrap();
    let entry = Entry::test_symlink_with_mode_and_mtime(
        PathBuf::from("link"),
        PathBuf::from("original"),
        0o120777,
        333,
    );
    let mut ledger = test_ledger();
    ledger.after_namespace_mutation_hook = Some({
        let path = path.clone();
        let saved = saved.clone();
        let replacement = replacement.clone();
        Arc::new(move |mutation_path| {
            if mutation_path == path {
                fs::rename(&path, &saved)?;
                fs::rename(&replacement, &path)?;
            }
            Ok(())
        })
    });

    let error = update_meta_staged(&path, &entry, &mut ledger).unwrap_err();

    assert!(error.to_string().contains("changed identity"));
    assert!(ledger.dirty.is_empty());
    assert_eq!(fs::read_link(&path).unwrap(), Path::new("replacement"));
    assert_eq!(fs::symlink_metadata(&path).unwrap().mtime(), 222);
    assert_eq!(fs::read_link(&saved).unwrap(), Path::new("original"));
    assert_eq!(fs::symlink_metadata(&saved).unwrap().mtime(), 333);
}

#[test]
fn staged_symlink_metadata_component_aba_keeps_marker_committing() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir(&base).unwrap();
    let path = base.join("link");
    let saved = base.join("saved-link");
    let replacement = base.join("replacement-link");
    std::os::unix::fs::symlink("original", &path).unwrap();
    std::os::unix::fs::symlink("replacement", &replacement).unwrap();
    filetime::set_symlink_file_times(
        &path,
        filetime::FileTime::from_unix_time(111, 0),
        filetime::FileTime::from_unix_time(111, 0),
    )
    .unwrap();
    filetime::set_symlink_file_times(
        &replacement,
        filetime::FileTime::from_unix_time(222, 0),
        filetime::FileTime::from_unix_time(222, 0),
    )
    .unwrap();
    let old = Entry::test_symlink_with_mode_and_mtime(
        PathBuf::from("link"),
        PathBuf::from("original"),
        0o120777,
        111,
    );
    let new = Entry::test_symlink_with_mode_and_mtime(
        PathBuf::from("link"),
        PathBuf::from("original"),
        0o120777,
        333,
    );
    let actions = vec![Action::Local(Change::Modified(old.clone(), new))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let applier = test_applier(base, actions, vec![old], Some(state.clone()));
    let mut prepared = applier.prepare().unwrap();
    let calls = Arc::new(AtomicUsize::new(0));
    prepared.after_namespace_mutation_hook = Some({
        let calls = Arc::clone(&calls);
        let path = path.clone();
        let saved = saved.clone();
        let replacement = replacement.clone();
        Arc::new(move |mutation_path| {
            if mutation_path == path && calls.fetch_add(1, AtomicOrdering::SeqCst) == 0 {
                fs::rename(&path, &saved)?;
                fs::rename(&replacement, &path)?;
            }
            Ok(())
        })
    });

    let error = prepared.commit_entries().unwrap_err();
    let marker = fs::read_to_string(journal_path(&state).unwrap()).unwrap();

    assert!(error.to_string().contains("changed identity"));
    assert_eq!(calls.load(AtomicOrdering::SeqCst), 1);
    assert_eq!(journal::parse(&marker).unwrap().phase, Phase::Committing);
    assert_eq!(fs::read_link(&path).unwrap(), Path::new("replacement"));
    assert_eq!(fs::symlink_metadata(&path).unwrap().mtime(), 222);
    assert_eq!(fs::read_link(&saved).unwrap(), Path::new("original"));
    assert_eq!(fs::symlink_metadata(&saved).unwrap().mtime(), 333);
}

#[test]
fn symlink_metadata_preserves_nonzero_atime_nanoseconds() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let path = parent.join("link");
    std::os::unix::fs::symlink("target", &path).unwrap();
    filetime::set_symlink_file_times(
        &path,
        filetime::FileTime::from_unix_time(777, 123_456_789),
        filetime::FileTime::from_unix_time(111, 0),
    )
    .unwrap();
    let before = fs::symlink_metadata(&path).unwrap();
    if before.atime_nsec() == 0 {
        return;
    }
    let entry = Entry::test_symlink_with_mode_and_mtime(
        PathBuf::from("link"),
        PathBuf::from("target"),
        0o120777,
        888,
    );
    let check = || {
        let after = fs::symlink_metadata(&path).unwrap();
        assert_eq!(after.atime(), before.atime());
        assert_eq!(after.atime_nsec(), before.atime_nsec());
        assert_eq!(after.mtime(), 888);
        assert_eq!(after.mtime_nsec(), 0);
    };

    update_meta(&path, &entry).unwrap();
    check();
    filetime::set_symlink_file_times(
        &path,
        filetime::FileTime::from_unix_time(777, 123_456_789),
        filetime::FileTime::from_unix_time(111, 0),
    )
    .unwrap();
    let mut ledger = test_ledger();
    update_meta_staged(&path, &entry, &mut ledger).unwrap();
    check();
    assert!(ledger.dirty.contains_key(&parent));
}

#[test]
fn staged_symlink_metadata_tolerates_a_concurrent_read_of_the_target() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("link");
    std::os::unix::fs::symlink("target", &path).unwrap();
    let entry = Entry::test_symlink_with_mode_and_mtime(
        PathBuf::from("link"),
        PathBuf::from("target"),
        0o120777,
        888,
    );
    let mut ledger = test_ledger();
    // Stand in for the atime update that reading the target may cause.
    ledger.after_namespace_mutation_hook = Some(Arc::new(|path| {
        filetime::set_symlink_file_times(
            path,
            filetime::FileTime::from_unix_time(999, 5),
            filetime::FileTime::from_unix_time(888, 0),
        )?;
        Ok(())
    }));

    update_meta_staged(&path, &entry, &mut ledger).unwrap();

    assert_eq!(fs::symlink_metadata(&path).unwrap().mtime(), 888);
}

#[test]
fn staged_namespace_mutations_restore_read_only_parents() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    fs::create_dir(&parent).unwrap();
    fs::write(parent.join("removed"), b"x").unwrap();
    let other = dir.path().join("other");
    fs::create_dir(&other).unwrap();
    for mode_bits in [0o555, 0o500, 0o400, 0o000] {
        fs::set_permissions(&parent, fs::Permissions::from_mode(mode_bits)).unwrap();
        let mut ledger = test_ledger();

        let name = parent.join(format!("directory-{mode_bits:o}"));
        if mode_bits & 0o100 == 0 && !cfg!(any(target_os = "linux", target_os = "android")) {
            // O_SEARCH cannot open such a parent, and there is no safe way around it.
            assert!(create_private_directory_staged(&name, &mut ledger).is_err());
            assert_eq!(mode(&parent), mode_bits);
            continue;
        }
        create_private_directory_staged(&name, &mut ledger).unwrap();
        // It stays writable for more changes.
        assert_eq!(mode(&parent), mode_bits | 0o700);
        let token = ledger.prepare_parent(&name).unwrap();
        ledger.unlink_staged(token, libc::AT_REMOVEDIR).unwrap();
        ledger.release_writable().unwrap();
        assert_eq!(mode(&parent), mode_bits);
        let token = ledger.prepare_parent(&name).unwrap();
        ledger.symlink_staged(token, Path::new("target")).unwrap();
        // Changes elsewhere end that.
        ledger.prepare_parent(&other.join("file")).unwrap();
        assert_eq!(mode(&parent), mode_bits);

        // Failures have to restore the mode, too.
        let token = ledger.prepare_parent(&parent.join("missing")).unwrap();
        assert!(ledger.unlink_staged(token, 0).is_err());
        drop(ledger);
        assert_eq!(mode(&parent), mode_bits);
    }
    fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn modes_that_others_set_on_a_writable_directory_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let chmod = |bits| fs::set_permissions(&parent, fs::Permissions::from_mode(bits)).unwrap();
    chmod(0o555);
    let mut ledger = test_ledger();
    create_private_directory_staged(&parent.join("a"), &mut ledger).unwrap();
    chmod(0o500);

    create_private_directory_staged(&parent.join("b"), &mut ledger).unwrap();
    assert_eq!(mode(&parent), 0o700);
    create_private_directory_staged(&parent.join("c"), &mut ledger).unwrap();
    ledger.sync_remaining().unwrap();

    assert_eq!(mode(&parent), 0o500);
}

#[test]
fn staged_descriptor_relative_implicit_mkdir_defeats_parent_aba() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    let replacement = dir.path().join("replacement");
    let saved = dir.path().join("saved");
    let inspected = dir.path().join("inspected");
    fs::create_dir(&parent).unwrap();
    fs::create_dir(&replacement).unwrap();
    let path = parent.join("new");
    let mut ledger = test_ledger();
    install_parent_aba(
        &mut ledger,
        path.clone(),
        parent.clone(),
        saved,
        replacement,
        inspected.clone(),
    );

    create_private_directory_staged(&path, &mut ledger).unwrap();

    assert!(path.is_dir());
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o1777, 0o700);
    assert!(!inspected.join("new").exists());
    assert!(ledger.dirty.contains_key(&parent));
}

#[test]
fn staged_private_mkdir_normalizes_an_unreadable_created_directory() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    let path = parent.join("new");
    fs::create_dir(&parent).unwrap();
    let mut ledger = test_ledger();
    let token = ledger.prepare_parent(&path).unwrap();

    let directory = ledger
        .mkdir_private_staged_with_creation_mode(token, 0)
        .unwrap();

    assert!(directory.metadata().unwrap().is_dir());
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o1777, 0o700);
    assert!(ledger.dirty.contains_key(&parent));
}

#[test]
fn staged_descriptor_relative_prune_file_defeats_parent_aba() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let parent = base.join("parent");
    let replacement = base.join("replacement");
    let saved = base.join("saved");
    let inspected = base.join("inspected");
    fs::create_dir_all(&parent).unwrap();
    fs::create_dir(&replacement).unwrap();
    fs::write(parent.join("ignored.tmp"), b"a").unwrap();
    fs::write(replacement.join("ignored.tmp"), b"b").unwrap();
    let path = parent.join("ignored.tmp");
    let policy = RemovalBlockerPolicy::new(
        Some(&ScanPolicy::with_prune(
            Vec::new(),
            Vec::new(),
            vec!["*.tmp".to_string()],
        )),
        ApplyOptions::default(),
    )
    .unwrap();
    let mut ledger = MutationDurabilityLedger::new(SyncRoot::open(&base).unwrap());
    install_parent_aba(
        &mut ledger,
        path.clone(),
        parent.clone(),
        saved,
        replacement,
        inspected.clone(),
    );

    prune_ignored_removal_blockers(&parent, &HashSet::new(), &policy, &mut ledger).unwrap();

    assert!(!path.exists());
    assert_eq!(fs::read(inspected.join("ignored.tmp")).unwrap(), b"b");
    assert!(ledger.dirty.contains_key(&parent));
}

#[test]
fn staged_exact_directory_metadata_defeats_path_aba() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let replacement = dir.path().join("replacement");
    let saved = dir.path().join("saved");
    let inspected = dir.path().join("inspected");
    fs::create_dir(&target).unwrap();
    fs::create_dir(&replacement).unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&replacement, fs::Permissions::from_mode(0o755)).unwrap();
    let mut entry = Entry::test_dir(PathBuf::from("target"));
    entry.set_mode(0o40700);
    let mut ledger = test_ledger();
    let identity =
        directory_path_identity(&test_root(), &target, "test metadata directory").unwrap();
    ledger.dirty.insert(target.clone(), identity);
    install_parent_aba(
        &mut ledger,
        target.clone(),
        target.clone(),
        saved,
        replacement,
        inspected.clone(),
    );

    update_directory_meta_staged(&target, &entry, &mut ledger).unwrap();

    assert_eq!(mode(&target), 0o700);
    assert_eq!(mode(&inspected), 0o755);
    assert!(!ledger.dirty.contains_key(&target));
}

fn install_retirement_swap(ledger: &mut MutationDurabilityLedger, target: PathBuf, saved: PathBuf) {
    ledger.before_retirement_hook = Some(Arc::new(move |path| {
        if path == target {
            fs::rename(&target, &saved)?;
            fs::create_dir(&target)?;
        }
        Ok(())
    }));
}

fn install_post_verify_retirement_swap(
    ledger: &mut MutationDurabilityLedger,
    target: PathBuf,
    saved: PathBuf,
) {
    ledger.after_retirement_verify_hook = Some(Arc::new(move |path| {
        if path == target {
            fs::rename(&target, &saved)?;
            fs::create_dir(&target)?;
        }
        Ok(())
    }));
}

#[test]
fn staged_deep_publication_records_only_immediate_parent() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let parent = base.join("one/two/three");
    fs::create_dir_all(&parent).unwrap();
    let synced = Arc::new(Mutex::new(Vec::new()));
    let mut prepared = prepared_added_file(base, "one/two/three/file", b"contents");
    prepared.durability_sync_hook = Some({
        let synced = Arc::clone(&synced);
        Arc::new(move |path| {
            synced.lock().unwrap().push(path.to_path_buf());
            Ok(())
        })
    });

    prepared.commit_entries().unwrap();

    assert_eq!(*synced.lock().unwrap(), vec![parent]);
}

#[test]
fn staged_regular_metadata_only_has_no_directory_obligation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    fs::write(&path, b"contents").unwrap();
    let mut entry = test_file_entry("file", b"contents");
    entry.set_mode(0o100600);
    let mut ledger = test_ledger();

    update_meta_staged(&path, &entry, &mut ledger).unwrap();

    assert!(ledger.dirty.is_empty());
}

#[test]
fn staged_directory_metadata_satisfies_then_child_mutation_redirties() {
    let dir = tempfile::tempdir().unwrap();
    let directory = dir.path().join("parent");
    fs::create_dir(&directory).unwrap();
    let mut ledger = test_ledger();
    let child = directory.join("child");
    let token = ledger.prepare_parent(&child).unwrap();
    fs::write(&child, b"x").unwrap();
    ledger.arm(token).unwrap();
    assert!(ledger.dirty.contains_key(&directory));

    update_meta_staged(
        &directory,
        &Entry::test_dir(PathBuf::from("parent")),
        &mut ledger,
    )
    .unwrap();
    assert!(!ledger.dirty.contains_key(&directory));

    let later = directory.join("later");
    let token = ledger.prepare_parent(&later).unwrap();
    fs::write(&later, b"y").unwrap();
    ledger.arm(token).unwrap();
    assert!(ledger.dirty.contains_key(&directory));
}

#[test]
fn staged_symlink_mutations_record_exact_parent() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let path = parent.join("link");
    let mut ledger = test_ledger();

    let token = ledger.prepare_parent(&path).unwrap();
    std::os::unix::fs::symlink("first", &path).unwrap();
    ledger.arm(token).unwrap();
    update_meta_staged(
        &path,
        &Entry::test_symlink(PathBuf::from("parent/link"), PathBuf::from("first")),
        &mut ledger,
    )
    .unwrap();
    let token = ledger.prepare_parent(&path).unwrap();
    fs::remove_file(&path).unwrap();
    ledger.arm(token).unwrap();
    let token = ledger.prepare_parent(&path).unwrap();
    std::os::unix::fs::symlink("second", &path).unwrap();
    ledger.arm(token).unwrap();

    assert_eq!(ledger_paths(&ledger), HashSet::from([parent]));
}

#[test]
fn staged_implicit_parent_ledger_syncs_deepest_first() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    fs::create_dir(&base).unwrap();
    let mut ledger = test_ledger();
    ensure_parent_directory_staged(&base.join("a/b/c/file"), &mut ledger).unwrap();
    assert_eq!(
        ledger_paths(&ledger),
        HashSet::from([base.clone(), base.join("a"), base.join("a/b")])
    );
    let order = Arc::new(Mutex::new(Vec::new()));
    ledger.sync_hook = Some({
        let order = Arc::clone(&order);
        Arc::new(move |path| {
            order.lock().unwrap().push(path.to_path_buf());
            Ok(())
        })
    });

    ledger.sync_remaining().unwrap();

    assert_eq!(
        *order.lock().unwrap(),
        vec![base.join("a/b"), base.join("a"), base]
    );
}

#[test]
fn staged_child_then_parent_removal_retires_removed_directory() {
    let dir = tempfile::tempdir().unwrap();
    let outer = dir.path().join("outer");
    let parent = outer.join("parent");
    fs::create_dir_all(&parent).unwrap();
    let child = parent.join("child");
    fs::write(&child, b"x").unwrap();
    let mut ledger = test_ledger();

    let token = ledger.prepare_parent(&child).unwrap();
    fs::remove_file(&child).unwrap();
    ledger.arm(token).unwrap();
    let token = ledger.prepare_parent(&parent).unwrap();
    let retirement = ledger.prepare_retirement(&parent).unwrap();
    retirement.verify_source().unwrap();
    fs::remove_dir(&parent).unwrap();
    retirement.finish_removed(&mut ledger).unwrap();
    ledger.arm(token).unwrap();

    assert_eq!(ledger_paths(&ledger), HashSet::from([outer]));
}

#[test]
fn staged_exact_directory_retirement_removes_matching_obligation() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    fs::create_dir(&target).unwrap();
    let mut ledger = test_ledger();
    dirty_directory(&mut ledger, &target);
    let retirement = ledger.prepare_retirement(&target).unwrap();

    retirement.verify_source().unwrap();
    fs::remove_dir(&target).unwrap();
    retirement.finish_removed(&mut ledger).unwrap();

    assert!(!ledger.dirty.contains_key(&target));
}

#[test]
fn staged_retirement_rejects_post_remove_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    fs::create_dir(&target).unwrap();
    let mut ledger = test_ledger();
    dirty_directory(&mut ledger, &target);
    let expected = ledger.dirty[&target];
    let retirement = ledger.prepare_retirement(&target).unwrap();

    retirement.verify_source().unwrap();
    fs::remove_dir(&target).unwrap();
    fs::create_dir(&target).unwrap();
    let error = retirement.finish_removed(&mut ledger).unwrap_err();

    assert!(error.to_string().contains("was replaced"));
    assert_eq!(ledger.dirty.get(&target), Some(&expected));
}

#[test]
fn staged_retirement_rejects_removed_replacement_with_linked_original() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let saved = dir.path().join("saved");
    fs::create_dir(&target).unwrap();
    let mut ledger = test_ledger();
    dirty_directory(&mut ledger, &target);
    let expected = ledger.dirty[&target];
    let retirement = ledger.prepare_retirement(&target).unwrap();

    retirement.verify_source().unwrap();
    fs::rename(&target, &saved).unwrap();
    fs::create_dir(&target).unwrap();
    fs::remove_dir(&target).unwrap();
    let error = retirement.finish_removed(&mut ledger).unwrap_err();

    assert!(error.to_string().contains("still linked"));
    assert_eq!(ledger.dirty.get(&target), Some(&expected));
    assert!(saved.is_dir());
}

#[test]
fn staged_tracked_removal_rejects_post_verify_replacement_unlink() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let target = base.join("target");
    let saved = base.join("saved");
    fs::create_dir_all(&target).unwrap();
    let old = synced_existing_dir_entry(&base, "target");
    let actions = vec![Action::Local(Change::Removed(old.clone()))];
    let plan = CommitPlan::new(&base, &actions, None, ApplyOptions::default()).unwrap();
    let mut applier = test_applier(base.clone(), actions, vec![old], None);
    let mut ledger = test_ledger();
    dirty_directory(&mut ledger, &target);
    let expected = ledger.dirty[&target];
    install_post_verify_retirement_swap(&mut ledger, target.clone(), saved.clone());

    let error = applier
        .apply_directory_second_pass(&plan, &mut ledger)
        .unwrap_err();

    assert!(error.to_string().contains("still linked"));
    assert_eq!(ledger.dirty.get(&target), Some(&expected));
    assert!(!ledger.dirty.contains_key(&base));
    assert!(!target.exists());
    assert!(saved.is_dir());
}

#[test]
fn staged_tracked_directory_retirement_rejects_pre_remove_swap() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let target = base.join("target");
    let saved = base.join("saved");
    fs::create_dir_all(&target).unwrap();
    let old = synced_existing_dir_entry(&base, "target");
    let actions = vec![Action::Local(Change::Removed(old.clone()))];
    let plan = CommitPlan::new(&base, &actions, None, ApplyOptions::default()).unwrap();
    let mut applier = test_applier(base, actions, vec![old], None);
    let mut ledger = test_ledger();
    dirty_directory(&mut ledger, &target);
    let expected = ledger.dirty[&target];
    install_retirement_swap(&mut ledger, target.clone(), saved);

    let error = applier
        .apply_directory_second_pass(&plan, &mut ledger)
        .unwrap_err();

    assert!(format!("{error:#}").contains("retiring directory"));
    assert_eq!(ledger.dirty.get(&target), Some(&expected));
    assert!(target.is_dir());
}

#[test]
fn staged_quarantine_rename_retirement_rejects_source_swap() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let target = base.join("ignored");
    let saved = base.join("saved");
    fs::create_dir_all(&target).unwrap();
    let policy = RemovalBlockerPolicy::new(None, ApplyOptions::default()).unwrap();
    let base_dev = fs::symlink_metadata(&base).unwrap().dev();
    let mut ledger = MutationDurabilityLedger::new(SyncRoot::open(&base).unwrap());
    dirty_directory(&mut ledger, &target);
    let expected = ledger.dirty[&target];
    install_retirement_swap(&mut ledger, target.clone(), saved);

    let error =
        remove_ignored_dir_all_same_device(&target, base_dev, &policy, &mut ledger).unwrap_err();

    assert!(format!("{error:#}").contains("retiring directory"));
    assert_eq!(ledger.dirty.get(&target), Some(&expected));
    assert!(target.is_dir());
}

#[test]
fn staged_recursive_quarantine_retirement_rejects_pre_remove_swap() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("quarantine");
    let saved = dir.path().join("saved");
    fs::create_dir(&target).unwrap();
    let base_dev = fs::symlink_metadata(dir.path()).unwrap().dev();
    let mut ledger = test_ledger();
    dirty_directory(&mut ledger, &target);
    let expected = ledger.dirty[&target];
    install_retirement_swap(&mut ledger, target.clone(), saved);

    let error = remove_quarantined_ignored_path(&target, base_dev, &mut ledger).unwrap_err();

    assert!(format!("{error:#}").contains("retiring directory"));
    assert_eq!(ledger.dirty.get(&target), Some(&expected));
    assert!(target.is_dir());
}

#[test]
fn staged_pruning_retires_quarantined_descendants() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let gone = base.join("gone");
    fs::create_dir_all(gone.join("cache/sub")).unwrap();
    fs::write(gone.join("direct.tmp"), b"x").unwrap();
    fs::write(gone.join("cache/sub/data"), b"y").unwrap();
    let policy = RemovalBlockerPolicy::new(
        Some(&ScanPolicy::with_prune(
            Vec::new(),
            Vec::new(),
            vec!["*.tmp".to_string(), "cache".to_string()],
        )),
        ApplyOptions::default(),
    )
    .unwrap();
    let mut ledger = MutationDurabilityLedger::new(SyncRoot::open(&base).unwrap());

    prune_ignored_removal_blockers(&gone, &HashSet::new(), &policy, &mut ledger).unwrap();
    let token = ledger.prepare_parent(&gone).unwrap();
    let retirement = ledger.prepare_retirement(&gone).unwrap();
    retirement.verify_source().unwrap();
    fs::remove_dir(&gone).unwrap();
    retirement.finish_removed(&mut ledger).unwrap();
    ledger.arm(token).unwrap();

    assert_eq!(ledger_paths(&ledger), HashSet::from([base]));
}

#[test]
fn staged_ledger_fails_closed_on_parent_substitution() {
    let dir = tempfile::tempdir().unwrap();
    let parent = dir.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let mut ledger = test_ledger();
    let child = parent.join("child");
    let token = ledger.prepare_parent(&child).unwrap();
    fs::write(&child, b"x").unwrap();
    ledger.arm(token).unwrap();
    fs::rename(&parent, dir.path().join("old-parent")).unwrap();
    fs::create_dir(&parent).unwrap();

    let error = ledger.sync_remaining().unwrap_err();

    assert!(format!("{error:#}").contains("recorded directory"));
}

#[test]
fn staged_directory_sync_failure_keeps_marker_committing() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir_all(base.join("deep")).unwrap();
    let actions = vec![Action::Local(Change::Added(test_file_entry(
        "deep/file",
        b"contents",
    )))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base, actions, Vec::new(), Some(state.clone()));
    stream_file(&mut applier, 0, b"contents").unwrap();
    let mut prepared = applier.prepare().unwrap();
    prepared.durability_sync_hook = Some(Arc::new(|_| Err(eyre!("injected sync failure"))));

    let error = prepared.commit_entries().unwrap_err();
    let marker = fs::read_to_string(journal_path(&state).unwrap()).unwrap();

    assert!(error.to_string().contains("injected sync failure"));
    assert_eq!(journal::parse(&marker).unwrap().phase, Phase::Committing);
}

#[test]
fn staged_marker_record_sync_follows_directory_barriers() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir_all(base.join("deep")).unwrap();
    let actions = vec![Action::Local(Change::Added(test_file_entry(
        "deep/file",
        b"contents",
    )))];
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base, actions, Vec::new(), Some(state.clone()));
    stream_file(&mut applier, 0, b"contents").unwrap();
    let mut prepared = applier.prepare().unwrap();
    let events = Arc::new(Mutex::new(Vec::new()));
    prepared.durability_sync_hook = Some({
        let events = Arc::clone(&events);
        Arc::new(move |_| {
            events.lock().unwrap().push("directory");
            Ok(())
        })
    });
    prepared.durability_marker_sync_hook = Some({
        let events = Arc::clone(&events);
        let state = state.clone();
        Arc::new(move || {
            assert_eq!(journal_of(&state).phase, Phase::Committing);
            events.lock().unwrap().push("marker");
        })
    });

    prepared.commit_entries().unwrap();

    assert_eq!(*events.lock().unwrap(), vec!["directory", "marker"]);
    assert_eq!(journal_of(&state).phase, Phase::Committed);
}

/// Creating the staging directory makes a read-only root writable for a moment.
#[test]
fn restored_modes_are_left_to_the_user_after_a_crash() {
    for changed in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().join("base");
        let state = dir.path().join("profile.snp");
        fs::create_dir(&base).unwrap();
        let actions = vec![Action::Local(Change::Added(test_file_entry("a.txt", b"a")))];
        start_attempt(&state, &base, &actions, "attempt-1");
        fs::set_permissions(&base, fs::Permissions::from_mode(0o555)).unwrap();
        let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
        stream_file(&mut applier, 0, b"a").unwrap();
        let prepared = applier.prepare().unwrap();
        assert_eq!(mode(&base), 0o555);
        let text = fs::read_to_string(journal_path(&state).unwrap()).unwrap();
        assert!(text.contains("\ndir-mode: "), "{}", text);
        assert!(text.contains("\ndir-mode-restored: "), "{}", text);
        assert!(journal_of(&state).dir_modes.is_empty());
        // Recovery only has what the attempt left on disk.
        drop(prepared);
        assert_eq!(stage_directories(&base).len(), 1);
        let expected = if changed { 0o755 } else { 0o555 };
        fs::set_permissions(&base, fs::Permissions::from_mode(expected)).unwrap();

        recovery::settle(&state, false).unwrap();

        assert_eq!(mode(&base), expected);
        assert!(stage_directories(&base).is_empty());
        assert!(!journal_path(&state).unwrap().exists());
    }
}

/// Start an attempt with a directory that has the given mode.
fn attempt_with_directory(bits: u32) -> (tempfile::TempDir, PathBuf, AttemptJournal, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let path = base.join("dir");
    let state = dir.path().join("profile.snp");
    fs::create_dir_all(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(bits)).unwrap();
    start_attempt(&state, &base, &[], TEST_ATTEMPT_ID);
    let journal = AttemptJournal::new(state.clone(), TEST_ATTEMPT_ID.to_string());
    (dir, path, journal, state)
}

#[test]
fn modes_that_users_set_on_a_writable_directory_are_kept() {
    for chosen in [0o700, 0o711, 0o300, 0o755] {
        let (_dir, path, journal, state) = attempt_with_directory(0o555);
        let root = SyncRoot::open(path.parent().unwrap()).unwrap();
        let mut ledger = MutationDurabilityLedger::with_journal(root, journal, &[]);
        create_private_directory_staged(&path.join("new"), &mut ledger).unwrap();
        assert_eq!(mode(&path), 0o755);
        assert_eq!(journal_of(&state).dir_modes.len(), 1);
        fs::set_permissions(&path, fs::Permissions::from_mode(chosen)).unwrap();

        ledger.release_writable().unwrap();

        // Nobody can tell that somebody chose the temporary mode.
        let expected = if chosen == 0o755 { 0o555 } else { chosen };
        assert_eq!(mode(&path), expected);
        assert!(journal_of(&state).dir_modes.is_empty());
    }
}

#[test]
fn modes_that_are_back_after_a_failure_are_not_left_recorded() {
    let steps: [&'static [ReopenStep]; 3] = [
        &[ReopenStep::Widen],
        &[ReopenStep::Open],
        &[ReopenStep::Restore],
    ];
    for steps in steps.iter().copied() {
        let (_dir, path, journal, state) = attempt_with_directory(0o300);
        let root = SyncRoot::open(path.parent().unwrap()).unwrap();
        let access = root.open_directory(&path).unwrap();
        FAILING_REOPEN_STEPS.with(|failing| failing.set(steps));

        let journal = Some((&journal, root.path()));
        let result = sync_retained_directory(&path, &access, None, journal, "directory");

        FAILING_REOPEN_STEPS.with(|failing| failing.set(&[]));
        // The restoration gets another try, which works.
        let expected = steps == [ReopenStep::Restore];
        assert_eq!(result.is_ok(), expected, "{:?}", steps);
        assert_eq!(mode(&path), 0o300);
        let text = fs::read_to_string(journal_path(&state).unwrap()).unwrap();
        assert!(text.contains("\ndir-mode: "), "{}", text);
        assert!(journal_of(&state).dir_modes.is_empty(), "{}", text);
    }
}

#[test]
fn modes_that_cannot_be_restored_stay_recorded() {
    let (_dir, path, journal, state) = attempt_with_directory(0o300);
    let root = SyncRoot::open(path.parent().unwrap()).unwrap();
    let access = root.open_directory(&path).unwrap();
    let steps = &[ReopenStep::Restore, ReopenStep::RestoreAgain];
    FAILING_REOPEN_STEPS.with(|failing| failing.set(steps));

    let recording = Some((&journal, root.path()));
    let result = sync_retained_directory(&path, &access, None, recording, "directory");

    FAILING_REOPEN_STEPS.with(|failing| failing.set(&[]));
    assert!(result.is_err());
    assert_eq!(mode(&path), 0o700);
    let recorded = journal_of(&state).dir_modes[Path::new("dir")];
    assert_eq!((recorded.temporary, recorded.intended), (0o700, 0o300));

    recovery::settle(&state, false).unwrap();
    assert_eq!(mode(&path), 0o300);
}

#[test]
fn readable_directories_are_synced_without_setting_their_mode() {
    let (_dir, path, _, _) = attempt_with_directory(0o755);
    let root = SyncRoot::open(path.parent().unwrap()).unwrap();
    let access = root.open_directory(&path).unwrap();
    let changed = || {
        let metadata = fs::metadata(&path).unwrap();
        (metadata.ctime(), metadata.ctime_nsec())
    };
    let before = changed();
    std::thread::sleep(Duration::from_millis(20));

    sync_retained_directory(&path, &access, None, None, "directory").unwrap();

    assert_eq!(changed(), before);
}

#[test]
fn committing_leaves_no_mode_to_restore() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let state = dir.path().join("profile.snp");
    fs::create_dir_all(base.join("read-only")).unwrap();
    fs::create_dir(base.join("unlistable")).unwrap();
    for (path, mode) in [("read-only", 0o555), ("unlistable", 0o300)] {
        fs::set_permissions(base.join(path), fs::Permissions::from_mode(mode)).unwrap();
    }
    let new_directory = Entry::test_dir(PathBuf::from("new"));
    let files = ["new/a", "read-only/a", "read-only/b", "unlistable/a"];
    let mut actions = vec![Action::Local(Change::Added(new_directory))];
    for file in files {
        actions.push(Action::Local(Change::Added(test_file_entry(file, b"a"))));
    }
    start_attempt(&state, &base, &actions, "attempt-1");
    let mut applier = test_applier(base.clone(), actions, Vec::new(), Some(state.clone()));
    for index in 1..=files.len() {
        stream_file(&mut applier, index, b"a").unwrap();
    }

    applier.prepare().unwrap().commit_entries().unwrap();

    let text = fs::read_to_string(journal_path(&state).unwrap()).unwrap();
    for path in ["new", "read-only", "unlistable"] {
        assert!(text.contains(&format!(" \"{path}\" ")), "{}", text);
    }
    assert!(journal_of(&state).dir_modes.is_empty(), "{}", text);
    assert_eq!(mode(&base.join("read-only")), 0o555);
    assert_eq!(mode(&base.join("unlistable")), 0o300);
}

#[test]
fn mutations_do_not_follow_symlinks_out_of_the_root() {
    let (_dir, base, outside) = root_with_an_escape();
    fs::create_dir_all(outside.join("sub/empty")).unwrap();
    fs::write(outside.join("sub/file"), b"private").unwrap();
    fs::create_dir(outside.join("empty")).unwrap();
    let old = synced_existing_file_entry(&outside, "file", b"private");
    let mut old_file = test_file_entry("dir/file", b"private");
    old_file.set_mode(old.mode());
    let mut new_file = old_file.clone();
    new_file.set_mode(0o100600);
    let listing = || {
        let mut names = fs::read_dir(&outside)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect::<Vec<_>>();
        names.sort();
        names
    };
    let before = (listing(), fs::metadata(&outside).unwrap().mtime_nsec());
    let mode = fs::metadata(outside.join("file")).unwrap().mode();

    for change in [
        Change::Added(test_file_entry("dir/added", b"added")),
        Change::Added(test_file_entry("dir/new/added", b"added")),
        Change::Added(Entry::test_dir(PathBuf::from("dir/added"))),
        Change::Added(Entry::test_symlink(
            PathBuf::from("dir/added"),
            PathBuf::from("target"),
        )),
        Change::Modified(old_file.clone(), test_file_entry("dir/file", b"changed")),
        Change::Modified(old_file.clone(), new_file.clone()),
        Change::Removed(old_file.clone()),
        Change::Removed(Entry::test_dir(PathBuf::from("dir/empty"))),
    ] {
        let actions = vec![Action::Local(change)];
        let error = format!("{:#}", preflight_apply(&base, &actions).unwrap_err());
        assert!(error.contains("not a directory"), "{}", error);
    }

    // Every kind of mutation refuses on its own, too.
    let mut ledger = MutationDurabilityLedger::new(SyncRoot::open(&base).unwrap());
    let dir = base.join("dir");
    for parent in [&dir, &dir.join("sub")] {
        assert!(ledger.prepare_parent(&parent.join("added")).is_err());
        assert!(ledger
            .prepare_metadata_parent(&parent.join("file"))
            .is_err());
        assert!(ledger.prepare_retirement(parent).is_err());
        assert!(ledger.prepare_retirement(&parent.join("empty")).is_err());
        assert!(WritableDirGuard::new(&ledger.root, parent, None).is_err());
        for path in ["added", "new/added"] {
            assert!(ensure_parent_directory_staged(&parent.join(path), &mut ledger).is_err());
        }
    }
    for (path, entry) in [
        (dir.join("sub/file"), new_file.clone()),
        (dir.join("file"), new_file),
        (
            dir.join("empty"),
            Entry::test_dir(PathBuf::from("dir/empty")),
        ),
        (dir.clone(), Entry::test_dir(PathBuf::from("dir"))),
    ] {
        assert!(update_meta_staged(&path, &entry, &mut ledger).is_err());
    }
    let staging = StagingArea::new(&ledger.root, None).unwrap();
    assert!(TempOutput::new(dir.join("added"), staging.shared()).is_err());

    assert_eq!(
        (listing(), fs::metadata(&outside).unwrap().mtime_nsec()),
        before
    );
    assert_eq!(fs::metadata(outside.join("file")).unwrap().mode(), mode);
    assert_eq!(fs::read(outside.join("file")).unwrap(), b"private");
}
