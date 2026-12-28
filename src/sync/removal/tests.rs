use std::fs;
#[cfg(target_os = "linux")]
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;

use crate::scan::DirEntryWithMeta as Entry;
use crate::sync::plan::CommitPlan;
use crate::sync::testing::{
    apply_details_with_policy, preflight_apply, preflight_apply_report,
    preflight_apply_with_policy, synced_existing_dir_entry, test_applier_with_policy,
    test_file_entry,
};
use crate::sync::verify::verify_current_matches_entry;

use super::*;

#[test]
fn preflight_rejects_removed_directory_with_untracked_child() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir(base.join("removed")).unwrap();
    fs::write(base.join("removed/untracked.txt"), b"still here").unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];

    let error = preflight_apply(&base, &actions).unwrap_err().to_string();

    assert!(error.contains("destination directory"), "{}", error);
    assert!(error.contains("unexpected child"), "{}", error);
    assert!(error.contains("untracked.txt"), "{}", error);
}

#[test]
fn preflight_classifies_ignored_removed_directory_blocker() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir(base.join("removed")).unwrap();
    fs::create_dir(base.join("removed/__pycache__")).unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
        ],
        vec!["__pycache__".to_string()],
    );

    let error =
        preflight_apply_with_policy(&base, &actions, Some(&policy), ApplyOptions::default())
            .unwrap_err()
            .to_string();

    assert!(error.contains("ignored child"), "{}", error);
    assert!(error.contains("__pycache__"), "{}", error);
    assert!(error.contains("--prune-ignored"), "{}", error);

    let report =
        preflight_apply_report(&base, &actions, Some(&policy), ApplyOptions::default()).unwrap();
    assert_eq!(report.blockers.len(), 1);
    assert_eq!(report.blockers[0].kind, RemovalBlockerType::Ignored);
    assert_eq!(report.blockers[0].pattern.as_deref(), Some("__pycache__"));
    assert!(!report.blockers[0].prunable);
    assert!(report.has_unprunable_blockers());
}

#[test]
fn preflight_report_marks_ignored_blocker_prunable_with_option() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/__pycache__")).unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
        ],
        vec!["__pycache__".to_string()],
    );

    let report = preflight_apply_report(
        &base,
        &actions,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap();

    assert_eq!(report.blockers.len(), 1);
    assert_eq!(report.blockers[0].kind, RemovalBlockerType::Ignored);
    assert_eq!(report.blockers[0].pattern.as_deref(), Some("__pycache__"));
    assert!(report.blockers[0].prunable);
    assert!(!report.has_unprunable_blockers());
}

#[test]
fn preflight_prunes_profile_prune_blocker_without_flag() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/__pycache__")).unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::with_prune(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
        ],
        Vec::new(),
        vec!["__pycache__".to_string()],
    );

    let report =
        preflight_apply_report(&base, &actions, Some(&policy), ApplyOptions::default()).unwrap();
    assert_eq!(report.blockers.len(), 1);
    assert_eq!(report.blockers[0].kind, RemovalBlockerType::Prune);
    assert_eq!(report.blockers[0].pattern.as_deref(), Some("__pycache__"));
    assert!(report.blockers[0].prunable);
    assert!(!report.has_unprunable_blockers());
    preflight_apply_with_policy(&base, &actions, Some(&policy), ApplyOptions::default()).unwrap();
}

#[test]
fn preflight_classifies_excluded_removed_directory_blocker() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/excluded")).unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
            Location::Exclude(PathBuf::from("removed/excluded")),
        ],
        Vec::new(),
    );

    let error =
        preflight_apply_with_policy(&base, &actions, Some(&policy), ApplyOptions::default())
            .unwrap_err()
            .to_string();

    assert!(error.contains("excluded child"), "{}", error);
    assert!(error.contains("outside the sync selection"), "{}", error);

    let report =
        preflight_apply_report(&base, &actions, Some(&policy), ApplyOptions::default()).unwrap();
    assert_eq!(report.blockers.len(), 1);
    assert_eq!(report.blockers[0].kind, RemovalBlockerType::Excluded);
    assert!(!report.blockers[0].prunable);
    assert!(report.has_unprunable_blockers());
}

#[test]
fn preflight_report_is_clear_without_directory_blockers() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let actions = vec![Action::Local(Change::Added(Entry::test_file(
        PathBuf::from("new.txt"),
        0,
    )))];

    let report = preflight_apply_report(&base, &actions, None, ApplyOptions::default()).unwrap();

    assert!(report.blockers.is_empty());
    assert!(!report.has_unprunable_blockers());
}

