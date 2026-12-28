//! Syncs that die at different points, and what the next one makes of that.

use super::*;

const NOTHING_CHANGED: &str = "Cleaned up interrupted previous sync (no files were changed).";
const BOTH_MATCH: &str = "Recovered from interrupted sync; both sides match.";
const LEFT: (&str, &[u8]) = ("left/l = update local", b"l");
const RIGHT: (&str, &[u8]) = ("left/l = update local", b"r");
const CONFIRM: (&str, &[u8]) = ("Do you want to continue?", b"y");

fn command(case: &SyncCase, args: &[&str]) -> Command {
    let mut command = Command::new(duet_bin());
    command
        .arg("--profile-file")
        .arg(&case.profile)
        .args(args)
        .env("NO_COLOR", "1")
        .env("HOME", &case.home);
    command
}

/// Let the process of one side die right after its nth change. The other side then
/// finishes the same phase.
fn crash_after_change(case: &SyncCase, side: &str, changes: usize) {
    let output = command(case, &["-b"])
        .env("DUET_TEST_CRASH_AFTER_CHANGES", format!("{side}:{changes}"))
        .output()
        .unwrap();
    let text = combined_output(&output);
    if side == "remote" {
        assert_refused(
            output,
            "Sync was interrupted while applying changes. Run `duet --profile-file",
        );
    } else {
        assert_eq!(output.status.code(), Some(99), "{}", text);
    }
    wait_for_exit(case);
}

/// The server notices the death of its client on its own time.
fn wait_for_exit(case: &SyncCase) {
    for state in states(case) {
        let lock = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .open(beside(&state, "", ".duet-lock"))
            .unwrap();
        let result =
            unsafe { libc::flock(std::os::unix::io::AsRawFd::as_raw_fd(&lock), libc::LOCK_EX) };
        assert_eq!(result, 0);
    }
}

/// Kill the client once every journal is in `phase`.
fn kill_in_phase(case: &SyncCase, pause: &str, phase: &str) {
    let mut child = command(case, &["-b"])
        .env(pause, "30000")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(20);
    let applied = |journal: &PathBuf| {
        fs::read_to_string(journal).map_or(false, |contents| {
            contents
                .lines()
                .any(|line| line.contains(" applied ") && line.ends_with(phase))
        })
    };
    while !journals(case).iter().all(applied) {
        assert!(Instant::now() < deadline && child.try_wait().unwrap().is_none());
        std::thread::sleep(Duration::from_millis(5));
    }
    child.kill().unwrap();
    child.wait().unwrap();
    wait_for_exit(case);
}

fn kill_before_commit(case: &SyncCase) {
    kill_in_phase(case, "DUET_TEST_PAUSE_AFTER_STAGED_PREPARE_MS", "prepared");
}

fn beside(state: &Path, prefix: &str, suffix: &str) -> PathBuf {
    let name = state.file_name().unwrap().to_str().unwrap();
    let dot = if prefix.is_empty() { "." } else { "" };
    state.with_file_name(format!("{dot}{prefix}{name}{suffix}"))
}

fn journals(case: &SyncCase) -> [PathBuf; 2] {
    states(case).map(|state| beside(&state, "", ".duet-apply"))
}

/// Move a journal to where it is while it is being removed.
fn quarantine(state: &Path) {
    let quarantined = beside(state, ".duet-q-", "-0123456789abcdef");
    fs::rename(beside(state, "", ".duet-apply"), quarantined).unwrap();
}

/// Everything of Duet's own in either root, and the journals.
fn leftovers(case: &SyncCase) -> Vec<PathBuf> {
    let [local, remote] = states(case);
    [
        case.local.as_path(),
        &case.remote,
        local.parent().unwrap(),
        remote.parent().unwrap(),
    ]
    .iter()
    .flat_map(|directory| fs::read_dir(directory).unwrap())
    .map(|entry| entry.unwrap().path())
    .filter(|path| {
        let name = path.file_name().unwrap().to_str().unwrap();
        name.starts_with(".duet-") || name.ends_with(".duet-apply")
    })
    .collect()
}

fn assert_recovers(case: &SyncCase, notice: &str) {
    let output = case.sync();
    let text = combined_output(&output);
    assert_success(output);
    assert!(text.contains(notice), "{}", text);
    assert_eq!(leftovers(case), Vec::<PathBuf>::new());
    for header in paired_headers(case) {
        assert!(!header.reconcile_required);
        assert_eq!(header.pending_checkpoint, None);
    }
}

