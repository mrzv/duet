use crate::scan::DirEntryWithMeta as Entry;
use crate::sync::capacity::staging_write_capacity;
use crate::sync::testing::filesystem_info;

use super::*;

#[test]
fn staging_budget_applies_reserve_and_limit() {
    assert_eq!(
        StagingPolicy::default().budget(filesystem_info(1_000, 800)),
        StagingBudget {
            reserve_bytes: 50,
            usable_bytes: 750,
            budget_bytes: 750,
            block_size: 4096,
            cow_clone_supported: false,
        }
    );
    assert_eq!(
        StagingPolicy {
            limit_bytes: Some(200),
            reserve: StagingReserve::Bytes(300),
        }
        .budget(filesystem_info(2_000, 1_000)),
        StagingBudget {
            reserve_bytes: 300,
            usable_bytes: 700,
            budget_bytes: 200,
            block_size: 4096,
            cow_clone_supported: false,
        }
    );
}

#[test]
fn staging_budget_saturates_at_boundaries() {
    assert_eq!(
        StagingPolicy {
            limit_bytes: Some(u64::MAX),
            reserve: StagingReserve::Bytes(u64::MAX),
        }
        .budget(filesystem_info(u64::MAX, u64::MAX - 1)),
        StagingBudget {
            reserve_bytes: u64::MAX,
            usable_bytes: 0,
            budget_bytes: 0,
            block_size: 4096,
            cow_clone_supported: false,
        }
    );
    assert_eq!(
        StagingPolicy {
            limit_bytes: None,
            reserve: StagingReserve::BasisPoints(9_999),
        }
        .budget(filesystem_info(u64::MAX, u64::MAX)),
        StagingBudget {
            reserve_bytes: 18_444_899_399_302_180_659,
            usable_bytes: 1_844_674_407_370_956,
            budget_bytes: 1_844_674_407_370_956,
            block_size: 4096,
            cow_clone_supported: false,
        }
    );
}

fn staging_budget(target: u64, usable: u64) -> StagingBudget {
    StagingBudget {
        reserve_bytes: 7,
        usable_bytes: usable,
        budget_bytes: target,
        block_size: 1,
        cow_clone_supported: true,
    }
}

/// Such a directory cannot be finished later if its contents go in the other direction.
fn read_only_dir(path: &str) -> Entry {
    let mut entry = Entry::test_dir(PathBuf::from(path));
    entry.set_mode(0o40555);
    entry
}

fn staging_budget_without_cow(target: u64, usable: u64) -> StagingBudget {
    StagingBudget {
        cow_clone_supported: false,
        ..staging_budget(target, usable)
    }
}

fn local_file(path: &str, size: u64) -> Action {
    Action::Local(Change::Added(Entry::test_file_with_size(
        PathBuf::from(path),
        size,
        size as u32,
    )))
}

fn remote_file(path: &str, size: u64) -> Action {
    Action::Remote(Change::Added(Entry::test_file_with_size(
        PathBuf::from(path),
        size,
        size as u32,
    )))
}

fn local_modified_file(path: &str, size: u64) -> Action {
    Action::Local(Change::Modified(
        Entry::test_file_with_size(PathBuf::from(path), size.saturating_sub(1), 1),
        Entry::test_file_with_size(PathBuf::from(path), size, 2),
    ))
}

fn remote_modified_file(path: &str, size: u64) -> Action {
    Action::Remote(Change::Modified(
        Entry::test_file_with_size(PathBuf::from(path), size.saturating_sub(1), 1),
        Entry::test_file_with_size(PathBuf::from(path), size, 2),
    ))
}

/// Plan without any hard-linked files.
fn plan_staging_waves(
    actions: &[Action],
    local_budget: StagingBudget,
    remote_budget: StagingBudget,
) -> Result<StagingWavePlan> {
    super::plan_staging_waves(
        actions,
        HardLinkedTargets::default(),
        local_budget,
        remote_budget,
    )
}

