//! Snapshots that claim to describe the same sync but disagree, and `--reconcile`.

use super::*;

const LEFT: (&str, &[u8]) = ("left/l = update local", b"l");
const RIGHT: (&str, &[u8]) = ("left/l = update local", b"r");
const CONFIRM: (&str, &[u8]) = ("Do you want to continue?", b"y");
const DISAGREE: &str = "The saved snapshots disagree about scope.";
const RECONCILED: &str = "Reconciled scope; both sides match.";
const NO_CHANGES: &str = "No changes detected";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct EntryFixture {
    path: PathBuf,
    size: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
    ino: u64,
    mode: u32,
    target: Option<PathBuf>,
    is_dir: bool,
    checksum: u32,
    digest: Option<[u8; 32]>,
}

fn entries(state: &Path) -> Vec<EntryFixture> {
    let bytes = fs::read(state).unwrap();
    let ((_, entries), _): ((HeaderFixture, Vec<EntryFixture>), usize) =
        bincode::serde::decode_from_slice(&bytes[9..], bincode::config::legacy()).unwrap();
    entries
}

/// Change what a snapshot lists, but not which sync it claims to describe.
fn edit_entries(state: &Path, edit: impl FnOnce(&mut Vec<EntryFixture>)) {
    let (header, mut entries) = (header(state), entries(state));
    edit(&mut entries);
    entries.sort_by(|a, b| a.path.cmp(&b.path));
    let mut bytes = b"DUETSNP\0\x03".to_vec();
    let config = bincode::config::legacy();
    bytes.extend(bincode::serde::encode_to_vec((header, entries), config).unwrap());
    fs::write(state, bytes).unwrap();
}

/// Save the entries of a snapshot as releases before the V3 format did.
fn downgrade_to_v2(state: &Path) {
    let entries: Vec<_> = entries(state)
        .into_iter()
        .map(|entry| EntryV2Fixture {
            path: entry.path,
            size: entry.size,
            mtime: entry.mtime,
            ino: entry.ino,
            mode: entry.mode,
            target: entry.target,
            is_dir: entry.is_dir,
            checksum: entry.checksum,
            digest: entry.digest,
        })
        .collect();
    let mut bytes = b"DUETSNP\0\x02".to_vec();
    bytes.extend(bincode::serde::encode_to_vec(entries, bincode::config::legacy()).unwrap());
    fs::write(state, bytes).unwrap();
}

/// The same for releases before the V2 format, which did not record content digests.
fn downgrade_to_v1(state: &Path) {
    let entries: Vec<_> = entries(state)
        .into_iter()
        .map(|entry| LegacyEntryFixture {
            path: entry.path,
            size: entry.size,
            mtime: entry.mtime,
            ino: entry.ino,
            mode: entry.mode,
            target: entry.target,
            is_dir: entry.is_dir,
            checksum: entry.checksum,
        })
        .collect();
    let config = bincode::config::legacy();
    fs::write(
        state,
        bincode::serde::encode_to_vec(entries, config).unwrap(),
    )
    .unwrap();
}

fn entry<'a>(entries: &'a mut Vec<EntryFixture>, path: &str) -> &'a mut EntryFixture {
    entries
        .iter_mut()
        .find(|entry| entry.path == Path::new(path))
        .unwrap()
}

fn outside(state: &Path) -> Vec<EntryFixture> {
    let mut entries = entries(state);
    entries.retain(|entry| !entry.path.starts_with("scope"));
    entries
}

/// Write the same file on both sides, as if something else had copied it.
fn write_both(case: &SyncCase, path: &str, contents: &str) {
    for root in [&case.local, &case.remote] {
        write(&root.join(path), contents);
        let mtime = filetime::FileTime::from_unix_time(1_600_000_000, 0);
        filetime::set_file_mtime(root.join(path), mtime).unwrap();
    }
}

/// A synchronized pair whose snapshots are precise.
fn settled_case() -> SyncCase {
    let case = SyncCase::new_with_rules("+.\n");
    for directory in ["scope", "other"] {
        fs::create_dir(case.local.join(directory)).unwrap();
        for file in ["a", "b", "c"] {
            write(&case.local.join(directory).join(file), "initial");
        }
    }
    std::os::unix::fs::symlink("a", case.local.join("scope/link")).unwrap();
    assert_success(case.sync());
    let_files_settle();
    assert_success(case.sync());
    case
}