/// A synchronized pair, where each side then gets a new version of a file and a new file.
fn changed_case() -> SyncCase {
    let case = SyncCase::new_with_rules("+.\n");
    for file in ["from-local", "from-remote", "kept"] {
        write(&case.local.join(file), "initial");
    }
    assert_success(case.sync());
    for (root, side) in [(&case.local, "local"), (&case.remote, "remote")] {
        write(&root.join(format!("from-{side}")), "updated");
        write(&root.join(format!("new-{side}")), "added");
    }
    case
}

#[test]
fn syncs_that_died_before_changing_files_are_cleaned_up() {
    // Which journals are left, and whether the crash happened while removing them.
    for sides in [vec![0], vec![1], vec![0, 1]] {
        for quarantined in [false, true] {
            let case = changed_case();
            let before = [tree(&case.local), tree(&case.remote)];
            kill_before_commit(&case);
            assert_eq!(leftovers(&case).len(), 4);
            for side in 0..2 {
                let state = &states(&case)[side];
                if !sides.contains(&side) {
                    // That side has already cleaned up.
                    fs::remove_file(&journals(&case)[side]).unwrap();
                    let root = [&case.local, &case.remote][side];
                    for path in leftovers(&case) {
                        if path.starts_with(root) {
                            fs::remove_dir_all(path).unwrap();
                        }
                    }
                } else if quarantined {
                    quarantine(state);
                }
            }

            // Looking does not change anything.
            let left = leftovers(&case);
            let output = case.run(&["--dry-run"]);
            let text = combined_output(&output);
            assert_success(output);
            assert!(text.contains("before it changed any files"), "{}", text);
            assert_eq!(leftovers(&case), left);
            for (root, before) in [&case.local, &case.remote].iter().zip(before) {
                let mut now = tree(root);
                now.retain(|path, _| !path.to_str().unwrap().starts_with(".duet-"));
                assert_eq!(now, before);
            }

            assert_recovers(&case, NOTHING_CHANGED);
            assert_eq!(read(&case.remote.join("new-local")), "added");
            assert_eq!(read(&case.local.join("from-remote")), "updated");
            assert_in_sync(&case);
        }
    }
}

#[test]
fn cleaning_up_before_a_commit_allows_a_restricted_sync() {
    let case = changed_case();
    kill_before_commit(&case);
    let output = case.sync_with_args(&["new-local"]);
    let text = combined_output(&output);
    assert_success(output);
    assert!(text.contains(NOTHING_CHANGED), "{}", text);
    assert_eq!(read(&case.remote.join("new-local")), "added");
    assert_eq!(read(&case.remote.join("from-local")), "initial");
}

#[test]
fn finished_changes_converge_without_questions() {
    // Both sides have applied everything, but at most one of them saved its snapshot.
    for saved in [None, Some(0), Some(1)] {
        for quarantined in [false, true] {
            let case = changed_case();
            kill_in_phase(&case, "DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS", "committed");
            if let Some(side) = saved {
                let state = &states(&case)[side];
                let mut header = header(state);
                header.generation += 1;
                rewrite_header(state, &header);
                fs::remove_file(&journals(&case)[side]).unwrap();
            }
            if quarantined {
                for state in states(&case) {
                    if beside(&state, "", ".duet-apply").exists() {
                        quarantine(&state);
                    }
                }
            }

            let output = case.sync_with_args(&["kept"]);
            assert_refused(output, "compared in full. Run `duet --profile-file");
            assert_ne!(leftovers(&case), Vec::<PathBuf>::new());
            let output = case.sync_with_args(&["--exclude", "kept"]);
            assert_refused(output, "compared in full. Run `duet --profile-file");

            assert_recovers(&case, BOTH_MATCH);
            // One more than the last generation of either side.
            let expected = if saved.is_some() { 3 } else { 2 };
            assert_eq!(paired_headers(&case)[0].generation, expected);
            assert_in_sync(&case);
        }
    }
}