fn removed_file(path: &str, size: u64) -> Action {
    Action::Local(Change::Removed(Entry::test_file_with_size(
        PathBuf::from(path),
        size,
        size as u32,
    )))
}

#[test]
fn staging_waves_pack_asymmetric_directions_and_exact_boundaries() {
    let actions = vec![
        local_file("a", 4),
        remote_file("b", 6),
        remote_file("c", 4),
        local_file("d", 7),
    ];
    let plan =
        plan_staging_waves(&actions, staging_budget(10, 20), staging_budget(10, 20)).unwrap();

    assert_eq!(plan.waves.len(), 2);
    assert_eq!(plan.waves[0].action_indices, vec![0, 1, 2]);
    assert_eq!(plan.waves[0].local_reconstructed_bytes, 4);
    assert_eq!(plan.waves[0].remote_reconstructed_bytes, 10);
    assert_eq!(plan.waves[1].action_indices, vec![3]);
    assert_eq!(plan.local_reconstructed_bytes, 11);
    assert_eq!(plan.remote_reconstructed_bytes, 10);
}

#[test]
fn staging_waves_allow_one_isolated_oversized_file_within_usable_space() {
    let actions = vec![local_file("a", 4), remote_file("b", 11), local_file("c", 4)];
    let plan =
        plan_staging_waves(&actions, staging_budget(10, 20), staging_budget(10, 12)).unwrap();

    assert_eq!(plan.waves.len(), 3);
    assert_eq!(plan.waves[1].action_indices, vec![1]);
    assert!(!plan.waves[1].local_exceeds_budget);
    assert!(plan.waves[1].remote_exceeds_budget);
    assert_eq!(plan.waves[1].remote_staged_regular_outputs, 1);
}

#[test]
fn staging_waves_reject_oversized_file_beyond_usable_space() {
    let error = plan_staging_waves(
        &[local_file("large", 13)],
        staging_budget(10, 12),
        staging_budget(10, 12),
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("local"), "{}", message);
    assert!(message.contains("needs 13 B (13 bytes)"), "{}", message);
    assert!(
        message.contains("minimum free-space reserve of 7 B (7 bytes)"),
        "{}",
        message
    );
    assert!(
        message.contains("below the displayed reserve"),
        "{}",
        message
    );
    assert!(message.contains("--staging-reserve 0%"), "{}", message);
}

#[test]
fn staging_capacity_error_formats_realistic_sizes_and_remote_guidance() {
    let error = plan_staging_waves(
        &[remote_file("large", 73_174_082)],
        staging_budget(100_000_000, 100_000_000),
        StagingBudget {
            reserve_bytes: 49_733_129_216,
            usable_bytes: 0,
            budget_bytes: 0,
            block_size: 1,
            cow_clone_supported: false,
        },
    )
    .unwrap_err();
    let message = error.to_string();
    assert!(
        message.contains("remote staging at large")
            && message.contains("73.17 MB (73174082 bytes)")
            && message.contains("49.73 GB (49733129216 bytes)")
            && message.contains("remote host"),
        "{}",
        message
    );
}

#[test]
fn staging_capacity_error_explains_when_reserve_is_already_disabled() {
    let message = validate_staging_group_side(
        "local",
        1,
        1,
        false,
        false,
        StagingBudget {
            reserve_bytes: 0,
            usable_bytes: 0,
            budget_bytes: 0,
            block_size: 1,
            cow_clone_supported: false,
        },
        Path::new("file"),
    )
    .unwrap_err()
    .to_string();
    assert!(
        message.contains("reserve is already disabled"),
        "{}",
        message
    );
    assert!(
        !message.contains("below the displayed reserve"),
        "{}",
        message
    );
}

#[test]
fn staging_waves_allow_oversized_cow_modification_as_an_isolated_wave() {
    let actions = vec![local_file("a", 1), local_modified_file("large", 13)];
    let plan =
        plan_staging_waves(&actions, staging_budget(10, 12), staging_budget(10, 12)).unwrap();

    assert_eq!(plan.waves.len(), 2);
    assert_eq!(plan.waves[1].action_indices, vec![1]);
    assert!(plan.waves[1].local_requires_cow_capacity);
    assert!(!plan.waves[1].remote_requires_cow_capacity);
}