/// One snapshot lists a file that neither side has.
fn list_missing_file(case: &SyncCase, side: usize, path: &str) {
    edit_entries(&states(case)[side], |entries| {
        let mut gone = entry(entries, "other/a").clone();
        gone.path = PathBuf::from(path);
        entries.push(gone);
    });
}

fn snapshots(case: &SyncCase) -> [Vec<u8>; 2] {
    states(case).map(|state| fs::read(state).unwrap())
}

fn generation(case: &SyncCase) -> u64 {
    paired_headers(case)[0].generation
}

fn succeeds(output: Output, expected: &[&str]) -> String {
    let text = combined_output(&output);
    assert_success(output);
    for expected in expected {
        assert!(text.contains(expected), "expected {:?}: {}", expected, text);
    }
    text
}

#[test]
fn snapshots_that_disagree_about_a_path_are_repaired_there() {
    for side in [0, 1] {
        for args in [&["-b", "scope"][..], &["-y", "scope"], &["-iy", "scope"]] {
            let case = settled_case();
            // Both sides have the same new files, which only one snapshot knows about.
            write_both(&case, "scope/a", "updated elsewhere");
            write_both(&case, "scope/new", "added elsewhere");
            let known = states(&case)[side].clone();
            let config = [&case.local, &case.remote][side].join("scope/a");
            edit_entries(&known, |entries| {
                let metadata = fs::metadata(config).unwrap();
                let updated = entry(entries, "scope/a");
                updated.size = metadata.size();
                updated.mtime = metadata.mtime();
                updated.digest = Some([1; 32]);
            });
            // It also lists one that is gone, so that the other side seems to have it.
            list_missing_file(&case, side, "scope/gone");
            write(&case.local.join("other/b"), "edited");
            let before = generation(&case);
            let kept = states(&case).map(|state| outside(&state));
            let trees = [tree(&case.local), tree(&case.remote)];

            let text = succeeds(case.run(args), &[DISAGREE, RECONCILED]);

            assert!(!text.contains("conflict"), "{}", text);
            assert_eq!([tree(&case.local), tree(&case.remote)], trees);
            assert_eq!(generation(&case), before + 1);
            for (state, kept) in states(&case).iter().zip(kept) {
                assert_eq!(outside(state), kept);
                let paths: Vec<_> = entries(state).into_iter().map(|e| e.path).collect();
                assert!(paths.contains(&PathBuf::from("scope/new")));
                assert!(!paths.contains(&PathBuf::from("scope/gone")));
            }
            // It only happens once, and does not hide changes elsewhere.
            succeeds(case.sync_with_args(&["scope"]), &[NO_CHANGES]);
            assert_eq!(generation(&case), before + 1);
            let text = succeeds(case.sync(), &[]);
            assert!(!text.contains("disagree"), "{}", text);
            assert_eq!(read(&case.remote.join("other/b")), "edited");
            assert_in_sync(&case);
        }
    }
}

#[test]
fn snapshots_that_disagree_are_compared_in_full_by_an_unrestricted_sync() {
    let case = settled_case();
    list_missing_file(&case, 0, "scope/gone");
    let before = generation(&case);
    succeeds(
        case.sync(),
        &[
            "disagree with each other. Comparing both sides in full",
            "Reconciled everything; both sides match.",
        ],
    );
    assert_eq!(generation(&case), before + 1);
    assert_in_sync(&case);
}

/// Unless it is about what is left out.
#[test]
fn exclusions_are_neither_compared_nor_repaired() {
    let case = settled_case();
    list_missing_file(&case, 1, "scope/gone");
    let before = snapshots(&case);
    succeeds(case.sync_with_args(&["--exclude", "scope"]), &[NO_CHANGES]);
    assert_eq!(snapshots(&case), before);

    list_missing_file(&case, 1, "other/gone");
    succeeds(
        case.sync_with_args(&["--exclude", "scope"]),
        &["Reconciled everything except scope; both sides match."],
    );
    let listed = |path: &str| {
        states(&case).map(|state| entries(&state).iter().any(|e| e.path == Path::new(path)))
    };
    assert_eq!(listed("other/gone"), [false, false]);
    assert_eq!(listed("scope/gone"), [false, true]);
    succeeds(case.sync(), &["Reconciled everything; both sides match."]);
    assert_eq!(listed("scope/gone"), [false, false]);
}