#[test]
fn comparing_both_sides_does_not_rely_on_recorded_contents() {
    for side in [0, 1] {
        let case = SyncCase::new_with_rules("+.\n");
        write(&case.local.join("file"), "contents");
        assert_success(case.sync());
        // From now on, scans take the contents from the snapshot.
        let_files_settle();
        assert_success(case.sync());

        let state = &states(&case)[side];
        let mut header = header(state);
        header.reconcile_required = true;
        rewrite_header(state, &header);
        let digest = blake2_rfc::blake2b::blake2b(32, &[], b"contents");
        let mut bytes = fs::read(state).unwrap();
        let position = bytes
            .windows(32)
            .position(|window| window == digest.as_bytes())
            .unwrap();
        bytes[position] ^= 1;
        fs::write(state, bytes).unwrap();

        assert_recovers(&case, BOTH_MATCH);
        assert_in_sync(&case);
    }
}

/// Replace the header of a snapshot and keep its entries.
fn rewrite_header(state: &Path, header: &HeaderFixture) {
    let bytes = fs::read(state).unwrap();
    let config = bincode::config::legacy();
    let (_, length): (HeaderFixture, usize) =
        bincode::serde::decode_from_slice(&bytes[9..], config).unwrap();
    let mut rewritten = bytes[..9].to_vec();
    rewritten.extend(bincode::serde::encode_to_vec(header, config).unwrap());
    rewritten.extend(&bytes[9 + length..]);
    fs::write(state, rewritten).unwrap();
}

#[test]
fn partly_applied_changes_become_conflicts() {
    for side in ["local", "remote"] {
        let case = SyncCase::new_with_rules("+.\n");
        let (source, crashed) = source_and_destination(&case, side == "remote");
        for file in ["b-edited", "c-removed", "d-kept"] {
            write(&source.join(file), "initial");
        }
        assert_success(case.sync());
        write(&source.join("a-added"), "added");
        write(&source.join("b-edited"), "updated");
        fs::remove_file(source.join("c-removed")).unwrap();
        let before = tree(&source);
        crash_after_change(&case, side, 1);
        assert_eq!(read(&crashed.join("a-added")), "added");
        assert_eq!(read(&crashed.join("b-edited")), "initial");

        // Nothing decides by itself, no matter how often it runs.
        for _ in 0..2 {
            let output = case.sync();
            let text = combined_output(&output);
            assert_refused(output, "2 conflicts found");
            for expected in ["b-edited", "c-removed", "without -b to choose"] {
                assert!(text.contains(expected), "{}", text);
            }
            assert!(!text.contains("a-added"), "{}", text);
            assert_eq!(leftovers(&case), Vec::<PathBuf>::new());
            assert!(states(&case).iter().all(|s| header(s).reconcile_required));
            assert_eq!(tree(&source), before);
            assert_eq!(read(&crashed.join("b-edited")), "initial");
            assert_eq!(read(&crashed.join("c-removed")), "initial");
        }
        assert_refused(
            case.sync_with_args(&["--force"]),
            "every conflict has to be resolved",
        );

        // Take the new version, but keep the file that was going to be removed.
        let answers = if side == "remote" {
            [RIGHT, LEFT, CONFIRM]
        } else {
            [LEFT, RIGHT, CONFIRM]
        };
        let (succeeded, output) = interactive_sync(&case, &[], &answers);
        assert!(succeeded, "{}", output);
        for root in [&case.local, &case.remote] {
            assert_eq!(read(&root.join("b-edited")), "updated");
            assert_eq!(read(&root.join("c-removed")), "initial");
        }
        assert!(!paired_headers(&case)[0].reconcile_required);
        assert_in_sync(&case);
    }
}

#[test]
fn directory_modes_and_staged_files_are_cleaned_up_after_a_crash() {
    for side in ["local", "remote"] {
        let case = SyncCase::new_with_rules("+.\n");
        let (source, crashed) = source_and_destination(&case, side == "remote");
        fs::create_dir(source.join("dir")).unwrap();
        for file in ["dir/a", "dir/b"] {
            write(&source.join(file), "initial");
        }
        chmod(&source.join("dir"), 0o555);
        assert_success(case.sync());
        chmod(&source.join("dir"), 0o755);
        for file in ["dir/a", "dir/b"] {
            write(&source.join(file), "updated");
        }
        chmod(&source.join("dir"), 0o555);
        // The first file is in place, and its directory still writable.
        crash_after_change(&case, side, 1);
        assert_eq!(mode(&crashed.join("dir")), 0o755);
        assert!(leftovers(&case)
            .iter()
            .any(|path| path.starts_with(&crashed)));

        assert_refused(case.sync(), "1 conflicts found");
        assert_eq!(mode(&crashed.join("dir")), 0o555);
        assert_eq!(leftovers(&case), Vec::<PathBuf>::new());

        let choice = if side == "remote" { RIGHT } else { LEFT };
        let (succeeded, output) = interactive_sync(&case, &[], &[choice, CONFIRM]);
        assert!(succeeded, "{}", output);
        assert_eq!(read(&crashed.join("dir/b")), "updated");
        assert_eq!(mode(&crashed.join("dir")), 0o555);
        assert_in_sync(&case);
        for root in [&case.local, &case.remote] {
            chmod(&root.join("dir"), 0o755);
        }
    }
}