#[test]
fn staging_waves_reject_oversized_modification_without_clone_support() {
    let error = plan_staging_waves(
        &[local_modified_file("large", 13)],
        staging_budget_without_cow(10, 12),
        staging_budget(10, 12),
    )
    .unwrap_err();

    assert!(error
        .to_string()
        .contains("isolated modified file that can use filesystem copy-on-write"));
}

/// Whatever a plan allows can at least be started, and the other way around.
#[test]
fn plans_and_preparation_need_the_same_space_for_a_clone() {
    let policy = StagingPolicy {
        limit_bytes: None,
        reserve: StagingReserve::Bytes(10_000),
    };
    for (usable, fits) in [(0, false), (4095, false), (4096, true)] {
        let filesystem = StagingFilesystemInfo {
            cow_clone_supported: true,
            ..filesystem_info(100_000, 10_000 + usable)
        };
        let budget = policy.budget(filesystem);
        let plan = |size| plan_staging_waves(&[local_modified_file("large", size)], budget, budget);
        assert_eq!(plan(9000).is_ok(), fits, "{}", usable);
        assert_eq!(plan(1).is_ok(), fits, "{}", usable);
        assert!(plan(0).is_ok());
        assert_eq!(
            (budget.fits(9000, true), budget.fits(0, false)),
            (fits, true)
        );
        let capacity = staging_write_capacity(policy, filesystem, 0);
        let starts = capacity.required_bytes <= capacity.available_above_reserve;
        assert_eq!(starts, fits, "{}", usable);
    }
}

#[test]
fn staging_waves_reject_oversized_addition_without_cow_source() {
    let error = plan_staging_waves(
        &[local_file("large", 13)],
        staging_budget(10, 12),
        staging_budget(10, 12),
    )
    .unwrap_err();
    assert!(error
        .to_string()
        .contains("isolated modified file that can use filesystem copy-on-write"));
}

#[test]
fn staging_waves_reject_multi_output_subtree_with_one_cow_candidate() {
    let actions = vec![
        Action::Remote(Change::Added(read_only_dir("dir"))),
        local_modified_file("dir/a", 13),
        local_file("dir/b", 1),
    ];
    let error =
        plan_staging_waves(&actions, staging_budget(10, 12), staging_budget(10, 12)).unwrap_err();
    assert!(error
        .to_string()
        .contains("isolated modified file that can use filesystem copy-on-write"));
}

#[test]
fn staging_waves_track_cow_capacity_per_side() {
    let local_actions = vec![
        Action::Local(Change::Added(read_only_dir("dir"))),
        local_modified_file("dir/a", 13),
        remote_file("dir/b", 2),
    ];
    let local_plan = plan_staging_waves(
        &local_actions,
        staging_budget(10, 12),
        staging_budget(10, 12),
    )
    .unwrap();
    assert!(local_plan.waves[0].local_requires_cow_capacity);
    assert!(!local_plan.waves[0].remote_requires_cow_capacity);

    let remote_actions = vec![
        Action::Remote(Change::Added(read_only_dir("dir"))),
        local_file("dir/a", 2),
        remote_modified_file("dir/b", 13),
    ];
    let remote_plan = plan_staging_waves(
        &remote_actions,
        staging_budget(10, 12),
        staging_budget(10, 12),
    )
    .unwrap();
    assert!(!remote_plan.waves[0].local_requires_cow_capacity);
    assert!(remote_plan.waves[0].remote_requires_cow_capacity);
}

#[test]
fn staging_waves_reject_oversized_multifile_directory_group() {
    let actions = vec![
        Action::Remote(Change::Added(read_only_dir("dir"))),
        local_file("dir/a", 6),
        local_file("dir/b", 6),
    ];
    let error =
        plan_staging_waves(&actions, staging_budget(10, 20), staging_budget(10, 20)).unwrap_err();
    assert!(error
        .to_string()
        .contains("unsafe local staging dependency group"));
}