#[test]
fn preflight_report_rejects_invalid_prune_pattern() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let actions = Vec::new();
    let policy = ScanPolicy::with_prune(Vec::new(), Vec::new(), vec!["[".to_string()]);

    let error = preflight_apply_report(&base, &actions, Some(&policy), ApplyOptions::default())
        .unwrap_err()
        .to_string();

    assert!(error.contains("invalid prune pattern"), "{}", error);
}

#[test]
fn preflight_allows_ignored_blocker_with_prune_option() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/__pycache__")).unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
        ],
        vec!["__pycache__".to_string()],
    );

    preflight_apply_with_policy(
        &base,
        &actions,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap();
}

#[test]
fn preflight_treats_root_include_as_selected_for_ignored_pruning() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/__pycache__")).unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from(".")),
        ],
        vec!["__pycache__".to_string()],
    );

    preflight_apply_with_policy(
        &base,
        &actions,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap();
}

#[test]
fn removal_policy_uses_canonical_location_precedence() {
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::new()),
            Location::Include(PathBuf::from("tree")),
            Location::Exclude(PathBuf::from("tree/./private")),
            Location::Include(PathBuf::from("tree/private/keep")),
            Location::Exclude(PathBuf::from("duplicate")),
            Location::Include(PathBuf::from("./duplicate")),
        ],
        Vec::new(),
    );
    let policy = RemovalBlockerPolicy::new(Some(&policy), ApplyOptions::default()).unwrap();

    assert!(!policy.is_excluded(Path::new("root.txt")));
    assert!(policy.is_excluded(Path::new("tree/private/hidden.txt")));
    assert!(!policy.is_excluded(Path::new("tree/private/keep/file.txt")));
    assert!(!policy.is_excluded(Path::new("duplicate/file.txt")));
}

#[test]
fn preflight_does_not_prune_explicitly_excluded_ignored_blocker() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/__pycache__")).unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
            Location::Exclude(PathBuf::from("removed/__pycache__")),
        ],
        vec!["__pycache__".to_string()],
    );

    let error = preflight_apply_with_policy(
        &base,
        &actions,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("excluded child"), "{}", error);
    assert!(base.join("removed/__pycache__").exists());
}

#[test]
fn preflight_does_not_prune_cli_excluded_ignored_blocker() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/cache")).unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![Location::Include(PathBuf::new())],
        vec!["cache".to_string()],
    )
    .with_excludes(vec![PathBuf::from("removed/cache")]);

    let report = preflight_apply_report(
        &base,
        &actions,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap();

    assert_eq!(report.blockers[0].kind, RemovalBlockerType::Excluded);
    assert!(!report.blockers[0].prunable);
    assert!(base.join("removed/cache").exists());
}

#[test]
fn preflight_does_not_prune_ignored_parent_of_cli_exclusion() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/cache/protected")).unwrap();
    fs::write(base.join("removed/cache/protected/data"), b"keep").unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![Location::Include(PathBuf::new())],
        vec!["cache".to_string()],
    )
    .with_excludes(vec![PathBuf::from("removed/cache/protected")]);

    let error = preflight_apply_with_policy(
        &base,
        &actions,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("excluded child"), "{}", error);
    assert!(base.join("removed/cache/protected/data").exists());
}

#[test]
fn preflight_does_not_prune_excluded_descendant_in_ignored_directory() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/cache")).unwrap();
    fs::write(base.join("removed/cache/keep.db"), b"keep").unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
            Location::Exclude(PathBuf::from("removed/cache/keep.db")),
        ],
        vec!["cache".to_string()],
    );

    let error = preflight_apply_with_policy(
        &base,
        &actions,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("excluded child"), "{}", error);
    assert!(base.join("removed/cache/keep.db").exists());
}

#[test]
fn preflight_rejects_ignored_prune_without_unlink_permission() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let removed = base.join("removed");
    fs::create_dir_all(removed.join("__pycache__")).unwrap();
    fs::write(removed.join("__pycache__/cache.pyc"), b"cache").unwrap();
    let mut perms = fs::metadata(&removed).unwrap().permissions();
    perms.set_mode(0o555);
    fs::set_permissions(&removed, perms).unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
        ],
        vec!["__pycache__".to_string()],
    );

    let error = preflight_apply_with_policy(
        &base,
        &actions,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap_err()
    .to_string();

    let mut perms = fs::metadata(&removed).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&removed, perms).unwrap();
    assert!(error.contains("ignored prune parent"), "{}", error);
    assert!(error.contains("not writable"), "{}", error);
}