/// Once the sync is done with a read-only directory, its mode is up to the user again.
#[test]
fn recovery_does_not_undo_modes_that_users_chose_after_a_crash() {
    for side in ["local", "remote"] {
        for changes in [2, 3] {
            let case = SyncCase::new_with_rules("+.\n");
            let (source, crashed) = source_and_destination(&case, side == "remote");
            fs::create_dir(source.join("dir")).unwrap();
            for file in ["dir/a", "dir/b", "later"] {
                write(&source.join(file), "initial");
            }
            chmod(&source.join("dir"), 0o555);
            assert_success(case.sync());
            for file in ["dir/a", "dir/b", "later"] {
                write(&source.join(file), "updated");
            }
            crash_after_change(&case, side, changes);
            let journal = &journals(&case)[usize::from(side == "remote")];
            let journal = fs::read_to_string(journal).unwrap();
            assert_eq!(journal.matches("\ndir-mode: ").count(), 1, "{}", journal);
            let restored = journal.matches("\ndir-mode-restored: ").count();
            // The directory stays writable for all of its changes, and no longer.
            if changes == 2 {
                assert_eq!((restored, mode(&crashed.join("dir"))), (0, 0o755));
            } else {
                assert_eq!((restored, mode(&crashed.join("dir"))), (1, 0o555));
                chmod(&crashed.join("dir"), 0o755);
            }

            let text = combined_output(&case.sync());

            let expected = if changes == 2 { 0o555 } else { 0o755 };
            assert_eq!(mode(&crashed.join("dir")), expected, "{}", text);
            assert_eq!(leftovers(&case), Vec::<PathBuf>::new());
            for root in [&case.local, &case.remote] {
                chmod(&root.join("dir"), 0o755);
            }
        }
    }
}

#[test]
fn new_directories_get_their_modes_after_a_crash() {
    let case = SyncCase::new_with_rules("+.\n");
    write(&case.local.join("seed"), "initial");
    assert_success(case.sync());
    fs::create_dir(case.local.join("dir")).unwrap();
    write(&case.local.join("dir/a"), "added");
    chmod(&case.local.join("dir"), 0o750);
    crash_after_change(&case, "remote", 1);
    assert_eq!(read(&case.remote.join("dir/a")), "added");
    assert_eq!(mode(&case.remote.join("dir")), 0o700);

    assert_recovers(&case, BOTH_MATCH);
    assert_eq!(mode(&case.remote.join("dir")), 0o750);
    assert_in_sync(&case);
}

fn recover(case: &SyncCase, args: &[&str]) -> String {
    let output = Command::new(duet_bin())
        .arg("recover")
        .args(args)
        .env("NO_COLOR", "1")
        .env("HOME", &case.home)
        .output()
        .unwrap();
    let text = combined_output(&output);
    assert_success(output);
    text
}