#[test]
fn staging_waves_group_directory_add_remove_and_metadata_with_descendants() {
    let old_meta = Entry::test_dir(PathBuf::from("b"));
    let mut new_meta = old_meta.clone();
    new_meta.set_mode(0o40700);
    let actions = vec![
        Action::Local(Change::Added(Entry::test_dir(PathBuf::from("a")))),
        local_file("a/file", 5),
        Action::Local(Change::Modified(old_meta, new_meta)),
        local_file("b/file", 5),
        Action::Local(Change::Removed(Entry::test_dir(PathBuf::from("c")))),
        removed_file("c/file", 5),
    ];
    let plan = plan_staging_waves(&actions, staging_budget(5, 20), staging_budget(5, 20)).unwrap();

    assert_eq!(
        plan.waves
            .iter()
            .map(|wave| wave.action_indices.clone())
            .collect::<Vec<_>>(),
        vec![vec![0, 1], vec![2, 3, 4, 5]]
    );
}

fn wave_indices(plan: &StagingWavePlan) -> Vec<Vec<usize>> {
    let indices = |wave: &StagingWave| wave.action_indices.clone();
    plan.waves.iter().map(indices).collect()
}

fn plan_with_limit(actions: &[Action], limit: u64) -> StagingWavePlan {
    let budget = staging_budget(limit, 1000);
    plan_staging_waves(actions, budget, budget).unwrap()
}

/// What an action does, and the modes before and after it. Equality of changes and
/// entries is not enough, because it only compares their paths.
fn summary(action: &Action) -> (&'static str, &'static str, PathBuf, [Option<u32>; 2]) {
    let direction = match action {
        Action::Local(_) => "local",
        Action::Remote(_) => "remote",
        Action::ResolvedLocal(_, _) => "resolved local",
        Action::ResolvedRemote(_, _) => "resolved remote",
        Action::Identical(_, _) => "identical",
        Action::Conflict(_, _) => "conflict",
    };
    let (change, modes) = match action_change(action) {
        Change::Added(new) => ("added", [None, Some(new.mode())]),
        Change::Modified(old, new) => ("modified", [Some(old.mode()), Some(new.mode())]),
        Change::Removed(old) => ("removed", [Some(old.mode()), None]),
    };
    (direction, change, action.path().clone(), modes)
}

fn summaries(actions: &[Action]) -> Vec<(&'static str, &'static str, PathBuf, [Option<u32>; 2])> {
    actions.iter().map(summary).collect()
}

#[test]
fn new_directories_receive_their_contents_in_several_waves() {
    for (mode, private) in [(0o42755, 0o40700), (0o40700, 0o41700)] {
        let mut dir = Entry::test_dir(PathBuf::from("dir"));
        dir.set_mode(mode);
        let file = Entry::test_file(PathBuf::from("dir"), 1);
        let file_mode = Some(file.mode());
        let conflict = || (Change::Added(dir.clone()), Change::Removed(file.clone()));
        let added = Change::Added(dir.clone());
        let replacement = Change::Modified(file.clone(), dir.clone());
        let cases = [
            (Action::Local(added.clone()), None),
            (Action::Remote(added.clone()), None),
            (Action::ResolvedLocal(conflict(), added.clone()), None),
            (Action::ResolvedRemote(conflict(), added), None),
            (Action::Local(replacement.clone()), file_mode),
            (Action::Remote(replacement), file_mode),
        ];
        for (case, old_mode) in cases.iter() {
            let actions = vec![
                case.clone(),
                local_file("dir/a", 6),
                local_file("dir/b", 6),
                local_file("dir/c", 6),
                local_file("z", 4),
            ];
            let plan = plan_with_limit(&actions, 10);

            assert_eq!(wave_indices(&plan), [&[0, 1][..], &[2], &[0, 3, 4]]);
            let waves: Vec<_> = plan
                .waves
                .iter()
                .map(|wave| summaries(&wave.actions(&actions)))
                .collect();
            let (direction, change, path, _) = summary(case);
            let begun = [*old_mode, Some(private)];
            let finished = [Some(private), Some(mode)];
            assert_eq!(waves[0][0], (direction, change, path.clone(), begun));
            assert_eq!(waves[2][0], (direction, "modified", path, finished));
            assert_eq!(waves[0][1..], summaries(&actions[1..2]));
            assert_eq!(waves[1], summaries(&actions[2..3]));
            assert_eq!(waves[2][1..], summaries(&actions[3..]));
        }
    }
}