/// Digests of files that did not seem to change come from a snapshot that is wrong.
#[test]
fn reconciling_reads_the_files() {
    let case = settled_case();
    let before = generation(&case);
    edit_entries(&states(&case)[1], |entries| {
        entry(entries, "scope/a").digest = Some([1; 32]);
    });
    succeeds(case.sync_with_args(&["scope"]), &[DISAGREE, RECONCILED]);
    assert_eq!(generation(&case), before + 1);

    // One file differs, although each side has what its snapshot seems to say.
    overwrite_keeping_mtime(&case.remote.join("scope/b"), "changed");
    let metadata = fs::metadata(case.remote.join("scope/b")).unwrap();
    edit_entries(&states(&case)[1], |entries| {
        let hidden = entry(entries, "scope/b");
        hidden.ctime = metadata.ctime();
        hidden.ctime_nsec = metadata.ctime_nsec();
    });
    list_missing_file(&case, 0, "scope/gone");
    let_files_settle();
    for state in states(&case) {
        filetime::set_file_mtime(&state, filetime::FileTime::now()).unwrap();
        // The cutoff in the header is older than the edit.
        let mut later = header(&state);
        later.saved_at = metadata.ctime() + 1;
        let entries = entries(&state);
        let mut bytes = b"DUETSNP\0\x03".to_vec();
        let config = bincode::config::legacy();
        bytes.extend(bincode::serde::encode_to_vec((later, entries), config).unwrap());
        fs::write(state, bytes).unwrap();
    }
    let output = case.sync_with_args(&["scope"]);
    let text = combined_output(&output);
    assert_refused(output, "1 conflicts found");
    assert!(text.contains("scope/b"), "{}", text);
}

/// Three differences below `scope`, and one elsewhere.
fn differing_case() -> SyncCase {
    let case = settled_case();
    write(&case.local.join("scope/a"), "local edit");
    write(&case.remote.join("scope/a"), "remote edit!");
    fs::remove_file(case.local.join("scope/b")).unwrap();
    write(&case.remote.join("scope/new"), "added");
    write(&case.local.join("other/b"), "edited");
    case
}