/// Clearing the journals by hand must not make the next sync trust the snapshots, or it
/// would bring back a file that was removed since, or remove one that was changed.
#[test]
fn cleared_journals_do_not_bring_back_deleted_files() {
    let case = SyncCase::new_with_rules("+.\n");
    write(&case.local.join("kept"), "initial");
    assert_success(case.sync());
    write(&case.local.join("added"), "added");
    crash_after_change(&case, "remote", 1);
    assert!(case.remote.join("added").exists());

    for state in states(&case) {
        let state = state.to_str().unwrap();
        let text = recover(&case, &[state]);
        assert!(text.contains("A sync was interrupted"), "{}", text);
        assert!(text.contains("Next: run `duet <profile>`"), "{}", text);
        let text = recover(&case, &["--clear", "--yes", state]);
        assert!(text.contains("compares both sides in full"), "{}", text);
        assert!(header(Path::new(state)).reconcile_required);
        let text = recover(&case, &[state]);
        assert!(text.contains("Nothing is left to clean up"), "{}", text);
    }
    assert_eq!(leftovers(&case), Vec::<PathBuf>::new());

    // The old snapshots do not know this file, so they would take it for a new one.
    fs::remove_file(case.local.join("added")).unwrap();
    assert_refused(case.sync(), "1 conflicts found");
    assert!(!case.local.join("added").exists());
    assert!(case.remote.join("added").exists());

    let (succeeded, output) = interactive_sync(&case, &[], &[RIGHT, CONFIRM]);
    assert!(succeeded, "{}", output);
    assert!(!case.remote.join("added").exists());
    assert_in_sync(&case);
}

/// The same after two crashes, where the second one hits the recovery.
#[test]
fn recovering_twice_does_not_bring_back_deleted_files() {
    let case = SyncCase::new_with_rules("+.\n");
    for file in ["edited", "kept"] {
        write(&case.local.join(file), "initial");
    }
    assert_success(case.sync());
    write(&case.local.join("added"), "added");
    write(&case.local.join("edited"), "updated");
    crash_after_change(&case, "remote", 1);
    // The recovery cleans up, but nobody answers its question.
    assert_refused(case.sync(), "1 conflicts found");

    fs::remove_file(case.local.join("added")).unwrap();
    assert_refused(case.sync(), "2 conflicts found");
    assert!(!case.local.join("added").exists());
}

/// After the first wave, both snapshots record what the user has decided so far, so the
/// next sync applies the other decisions instead of asking again.
#[test]
fn decisions_survive_an_interruption_between_waves() {
    let case = SyncCase::new_with_rules("+.\n");
    let files = ["a", "b", "c", "d"];
    for file in files {
        write(&case.local.join(file), "initial");
    }
    assert_success(case.sync());
    let new = |file: &str| file.repeat(3 * 1024);
    for file in files {
        write(&case.local.join(file), &new(file));
    }
    fs::remove_file(states(&case)[1].clone()).unwrap();

    // Update `a` and `c` on the right, and `b` and `d` on the left.
    let mut sync = command(&case, &["--staging-limit", "4KiB"]);
    sync.env("DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS", "30000");
    let (status, output) = run_on_terminal(sync, &[RIGHT, LEFT, RIGHT, LEFT, CONFIRM], || {
        fs::read_to_string(case.remote.join("a")).map_or(false, |contents| contents == new("a"))
    });
    assert_eq!(status.code(), Some(6), "{}", output);
    assert!(
        output.contains("applied so far is complete and saved"),
        "{}",
        output
    );
    assert_eq!(read(&case.remote.join("d")), "initial");
    assert_eq!(read(&case.local.join("d")), new("d"));
    assert!(!paired_headers(&case)[0].reconcile_required);

    let output = case.sync();
    let text = combined_output(&output);
    assert_success(output);
    assert!(!text.contains("interrupted"), "{}", text);
    for root in [&case.local, &case.remote] {
        for (file, contents) in [
            ("a", new("a")),
            ("b", "initial".to_string()),
            ("c", new("c")),
            ("d", "initial".to_string()),
        ] {
            assert_eq!(read(&root.join(file)), contents, "{}", file);
        }
    }
    assert_in_sync(&case);
}