#[test]
fn nested_directories_are_finished_with_their_last_descendants() {
    let dir = |path: &str| Action::Local(Change::Added(Entry::test_dir(PathBuf::from(path))));
    let actions = vec![
        dir("a"),
        dir("a/b"),
        local_file("a/b/one", 6),
        local_file("a/b/two", 6),
        local_file("a/c", 6),
        dir("a/d"),
        dir("e"),
    ];
    let plan = plan_with_limit(&actions, 10);

    let expected = [&[0, 1, 2][..], &[1, 3], &[0, 4, 5, 6]];
    assert_eq!(wave_indices(&plan), expected);
    let Action::Local(Change::Added(empty)) = &plan.waves[2].actions(&actions)[2] else {
        panic!("the empty directory is not added");
    };
    assert_eq!(empty.mode(), 0o40755);
    // One wave does not need private directories.
    let plan = plan_with_limit(&actions, 100);
    assert_eq!(plan.waves.len(), 1);
    assert_eq!(
        summaries(&plan.waves[0].actions(&actions)),
        summaries(&actions)
    );
    // A directory does not need a wave of its own to come before a large file.
    let actions = vec![dir("a"), dir("a/b"), local_file("a/b/large", 50)];
    assert_eq!(wave_indices(&plan_with_limit(&actions, 10)), [&[0, 1, 2]]);
}

#[test]
fn metadata_of_existing_directories_changes_after_their_contents() {
    let old = Entry::test_dir(PathBuf::from("dir"));
    let mut new = old.clone();
    new.set_mode(0o40555);
    let files = [local_file("dir/a", 6), local_file("dir/b", 6)];
    let change = Change::Modified(old, new.clone());
    let mut actions = vec![Action::Local(change)];
    actions.extend_from_slice(&files);
    let plan = plan_with_limit(&actions, 10);
    assert_eq!(wave_indices(&plan), [&[1][..], &[0, 2]]);
    assert_eq!(
        summary(&plan.waves[1].actions(&actions)[0]),
        summary(&actions[0])
    );

    // Both sides already agree on this one, so nothing about it can wait.
    actions[0] = Action::Identical(Change::Added(new.clone()), Change::Added(new));
    let plan = plan_with_limit(&actions, 10);
    assert_eq!(wave_indices(&plan), [&[0, 1][..], &[2]]);
    assert_eq!(
        summary(&plan.waves[0].actions(&actions)[0]),
        summary(&actions[0])
    );
}

#[test]
fn staging_waves_group_file_to_directory_and_nested_subtrees() {
    let actions = vec![
        Action::Local(Change::Modified(
            Entry::test_file(PathBuf::from("a"), 1),
            Entry::test_dir(PathBuf::from("a")),
        )),
        Action::Local(Change::Added(Entry::test_dir(PathBuf::from("a/b")))),
        local_file("a/b/file", 3),
        local_file("a/sibling", 2),
        local_file("z", 2),
    ];
    let plan = plan_staging_waves(&actions, staging_budget(5, 20), staging_budget(5, 20)).unwrap();
    assert_eq!(plan.waves[0].action_indices, vec![0, 1, 2, 3]);
    assert_eq!(plan.waves[1].action_indices, vec![4]);
}