#[test]
fn apply_prunes_ignored_blocker_before_directory_removal() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/__pycache__")).unwrap();
    fs::write(base.join("removed/__pycache__/cache.pyc"), b"cache").unwrap();
    let old = synced_existing_dir_entry(&base, "removed");
    let actions = vec![Action::Local(Change::Removed(old.clone()))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
        ],
        vec!["__pycache__".to_string()],
    );
    let mut all_old = vec![old.clone()];

    apply_details_with_policy(
        &base,
        &actions,
        &Vec::new(),
        &mut all_old,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap();

    assert!(!base.join("removed").exists());
    assert!(all_old.is_empty());
}

#[test]
fn apply_does_not_prune_ignored_blocker_by_default() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/__pycache__")).unwrap();
    fs::write(base.join("removed/__pycache__/cache.pyc"), b"cache").unwrap();
    let old = synced_existing_dir_entry(&base, "removed");
    let actions = vec![Action::Local(Change::Removed(old.clone()))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
        ],
        vec!["__pycache__".to_string()],
    );
    let mut all_old = vec![old.clone()];

    let error = apply_details_with_policy(
        &base,
        &actions,
        &Vec::new(),
        &mut all_old,
        Some(&policy),
        ApplyOptions::default(),
    )
    .unwrap_err()
    .to_string();

    assert!(error.contains("ignored child"), "{}", error);
    assert!(error.contains("--prune-ignored"), "{}", error);
    assert!(base.join("removed/__pycache__/cache.pyc").exists());
    assert!(base.join("removed").exists());
    assert_eq!(all_old, vec![old]);
}

#[test]
fn apply_prunes_profile_prune_blocker_without_option() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/__pycache__")).unwrap();
    fs::write(base.join("removed/__pycache__/cache.pyc"), b"cache").unwrap();
    let old = synced_existing_dir_entry(&base, "removed");
    let actions = vec![Action::Local(Change::Removed(old.clone()))];
    let policy = ScanPolicy::with_prune(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
        ],
        Vec::new(),
        vec!["__pycache__".to_string()],
    );
    let mut all_old = vec![old];

    apply_details_with_policy(
        &base,
        &actions,
        &Vec::new(),
        &mut all_old,
        Some(&policy),
        ApplyOptions::default(),
    )
    .unwrap();

    assert!(!base.join("removed").exists());
    assert!(all_old.is_empty());
}

#[test]
fn streaming_apply_prunes_profile_prune_blocker_before_directory_removal() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    fs::create_dir_all(base.join("removed/__pycache__")).unwrap();
    fs::write(base.join("removed/__pycache__/cache.pyc"), b"cache").unwrap();
    let old = synced_existing_dir_entry(&base, "removed");
    let actions = vec![Action::Local(Change::Removed(old.clone()))];
    let policy = ScanPolicy::with_prune(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
        ],
        Vec::new(),
        vec!["__pycache__".to_string()],
    );
    let applier = test_applier_with_policy(
        base.clone(),
        actions,
        vec![old],
        None,
        Some(policy),
        ApplyOptions::default(),
    );

    let new_entries = applier.finish().unwrap();

    assert!(!base.join("removed").exists());
    assert!(new_entries.is_empty());
}

#[test]
#[cfg(target_os = "linux")]
fn pruning_uses_the_filesystem_a_symlinked_base_points_to() {
    let link_dir = tempfile::tempdir().unwrap();
    let link_dev = fs::metadata(link_dir.path()).unwrap().dev();
    // The link and its target must be on different filesystems to matter.
    let target = match tempfile::tempdir_in("/dev/shm") {
        Ok(target) if fs::metadata(target.path()).unwrap().dev() != link_dev => target,
        _ => return,
    };
    let base = link_dir.path().join("root");
    std::os::unix::fs::symlink(target.path(), &base).unwrap();
    fs::create_dir_all(base.join("top/removed/__pycache__")).unwrap();
    fs::write(base.join("top/removed/__pycache__/cache.pyc"), b"cache").unwrap();
    let old = synced_existing_dir_entry(&base, "top/removed");
    let actions = vec![Action::Local(Change::Removed(old.clone()))];
    let policy = ScanPolicy::with_prune(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("top/removed")),
        ],
        Vec::new(),
        vec!["__pycache__".to_string()],
    );

    let report =
        preflight_apply_report(&base, &actions, Some(&policy), ApplyOptions::default()).unwrap();
    assert_eq!(report.blockers.len(), 1);
    assert!(report.blockers[0].prunable);
    preflight_apply_with_policy(&base, &actions, Some(&policy), ApplyOptions::default()).unwrap();
    let applier = test_applier_with_policy(
        base.clone(),
        actions,
        vec![old],
        None,
        Some(policy),
        ApplyOptions::default(),
    );
    assert!(applier.finish().unwrap().is_empty());
    assert!(!target.path().join("top/removed").exists());
}