#[test]
fn differences_are_conflicts_if_the_snapshots_disagree() {
    for requested in [false, true] {
        let case = differing_case();
        let option: &[&str] = if requested {
            &["--reconcile"]
        } else {
            list_missing_file(&case, 1, "scope/gone");
            &[]
        };
        let notice = if requested {
            "Comparing scope on both sides, whatever"
        } else {
            DISAGREE
        };
        let before = snapshots(&case);
        let trees = [tree(&case.local), tree(&case.remote)];
        let args = |more: &[&'static str]| [option, more, &["scope"]].concat();

        let output = case.sync_with_args(&args(&[]));
        let text = combined_output(&output);
        assert_refused(output, "3 conflicts found");
        for expected in [notice, "Run the same command without -b to choose"] {
            assert!(text.contains(expected), "{}", text);
        }
        assert!(!text.contains("other/b"), "{}", text);
        let output = case.sync_with_args(&args(&["--force"]));
        assert_refused(output, "every conflict has to be resolved");
        for dry_run in [&["--dry-run"][..], &["--dry-run", "-b"], &["-n", "-y"]] {
            let text = succeeds(
                case.run(&args(dry_run)),
                &[notice, "3 unresolved conflicts"],
            );
            for path in ["scope/a", "scope/b", "scope/new"] {
                assert!(text.contains(path), "{}", text);
            }
        }
        assert_eq!(snapshots(&case), before);
        assert_eq!([tree(&case.local), tree(&case.remote)], trees);

        // Keep the local edit, restore `b`, and delete `new`. `-y` still asks.
        let kept = states(&case).map(|state| outside(&state));
        let generation_before = generation(&case);
        let answers = [RIGHT, LEFT, RIGHT, CONFIRM];
        let (succeeded, output) = interactive_sync(&case, &args(&["-y"]), &answers);
        assert!(succeeded, "{}", output);
        for root in [&case.local, &case.remote] {
            assert_eq!(read(&root.join("scope/a")), "local edit");
            assert_eq!(read(&root.join("scope/b")), "initial");
            assert!(!root.join("scope/new").exists());
        }
        assert_eq!(read(&case.remote.join("other/b")), "initial");
        assert_eq!(generation(&case), generation_before + 1);
        for (state, kept) in states(&case).iter().zip(kept) {
            assert_eq!(outside(state), kept);
        }
        succeeds(case.sync_with_args(&["scope"]), &[NO_CHANGES]);
        succeeds(case.sync(), &[]);
        assert_eq!(read(&case.remote.join("other/b")), "edited");
        assert_in_sync(&case);
    }
}

#[test]
fn dry_runs_do_not_repair_snapshots() {
    let case = settled_case();
    list_missing_file(&case, 0, "scope/gone");
    let before = snapshots(&case);
    for option in [&[][..], &["--reconcile"]] {
        for mode in ["-n", "-nb", "-ny"] {
            let args = [option, &[mode, "scope"]].concat();
            let text = succeeds(
                case.run(&args),
                &["Both sides match", "no changes detected"],
            );
            assert!(!text.contains("Reconciled"), "{}", text);
            assert_eq!(snapshots(&case), before);
        }
    }
}

/// Decisions of the user are in the snapshots after the first wave.
#[test]
fn reconciling_a_path_resumes_after_an_interruption_between_waves() {
    let case = settled_case();
    let new = |file: &str| file.repeat(3 * 1024);
    for file in ["a", "b", "c"] {
        write(&case.local.join("scope").join(file), &new(file));
    }
    write(&case.local.join("scope/d"), &new("d"));
    write(&case.local.join("other/b"), "edited");
    list_missing_file(&case, 1, "scope/gone");
    let kept = states(&case).map(|state| outside(&state));
    let before = generation(&case);

    // Update `a` and `c` on the right, `b` on the left, and delete `d`.
    let mut sync = case.command(&["--staging-limit", "4KiB", "scope"]);
    sync.env("DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS", "30000");
    let (status, output) = run_on_terminal(sync, &[RIGHT, LEFT, RIGHT, LEFT, CONFIRM], || {
        fs::read_to_string(case.remote.join("scope/a")).map_or(false, |a| a == new("a"))
    });
    assert_eq!(status.code(), Some(6), "{}", output);
    assert!(output.contains(DISAGREE), "{}", output);
    assert_eq!(read(&case.remote.join("scope/c")), "initial");
    assert_eq!(generation(&case), before + 1);

    let text = succeeds(case.sync_with_args(&["scope"]), &[]);

    assert!(!text.contains("disagree"), "{}", text);
    for root in [&case.local, &case.remote] {
        assert_eq!(read(&root.join("scope/a")), new("a"));
        assert_eq!(read(&root.join("scope/b")), "initial");
        assert_eq!(read(&root.join("scope/c")), new("c"));
        assert!(!root.join("scope/d").exists());
    }
    for (state, kept) in states(&case).iter().zip(kept) {
        assert_eq!(outside(state), kept);
    }
    assert_eq!(read(&case.remote.join("other/b")), "initial");
    succeeds(case.sync(), &[]);
    assert_in_sync(&case);
}

/// If it dies while it changes files, only comparing everything helps, as always.
#[test]
fn a_path_is_not_enough_after_a_crash() {
    let case = settled_case();
    for file in ["a", "b"] {
        write(&case.local.join("scope").join(file), "edited");
    }
    list_missing_file(&case, 1, "scope/gone");
    let mut sync = case.command(&["scope"]);
    sync.env("DUET_TEST_CRASH_AFTER_CHANGES", "remote:1");
    let (status, output) = run_on_terminal(sync, &[RIGHT, RIGHT, CONFIRM], || false);
    assert!(!status.success(), "{}", output);
    recovery::wait_for_exit(&case);

    for args in [
        &["scope"][..],
        &["--reconcile", "scope"],
        &["--reconcile", "--exclude", "other"],
        &["--reconcile", "--dry-run", "scope"],
    ] {
        assert_refused(case.sync_with_args(args), "have to be compared in full");
    }
    let output = case.sync_with_args(&["--reconcile"]);
    assert_refused(output, "because the previous sync was interrupted");
    assert_refused(
        case.sync_with_args(&["--reconcile", "scope"]),
        "have to be compared in full",
    );
    let (succeeded, output) = interactive_sync(&case, &["--reconcile"], &[RIGHT, CONFIRM]);
    assert!(succeeded, "{}", output);
    assert_eq!(read(&case.remote.join("scope/b")), "edited");
    assert_in_sync(&case);
}

const NOTE: &str = "also disagree outside of other";

/// Releases before the V3 format did not notice that snapshots disagree. An upgrade that
/// died may have reached only one side.
#[test]
fn upgrades_mention_disagreements_elsewhere() {
    for (outdated, listing) in [(&[0, 1][..], 0), (&[0], 0), (&[0], 1), (&[1], 0), (&[1], 1)] {
        let case = settled_case();
        write_both(&case, "scope/new", "added elsewhere");
        list_missing_file(&case, listing, "scope/gone");
        // A pair without V3 snapshots starts to count again.
        let last = if outdated.len() == 2 {
            0
        } else {
            generation(&case)
        };
        for &side in outdated {
            downgrade_to_v2(&states(&case)[side]);
        }
        write(&case.local.join("other/b"), "edited");
        let before = snapshots(&case);
        succeeds(case.run(&["-n", "other"]), &[NOTE]);
        assert_eq!(snapshots(&case), before);

        let text = succeeds(case.sync_with_args(&["other"]), &[NOTE]);

        assert!(!text.contains("Reconciled"), "{}", text);
        assert_eq!(read(&case.remote.join("other/b")), "edited");
        // Now they pretend to agree about everything.
        assert_eq!(generation(&case), last + 1);
        let text = succeeds(case.sync_with_args(&["other"]), &[NO_CHANGES]);
        assert!(!text.contains("disagree"), "{}", text);
        succeeds(case.sync_with_args(&["scope"]), &[DISAGREE, RECONCILED]);
        assert_eq!(generation(&case), last + 2);
        assert_in_sync(&case);
    }
}

#[test]
fn upgrades_do_not_mention_what_agrees_or_is_excluded_by_the_profile() {
    let case = settled_case();
    let profile = fs::read_to_string(&case.profile).unwrap();
    let agreeing = snapshots(&case);
    for outdated in [&[0, 1][..], &[0], &[1]] {
        for listing in [None, Some(0), Some(1)] {
            for (state, snapshot) in states(&case).iter().zip(&agreeing) {
                fs::write(state, snapshot).unwrap();
            }
            if let Some(side) = listing {
                list_missing_file(&case, side, "scope/gone");
            }
            for &side in outdated {
                downgrade_to_v2(&states(&case)[side]);
            }
            for (rules, excluded) in [
                ("+.\n", false),
                ("+.\n-scope/gone\n", true),
                ("+.\n[ignore]\ngon*\n", true),
            ] {
                write(&case.profile, &profile.replace("+.\n", rules));
                let text = succeeds(case.run(&["-n", "other"]), &[]);
                let expected = listing.is_some() && !excluded;
                assert_eq!(text.contains(NOTE), expected, "{:?}: {}", outdated, text);
            }
        }
    }
}

/// A restricted sync leaves files elsewhere without content digests if it upgrades V1
/// snapshots. Comparing them later must not make up for a disagreement by guessing.
#[test]
fn missing_digests_do_not_hide_disagreements() {
    let case = settled_case();
    let agreeing = snapshots(&case);
    let roots = [&case.local, &case.remote];
    let aside = case.home.join("aside");
    let restore = || {
        for (state, snapshot) in states(&case).iter().zip(&agreeing) {
            fs::write(state, snapshot).unwrap();
        }
    };
    let forget_digests = |sides: &[usize]| {
        for &side in sides {
            edit_entries(&states(&case)[side], |entries| {
                entry(entries, "scope/a").digest = None;
            });
        }
    };
    for undigested in [&[0][..], &[1], &[0, 1]] {
        for deleting in 0..2 {
            fs::rename(roots[deleting].join("scope/b"), &aside).unwrap();
            for listing in 0..2 {
                for disagreement in ["missing", "mtime", "digest"] {
                    restore();
                    forget_digests(undigested);
                    let state = &states(&case)[listing];
                    match disagreement {
                        "missing" => list_missing_file(&case, listing, "scope/gone"),
                        "mtime" => edit_entries(state, |entries| {
                            entry(entries, "scope/b").mtime -= 1;
                        }),
                        // As if the contents had the same checksum.
                        _ => edit_entries(state, |entries| {
                            entry(entries, "scope/c").digest = Some([1; 32]);
                        }),
                    }
                    let before = snapshots(&case);

                    let output = case.sync_with_args(&["scope"]);

                    let text = combined_output(&output);
                    assert_refused(output, "1 conflicts found");
                    assert!(text.contains(DISAGREE), "{}", text);
                    let output = case.sync_with_args(&["--force", "scope"]);
                    assert_refused(output, "every conflict has to be resolved");
                    assert!(roots[1 - deleting].join("scope/b").exists());
                    assert_eq!(snapshots(&case), before);
                }
            }
            // The deletion alone is not one.
            restore();
            forget_digests(undigested);
            let text = succeeds(case.run(&["-nb", "scope"]), &["scope/b"]);
            assert!(!text.contains("disagree"), "{}", text);
            assert!(!text.contains("conflict"), "{}", text);
            fs::rename(&aside, roots[deleting].join("scope/b")).unwrap();
        }

        restore();
        forget_digests(undigested);
        list_missing_file(&case, 0, "scope/gone");
        succeeds(case.sync_with_args(&["scope"]), &[DISAGREE, RECONCILED]);
        for state in states(&case) {
            let entries = entries(&state);
            assert!(entries.iter().all(|e| e.path != Path::new("scope/gone")));
            assert!(entries
                .iter()
                .all(|e| e.digest.is_some() || e.is_dir || e.target.is_some()));
        }
    }
}

#[test]
fn restricted_upgrades_from_v1_do_not_hide_disagreements() {
    for listing in [None, Some(0), Some(1)] {
        let case = settled_case();
        if let Some(side) = listing {
            list_missing_file(&case, side, "scope/gone");
        }
        for state in states(&case) {
            downgrade_to_v1(&state);
        }
        write(&case.local.join("other/b"), "edited");

        let text = succeeds(case.sync_with_args(&["other"]), &[]);

        assert_eq!(text.contains(NOTE), listing.is_some(), "{}", text);
        assert_eq!(read(&case.remote.join("other/b")), "edited");
        for state in states(&case) {
            assert_eq!(entry(&mut entries(&state), "scope/b").digest, None);
        }

        fs::remove_file(case.local.join("scope/b")).unwrap();
        let output = case.sync_with_args(&["scope"]);
        if listing.is_none() {
            succeeds(output, &[]);
            assert!(!case.remote.join("scope/b").exists());
        } else {
            assert_refused(output, "1 conflicts found");
            assert_eq!(read(&case.remote.join("scope/b")), "initial");
            let answers = [RIGHT, CONFIRM];
            let (succeeded, output) = interactive_sync(&case, &["scope"], &answers);
            assert!(succeeded, "{}", output);
        }
        assert_in_sync(&case);
    }
}

/// It is not a disagreement that only one side knows the digest of a file.
#[test]
fn upgrades_do_not_mention_missing_digests() {
    let case = settled_case();
    let agreeing = snapshots(&case);
    for side in 0..2 {
        for disagreement in [None, Some("scope/gone"), Some("scope/c")] {
            for (state, snapshot) in states(&case).iter().zip(&agreeing) {
                fs::write(state, snapshot).unwrap();
            }
            match disagreement {
                Some("scope/c") => edit_entries(&states(&case)[side], |entries| {
                    entry(entries, "scope/c").digest = Some([1; 32]);
                }),
                Some(path) => list_missing_file(&case, side, path),
                None => {}
            }
            edit_entries(&states(&case)[side], |entries| {
                entry(entries, "scope/a").digest = None;
            });
            downgrade_to_v2(&states(&case)[1 - side]);
            let text = succeeds(case.run(&["-n", "other"]), &[]);
            assert_eq!(text.contains(NOTE), disagreement.is_some(), "{}", text);
        }
    }
}

/// Finding out would take time for the whole snapshot.
#[test]
fn current_snapshots_are_only_checked_in_the_scope() {
    let case = settled_case();
    list_missing_file(&case, 0, "scope/gone");
    let before = snapshots(&case);
    let text = succeeds(case.sync_with_args(&["other"]), &[NO_CHANGES]);
    assert!(!text.contains("disagree"), "{}", text);
    assert_eq!(snapshots(&case), before);
}

#[test]
fn matching_paths_can_be_reconciled_on_request() {
    for (args, name) in [
        (&["scope"][..], "scope"),
        (&["--exclude", "other"], "everything except other"),
        (&["--exclude", "scope/a", "scope"], "scope except scope/a"),
        (&[], "everything"),
    ] {
        let case = settled_case();
        write_both(&case, "scope/new", "added elsewhere");
        if !args.is_empty() {
            write(&case.local.join("other/b"), "edited");
        }
        let before = generation(&case);
        let kept = states(&case).map(|state| outside(&state));

        let args = [args, &["--reconcile"]].concat();
        let confirmation = format!("Reconciled {}; both sides match.", name);
        let text = succeeds(case.sync_with_args(&args), &[&confirmation]);

        assert!(!text.contains("disagree"), "{}", text);
        assert_eq!(generation(&case), before + 1);
        for (state, kept) in states(&case).iter().zip(kept) {
            assert_eq!(outside(state), kept);
            assert!(entries(state)
                .iter()
                .any(|e| e.path == Path::new("scope/new")));
        }
        let text = succeeds(case.sync(), &[]);
        assert!(!text.contains("disagree"), "{}", text);
        assert_in_sync(&case);
    }
}

#[test]
fn exclusions_keep_their_entries_when_reconciling_on_request() {
    let case = differing_case();
    let args = ["--reconcile", "--exclude", "scope/a", "scope"];
    let output = case.sync_with_args(&args);
    let text = combined_output(&output);
    assert_refused(output, "2 conflicts found");
    assert!(!text.contains("B   scope/a"), "{}", text);
    let excluded = |state: &PathBuf| entry(&mut entries(state), "scope/a").clone();
    let kept = [0, 1].map(|side| excluded(&states(&case)[side]));

    let (succeeded, output) = interactive_sync(&case, &args, &[LEFT, LEFT, CONFIRM]);

    assert!(succeeded, "{}", output);
    for root in [&case.local, &case.remote] {
        assert_eq!(read(&root.join("scope/b")), "initial");
        assert_eq!(read(&root.join("scope/new")), "added");
    }
    assert_eq!([0, 1].map(|side| excluded(&states(&case)[side])), kept);
    // Both sides changed it since then, and the snapshots still tell.
    assert_refused(case.sync_with_args(&["scope"]), "1 conflicts found");
}

#[test]
fn a_first_sync_can_reconcile() {
    let case = SyncCase::new_with_rules("+.\n");
    for root in [&case.local, &case.remote] {
        fs::create_dir(root.join("scope")).unwrap();
    }
    write_both(&case, "scope/a", "same");
    write(&case.local.join("other"), "added");
    succeeds(
        case.sync_with_args(&["--reconcile", "scope"]),
        &[RECONCILED],
    );
    assert_eq!(generation(&case), 1);
    assert!(!case.remote.join("other").exists());
    succeeds(case.sync(), &[]);
    assert_in_sync(&case);
}

#[test]
fn reconciling_does_not_confirm_a_changed_root() {
    let case = settled_case();
    list_missing_file(&case, 0, "scope/gone");
    let moved = case.local.with_file_name("moved");
    fs::rename(&case.local, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &case.local).unwrap();
    let before = snapshots(&case);
    for args in [&["scope"][..], &["--reconcile", "scope"]] {
        assert_refused(case.sync_with_args(args), "sync root changed");
    }
    assert_eq!(snapshots(&case), before);

    succeeds(
        case.sync_with_args(&["--allow-root-change", "scope"]),
        &[DISAGREE, RECONCILED],
    );
    let root = moved.canonicalize().unwrap();
    assert_eq!(paired_headers(&case)[0].canonical_root, Some(root));
}