#[test]
fn staging_waves_inspect_both_identical_directory_forms() {
    let actions = vec![
        Action::Identical(
            Change::Removed(Entry::test_file(PathBuf::from("a"), 1)),
            Change::Removed(Entry::test_dir(PathBuf::from("a"))),
        ),
        removed_file("a/child", 0),
        local_file("z", 2),
    ];
    let plan = plan_staging_waves(&actions, staging_budget(1, 10), staging_budget(1, 10)).unwrap();
    assert_eq!(plan.waves[0].action_indices, vec![0, 1]);
    assert_eq!(plan.waves[1].action_indices, vec![2]);

    let replacement = Action::Identical(
        Change::Removed(Entry::test_file(PathBuf::from("a"), 1)),
        Change::Modified(
            Entry::test_dir(PathBuf::from("a")),
            Entry::test_file(PathBuf::from("a"), 2),
        ),
    );
    let actions = vec![replacement, removed_file("a/child", 0), local_file("z", 2)];
    let plan = plan_staging_waves(&actions, staging_budget(1, 10), staging_budget(1, 10)).unwrap();
    assert_eq!(plan.waves[0].action_indices, vec![0, 1]);
    assert_eq!(plan.local_staged_regular_outputs, 1);
}

#[test]
fn staging_waves_split_independent_files_in_existing_directory() {
    let actions = vec![local_file("dir/a", 6), local_file("dir/b", 6)];
    let plan = plan_staging_waves(&actions, staging_budget(6, 20), staging_budget(6, 20)).unwrap();
    assert_eq!(plan.waves[0].action_indices, vec![0]);
    assert_eq!(plan.waves[1].action_indices, vec![1]);
}

#[test]
fn staging_waves_keep_bidirectional_directory_subtree_together() {
    let actions = vec![
        Action::Remote(Change::Added(Entry::test_dir(PathBuf::from("dir")))),
        local_file("dir/from-remote", 5),
        remote_file("dir/to-remote", 6),
    ];
    let plan = plan_staging_waves(&actions, staging_budget(5, 10), staging_budget(6, 10)).unwrap();
    assert_eq!(plan.waves.len(), 1);
    assert_eq!(plan.waves[0].action_indices, vec![0, 1, 2]);
    assert_eq!(plan.waves[0].local_reconstructed_bytes, 5);
    assert_eq!(plan.waves[0].remote_reconstructed_bytes, 6);
}

#[test]
fn staging_waves_count_only_reconstructed_regular_outputs() {
    let old_file = Entry::test_file_with_size(PathBuf::from("a"), 9, 1);
    let mut metadata_file = old_file.clone();
    metadata_file.set_mode(0o100600);
    let actions = vec![
        Action::Local(Change::Modified(old_file, metadata_file)),
        Action::Remote(Change::Removed(Entry::test_file_with_size(
            PathBuf::from("b"),
            20,
            2,
        ))),
        Action::Identical(
            Change::Added(Entry::test_file_with_size(PathBuf::from("c"), 30, 3)),
            Change::Added(Entry::test_file_with_size(PathBuf::from("c"), 30, 3)),
        ),
    ];
    let plan = plan_staging_waves(&actions, staging_budget(0, 0), staging_budget(0, 0)).unwrap();
    assert_eq!(plan.waves.len(), 1);
    assert_eq!(plan.waves[0].action_indices, vec![0, 1, 2]);
    assert_eq!(plan.local_reconstructed_bytes, 0);
    assert_eq!(plan.remote_reconstructed_bytes, 0);
    assert_eq!(plan.local_staged_regular_outputs, 0);
    assert_eq!(plan.remote_staged_regular_outputs, 0);
}

#[test]
fn staging_waves_use_full_reconstructed_sizes_for_modified_files() {
    let actions = vec![
        Action::Local(Change::Modified(
            Entry::test_file_with_size(PathBuf::from("a"), 4, 1),
            Entry::test_file_with_size(PathBuf::from("a"), 9, 2),
        )),
        Action::Remote(Change::Modified(
            Entry::test_symlink(PathBuf::from("b"), PathBuf::from("target")),
            Entry::test_file_with_size(PathBuf::from("b"), 11, 3),
        )),
    ];
    let plan =
        plan_staging_waves(&actions, staging_budget(20, 20), staging_budget(20, 20)).unwrap();

    assert_eq!(plan.local_reconstructed_bytes, 9);
    assert_eq!(plan.remote_reconstructed_bytes, 11);
    assert_eq!(plan.local_staged_regular_outputs, 1);
    assert_eq!(plan.remote_staged_regular_outputs, 1);
}