/// The same for files that only one side has, unless the other side changed since.
#[test]
fn pending_additions_and_deletions_survive_an_interruption_between_waves() {
    let case = SyncCase::new_with_rules("+.\n");
    write(&case.local.join("a"), "initial");
    assert_success(case.sync());
    let new = |file: &str| file.repeat(3 * 1024);
    let one_sided = ["m-add", "n-delete", "o-add-edited", "p-delete-edited"];
    write(&case.local.join("a"), &new("a"));
    for file in one_sided {
        write(&case.local.join(file), &new("x"));
    }
    fs::remove_file(states(&case)[1].clone()).unwrap();

    let mut sync = command(&case, &["--staging-limit", "4KiB"]);
    sync.env("DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS", "30000");
    let answers = [RIGHT, RIGHT, LEFT, RIGHT, LEFT, CONFIRM];
    let (status, output) = run_on_terminal(sync, &answers, || {
        fs::read_to_string(case.remote.join("a")).map_or(false, |contents| contents == new("a"))
    });
    assert_eq!(status.code(), Some(6), "{}", output);
    for file in one_sided {
        assert!(case.local.join(file).exists(), "{}: {}", file, output);
        assert!(!case.remote.join(file).exists(), "{}: {}", file, output);
    }
    assert!(!paired_headers(&case)[0].reconcile_required);

    // Whatever was going to be replaced or deleted is no longer what it was.
    write(&case.remote.join("o-add-edited"), "edited");
    write(&case.local.join("p-delete-edited"), "edited");
    assert_refused(case.sync(), "2 conflicts found");
    assert_eq!(read(&case.remote.join("o-add-edited")), "edited");
    assert_eq!(read(&case.local.join("p-delete-edited")), "edited");

    let (succeeded, output) = interactive_sync(&case, &[], &[LEFT, RIGHT, CONFIRM]);
    assert!(succeeded, "{}", output);
    for root in [&case.local, &case.remote] {
        assert_eq!(read(&root.join("m-add")), new("x"));
        assert!(!root.join("n-delete").exists());
        assert_eq!(read(&root.join("o-add-edited")), "edited");
        assert_eq!(read(&root.join("p-delete-edited")), "edited");
    }
    assert_in_sync(&case);
}

/// The parent of such a path is empty.
#[test]
fn state_files_can_be_given_by_their_bare_name() {
    let case = changed_case();
    crash_after_change(&case, "local", 1);
    let state = &states(&case)[0];
    let run = |args: &[&str]| {
        let output = Command::new(duet_bin())
            .args(args)
            .current_dir(state.parent().unwrap())
            .env("NO_COLOR", "1")
            .env("HOME", &case.home)
            .output()
            .unwrap();
        let text = combined_output(&output);
        assert_success(output);
        text
    };
    let name = state.file_name().unwrap().to_str().unwrap();

    let text = run(&["recover", name]);
    assert!(text.contains("A sync was interrupted"), "{}", text);
    let text = run(&["recover", "--clear", "--yes", name]);
    assert!(text.contains("compares both sides in full"), "{}", text);
    assert!(!beside(state, "", ".duet-apply").exists());
    assert!(header(state).reconcile_required);

    // Also if there was no snapshot to mark yet.
    fs::write(beside(state, "", ".duet-apply"), "damaged").unwrap();
    fs::remove_file(state).unwrap();
    run(&["recover", "--clear", "--yes", name]);
    assert!(header(state).reconcile_required);
}

#[test]
fn ignored_entries_with_any_name_can_be_pruned() {
    let case = SyncCase::new_with_rules("+.\n\n[prune]\ncache*\n");
    fs::create_dir(case.local.join("gone")).unwrap();
    write(&case.local.join("gone/file"), "synced");
    assert_success(case.sync());
    let gone = case.remote.join("gone");
    // Any addition to this name would make it too long.
    let long = format!("cache{}", "x".repeat(250));
    for name in [
        "cache\ndone: add-file \"x\"",
        "cache\r\n",
        "cache\t ",
        &long,
    ] {
        fs::create_dir_all(gone.join(name).join("nested")).unwrap();
        write(&gone.join(name).join("nested/file"), "ignored");
    }
    write(&gone.join("cache\nfile"), "ignored");
    fs::remove_dir_all(case.local.join("gone")).unwrap();

    let output = command(&case, &["-b", "--allow-bulk-delete"])
        .env("DUET_TEST_CRASH_AFTER_CHANGES", "remote:2")
        .output()
        .unwrap();
    wait_for_exit(&case);

    assert!(!gone.exists(), "{}", combined_output(&output));
    let [_, journal] = journals(&case);
    let pruned: Vec<_> = fs::read_to_string(journal)
        .unwrap()
        .lines()
        .filter(|line| line.starts_with("prune: "))
        .map(str::to_string)
        .collect();
    assert_eq!(pruned.len(), 4);
    for line in pruned {
        assert!(line.contains("\"gone/.duet-prune-"), "{}", line);
        assert!(line.len() < 100, "{}", line);
    }
    assert_recovers(&case, BOTH_MATCH);
}