#[test]
fn apply_prunes_ignored_symlink_without_following_target() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().join("base");
    let outside = dir.path().join("outside");
    fs::create_dir_all(base.join("removed")).unwrap();
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("keep.txt"), b"keep").unwrap();
    std::os::unix::fs::symlink(&outside, base.join("removed/__pycache__")).unwrap();
    let actions = vec![Action::Local(Change::Removed(Entry::test_dir(
        PathBuf::from("removed"),
    )))];
    let policy = ScanPolicy::new(
        vec![
            Location::Exclude(PathBuf::from(".")),
            Location::Include(PathBuf::from("removed")),
        ],
        vec!["__pycache__".to_string()],
    );
    let mut all_old = vec![Entry::test_dir(PathBuf::from("removed"))];

    apply_details_with_policy(
        &base,
        &actions,
        &Vec::new(),
        &mut all_old,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap();

    assert!(!base.join("removed").exists());
    assert_eq!(fs::read(outside.join("keep.txt")).unwrap(), b"keep");
}

#[test]
fn diagnostics_escape_names_and_targets() {
    let name = "bad\x1b[2J\nname";
    let assert_escaped = |error: color_eyre::eyre::Report| {
        let error = error.to_string();
        assert!(!error.contains(char::is_control), "{:?}", error);
        assert!(error.contains("bad\\u{1b}[2J\\nname"), "{}", error);
    };
    for kind in [
        RemovalBlockerType::Ignored,
        RemovalBlockerType::Prune,
        RemovalBlockerType::Excluded,
        RemovalBlockerType::Unexpected,
    ] {
        let blocker = |parent: &str, child: &str| RemovalBlocker {
            parent: PathBuf::from(parent),
            child: PathBuf::from(child),
            kind,
            pattern: Some("*".to_string()),
            prunable: false,
        };
        assert_escaped(blocker(name, "child").to_error(false));
        assert_escaped(blocker("parent", name).to_error(true));
    }

    let dir = tempfile::tempdir().unwrap();
    let root = SyncRoot::open(dir.path()).unwrap();
    let verify = |path: &str, target: &str| {
        let entry = Entry::test_symlink(PathBuf::from(path), PathBuf::from(target));
        verify_current_matches_entry(&root, &dir.path().join(path), &entry, "target").unwrap_err()
    };
    std::os::unix::fs::symlink(name, dir.path().join("link")).unwrap();
    std::os::unix::fs::symlink("target", dir.path().join("other")).unwrap();
    std::os::unix::fs::symlink("target", dir.path().join(name)).unwrap();
    assert_escaped(verify("link", "expected"));
    assert_escaped(verify("other", name));
    assert_escaped(verify(name, "expected"));
    assert_escaped(verify(&format!("missing {}", name), "expected"));
}

#[test]
fn commit_plan_retains_removal_policy() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();
    let actions = vec![
        Action::Local(Change::Removed(Entry::test_dir(PathBuf::from("gone")))),
        Action::Local(Change::Added(test_file_entry("parent/file", b"new"))),
    ];
    let policy = ScanPolicy::with_prune(Vec::new(), vec!["*.tmp".to_string()], Vec::new());
    let plan = CommitPlan::new(
        base,
        &actions,
        Some(&policy),
        ApplyOptions {
            prune_ignored: true,
        },
    )
    .unwrap();

    assert!(plan.removed_destination_paths.contains(Path::new("gone")));
    let kind = plan.removal_policy.classify(Path::new("gone/blocker.tmp"));
    assert!(plan.removal_policy.should_prune(&kind));
}