#[test]
fn staging_waves_classify_resolved_directions_and_empty_outputs() {
    let local_change = Change::Added(Entry::test_file_with_size(PathBuf::from("a"), 0, 0));
    let remote_change = Change::Added(Entry::test_file_with_size(PathBuf::from("b"), 7, 7));
    let actions = vec![
        Action::ResolvedLocal((local_change.clone(), local_change.clone()), local_change),
        Action::ResolvedRemote(
            (remote_change.clone(), remote_change.clone()),
            remote_change,
        ),
    ];
    let plan = plan_staging_waves(&actions, staging_budget(7, 7), staging_budget(7, 7)).unwrap();
    assert_eq!(plan.local_staged_regular_outputs, 1);
    assert_eq!(plan.local_reconstructed_bytes, 0);
    assert_eq!(plan.remote_staged_regular_outputs, 1);
    assert_eq!(plan.remote_reconstructed_bytes, 7);
}

#[test]
fn staging_waves_keep_resolved_directory_history_with_descendants() {
    let removed_dir = Change::Removed(Entry::test_dir(PathBuf::from("a")));
    let resolved_file = Change::Added(Entry::test_file_with_size(PathBuf::from("a"), 11, 11));
    let child_removed = Change::Removed(Entry::test_file(PathBuf::from("a/child"), 1));
    let actions = vec![
        Action::ResolvedLocal((removed_dir.clone(), removed_dir), resolved_file),
        Action::Identical(child_removed.clone(), child_removed),
        local_file("z", 1),
    ];
    let plan =
        plan_staging_waves(&actions, staging_budget(10, 20), staging_budget(10, 20)).unwrap();
    assert_eq!(plan.waves[0].action_indices, vec![0, 1]);
    assert!(plan.waves[0].local_exceeds_budget);
    assert_eq!(plan.waves[1].action_indices, vec![2]);

    let directory_to_file = Action::ResolvedRemote(
        (
            Change::Modified(
                Entry::test_dir(PathBuf::from("a")),
                Entry::test_file(PathBuf::from("a"), 2),
            ),
            Change::Removed(Entry::test_dir(PathBuf::from("a"))),
        ),
        Change::Added(Entry::test_file(PathBuf::from("a"), 2)),
    );
    let plan = plan_staging_waves(
        &[directory_to_file],
        staging_budget(10, 10),
        staging_budget(10, 10),
    )
    .unwrap();
    assert_eq!(plan.remote_staged_regular_outputs, 1);
}

#[test]
fn staging_waves_group_directory_to_file_replacements_with_descendants() {
    let replaced = || {
        Change::Modified(
            Entry::test_dir(PathBuf::from("a")),
            Entry::test_file_with_size(PathBuf::from("a"), 11, 8),
        )
    };
    let removed = || Change::Removed(Entry::test_file(PathBuf::from("a/child"), 1));
    for (replacement, child, outputs) in [
        (Action::Local(replaced()), Action::Local(removed()), 1),
        (
            Action::Identical(replaced(), replaced()),
            Action::Identical(removed(), removed()),
            0,
        ),
    ] {
        let actions = vec![replacement, child, local_file("b", 1)];
        let plan =
            plan_staging_waves(&actions, staging_budget(1, 20), staging_budget(1, 20)).unwrap();
        let group = plan
            .waves
            .iter()
            .find(|wave| wave.action_indices.contains(&0))
            .unwrap();
        assert!(group.action_indices.contains(&1));
        assert_eq!(plan.local_staged_regular_outputs, outputs + 1);
        assert_eq!(group.local_exceeds_budget, outputs == 1);
    }
}

#[test]
fn staging_waves_reject_invalid_action_sequences() {
    let cases = [
        vec![local_file("b", 1), local_file("a", 1)],
        vec![local_file("a", 1), remote_file("a", 1)],
        vec![Action::Conflict(
            Change::Added(Entry::test_file(PathBuf::from("a"), 1)),
            Change::Added(Entry::test_file(PathBuf::from("a"), 2)),
        )],
    ];
    for actions in cases {
        assert!(plan_staging_waves(
            &actions,
            staging_budget(u64::MAX, u64::MAX),
            staging_budget(u64::MAX, u64::MAX),
        )
        .is_err());
    }
}

#[test]
fn staging_waves_report_dependency_group_byte_overflow() {
    let actions = vec![
        Action::Local(Change::Added(Entry::test_dir(PathBuf::from("dir")))),
        local_file("dir/a", u64::MAX),
        local_file("dir/b", 1),
    ];
    let error = plan_staging_waves(
        &actions,
        staging_budget(u64::MAX, u64::MAX),
        staging_budget(u64::MAX, u64::MAX),
    )
    .unwrap_err();
    assert!(error.to_string().contains("overflow"), "{}", error);
}

#[test]
fn staging_reserve_rejects_invalid_serialized_percentage() {
    let error = serde_json::from_str::<StagingReserve>(r#"{"BasisPoints":10000}"#).unwrap_err();
    assert!(error.to_string().contains("less than 100%"));

    let reserve = StagingReserve::BasisPoints(725);
    let encoded = bincode::serde::encode_to_vec(reserve, bincode::config::standard()).unwrap();
    let (decoded, consumed): (StagingReserve, usize) =
        bincode::serde::decode_from_slice(&encoded, bincode::config::standard()).unwrap();
    assert_eq!(decoded, reserve);
    assert_eq!(consumed, encoded.len());
}

#[test]
fn staging_waves_count_private_copies_of_hard_linked_files() {
    let metadata_only = |path: &str| {
        let old = Entry::test_file_with_size(PathBuf::from(path), 6, 1);
        let mut new = old.clone();
        new.set_mode(libc::S_IFREG as u32 | 0o600);
        Change::Modified(old, new)
    };
    let actions = vec![
        Action::Local(metadata_only("a")),
        Action::Local(metadata_only("b")),
        Action::Remote(metadata_only("c")),
        Action::Remote(metadata_only("d")),
        Action::Local(metadata_only("e")),
    ];
    assert_eq!(
        file_metadata_targets(&actions),
        ["a", "b", "e"].map(PathBuf::from)
    );
    let linked = |local: &[&str], remote: &[&str]| HardLinkedTargets {
        local: local.iter().map(PathBuf::from).collect(),
        remote: remote.iter().map(PathBuf::from).collect(),
    };
    let budget = staging_budget(10, 20);
    let plan = |linked| super::plan_staging_waves(&actions, linked, budget, budget).unwrap();

    let unlinked = plan(linked(&[], &[]));
    assert_eq!(unlinked.waves.len(), 1);
    assert_eq!(unlinked.local_staged_regular_outputs, 0);

    // Each side only counts its own files.
    let one = plan(linked(&["a", "c"], &["d", "e"]));
    assert_eq!(one.waves.len(), 1);
    assert_eq!(
        (
            one.local_reconstructed_bytes,
            one.remote_reconstructed_bytes
        ),
        (6, 6)
    );
    assert_eq!(
        (
            one.local_staged_regular_outputs,
            one.remote_staged_regular_outputs
        ),
        (1, 1)
    );
    let two = plan(linked(&["a", "b"], &[]));
    assert_eq!(two.waves.len(), 2);
    assert_eq!(two.local_reconstructed_bytes, 12);

    // A copy that does not fit has to be a clone.
    let linked = linked(&["a"], &[]);
    let small = |cow_clone_supported| StagingBudget {
        cow_clone_supported,
        ..staging_budget(5, 5)
    };
    assert!(
        super::plan_staging_waves(&actions, linked.clone(), small(false), small(false)).is_err()
    );
    let plan = super::plan_staging_waves(&actions, linked, small(true), small(true)).unwrap();
    assert!(plan.waves[0].local_requires_cow_capacity);
}
