#![cfg(unix)]

use std::fs;
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use tempfile::TempDir;

struct SyncCase {
    _temp: TempDir,
    local: PathBuf,
    remote: PathBuf,
    profile: PathBuf,
}

impl SyncCase {
    fn new(locations: &[&str]) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("local");
        let remote = temp.path().join("remote");
        let profile = temp.path().join("profile.prf");

        fs::create_dir(&local).unwrap();
        fs::create_dir(&remote).unwrap();

        let mut profile_contents = format!(
            "{}\n{} {}\n",
            local.display(),
            duet_bin().display(),
            remote.display()
        );
        for location in locations {
            profile_contents.push_str(location);
            profile_contents.push('\n');
        }
        fs::write(&profile, profile_contents).unwrap();

        Self {
            _temp: temp,
            local,
            remote,
            profile,
        }
    }

    fn sync(&self) -> Output {
        self.sync_with_args(&[])
    }

    fn sync_with_args(&self, args: &[&str]) -> Output {
        Command::new(duet_bin())
            .arg("--profile-file")
            .arg(&self.profile)
            .args(args)
            .arg("-b")
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    /// Pause long enough for the test to interrupt the child.
    fn sync_child_with_pause(&self, variable: &str) -> Child {
        self.sync_child_with_pause_and_args(variable, &[])
    }

    fn sync_child_with_pause_and_args(&self, variable: &str, args: &[&str]) -> Child {
        self.sync_child_paused_for(variable, 30_000, args)
    }

    fn sync_child_paused_for(&self, variable: &str, pause_ms: u32, args: &[&str]) -> Child {
        Command::new(duet_bin())
            .arg("--profile-file")
            .arg(&self.profile)
            .args(args)
            .arg("-b")
            .env("NO_COLOR", "1")
            .env(variable, pause_ms.to_string())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    fn local_state(&self) -> PathBuf {
        self.profile.with_extension("snp")
    }

    fn remote_state_dir(&self) -> PathBuf {
        self.profile.with_extension("remotes")
    }
}

fn duet_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_duet"))
}

fn assert_success(output: Output) {
    assert!(
        output.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn assert_failure(output: &Output) {
    assert!(
        !output.status.success(),
        "expected failure\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn write(path: &Path, contents: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, contents).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

fn apply_marker_for(state_path: &Path) -> PathBuf {
    let file_name = state_path.file_name().unwrap().to_string_lossy();
    state_path.with_file_name(format!(".{}.duet-apply", file_name))
}

fn remote_state_file(case: &SyncCase) -> PathBuf {
    // Lock files and recovery markers sit next to the state file.
    fs::read_dir(case.remote_state_dir())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| !path.file_name().unwrap().to_string_lossy().starts_with('.'))
        .expect("remote state file")
}

fn wait_for_marker_phase_while_child_runs(path: &Path, phase: &str, child: &mut Child) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if fs::read_to_string(path)
            .map(|contents| {
                contents.lines().any(|line| {
                    let fields: Vec<_> = line.split(' ').collect();
                    matches!(fields[..], ["phase-slot:", _, "applied", _, name] if name == phase)
                })
            })
            .unwrap_or(false)
        {
            return;
        }
        if let Some(status) = child.try_wait().unwrap() {
            panic!(
                "child exited with {} before {} reached phase {}",
                status,
                path.display(),
                phase
            );
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!(
        "timed out waiting for {} to reach phase {}",
        path.display(),
        phase
    );
}

fn send_sigint(child: &Child) {
    let result = unsafe { libc::kill(child.id() as libc::pid_t, libc::SIGINT) };
    assert_eq!(
        result,
        0,
        "failed to send SIGINT: {}",
        io::Error::last_os_error()
    );
}

fn assert_no_staging_directory(path: &Path) {
    let staged = fs::read_dir(path)
        .unwrap()
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".duet-stage-")
        });
    assert!(
        !staged,
        "unexpected staging directory under {}",
        path.display()
    );
}

struct PermissionGuard {
    path: PathBuf,
    mode: u32,
}

impl PermissionGuard {
    fn set(path: &Path, mode: u32) -> Self {
        let original = fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777;
        chmod(path, mode);
        Self {
            path: path.to_path_buf(),
            mode: original,
        }
    }
}

impl Drop for PermissionGuard {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(self.mode));
    }
}

fn deny_read_dir(path: &Path) -> PermissionGuard {
    let guard = PermissionGuard::set(path, 0o000);
    assert_permission_denied(fs::read_dir(path).map(|_| ()), path, "read directory");
    guard
}

fn deny_read_file(path: &Path) -> PermissionGuard {
    let guard = PermissionGuard::set(path, 0o000);
    assert_permission_denied(fs::read(path).map(|_| ()), path, "read file");
    guard
}

fn deny_write_dir(path: &Path) -> PermissionGuard {
    let guard = PermissionGuard::set(path, 0o555);
    let probe = path.join(".duet-permission-probe");
    assert_permission_denied(fs::write(&probe, b"probe"), path, "write directory");
    let _ = fs::remove_file(probe);
    guard
}

fn assert_permission_denied(result: io::Result<()>, path: &Path, operation: &str) {
    match result {
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied => {}
        Err(error) => panic!(
            "permission safety check for {} on {} returned {:?}, not PermissionDenied",
            operation,
            path.display(),
            error.kind()
        ),
        Ok(()) => panic!(
            "permission safety check for {} on {} unexpectedly succeeded",
            operation,
            path.display()
        ),
    }
}

#[test]
fn local_added_file_modes_propagate_to_remote() {
    let files = [
        ("private.txt", 0o600),
        ("readonly.txt", 0o400),
        ("normal.txt", 0o644),
    ];
    let case = SyncCase::new(&["+private.txt", "+readonly.txt", "+normal.txt"]);
    for (name, requested_mode) in files {
        let local_file = case.local.join(name);
        write(&local_file, name);
        chmod(&local_file, requested_mode);
    }

    assert_success(case.sync());

    for (name, requested_mode) in files {
        let remote_file = case.remote.join(name);
        assert_eq!(read(&remote_file), name);
        assert_eq!(mode(&remote_file), requested_mode);
    }
}

#[test]
fn metadata_only_chmod_propagates_to_remote() {
    let case = SyncCase::new(&["+a.txt"]);
    let local_file = case.local.join("a.txt");
    let remote_file = case.remote.join("a.txt");
    write(&local_file, "same contents");
    chmod(&local_file, 0o644);
    assert_success(case.sync());

    chmod(&local_file, 0o600);
    assert_success(case.sync());

    assert_eq!(read(&remote_file), "same contents");
    assert_eq!(mode(&remote_file), 0o600);
}

#[test]
fn local_added_directory_mode_propagates_to_remote() {
    let case = SyncCase::new(&["+dir", "+dir/a.txt"]);
    let local_dir = case.local.join("dir");
    let remote_dir = case.remote.join("dir");
    fs::create_dir(&local_dir).unwrap();
    write(&local_dir.join("a.txt"), "nested");
    chmod(&local_dir, 0o750);

    assert_success(case.sync());

    assert_eq!(read(&remote_dir.join("a.txt")), "nested");
    assert_eq!(mode(&remote_dir), 0o750);
}

#[test]
fn unreadable_local_subdir_does_not_look_like_deletion() {
    let case = SyncCase::new(&["+dir", "+dir/a.txt"]);
    let local_dir = case.local.join("dir");
    let remote_file = case.remote.join("dir/a.txt");
    fs::create_dir(&local_dir).unwrap();
    write(&local_dir.join("a.txt"), "tracked");
    assert_success(case.sync());

    let _guard = deny_read_dir(&local_dir);
    let output = case.sync();

    assert_failure(&output);
    assert_eq!(read(&remote_file), "tracked");
}

#[test]
fn unreadable_remote_subdir_does_not_look_like_deletion() {
    let case = SyncCase::new(&["+dir", "+dir/a.txt"]);
    let local_file = case.local.join("dir/a.txt");
    let remote_dir = case.remote.join("dir");
    fs::create_dir(case.local.join("dir")).unwrap();
    write(&local_file, "tracked");
    assert_success(case.sync());

    let _guard = deny_read_dir(&remote_dir);
    let output = case.sync();

    assert_failure(&output);
    assert_eq!(read(&local_file), "tracked");
}

#[test]
fn unreadable_changed_local_file_fails_before_remote_apply() {
    let case = SyncCase::new(&["+a.txt"]);
    let local_file = case.local.join("a.txt");
    let remote_file = case.remote.join("a.txt");
    write(&local_file, "secret");

    let _guard = deny_read_file(&local_file);
    let output = case.sync();

    assert_failure(&output);
    assert!(!remote_file.exists());
}

#[test]
fn unreadable_changed_remote_file_reports_remote_permission_error() {
    let case = SyncCase::new(&["+a.txt"]);
    let local_file = case.local.join("a.txt");
    let remote_file = case.remote.join("a.txt");
    write(&remote_file, "secret");

    let _guard = deny_read_file(&remote_file);
    let output = case.sync();

    assert_failure(&output);
    assert!(!local_file.exists());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("a.txt") && stderr.to_lowercase().contains("permission"),
        "expected path-aware permission error\nstderr:\n{}",
        stderr
    );
}

#[test]
fn unwritable_destination_parent_does_not_partially_apply() {
    let case = SyncCase::new(&["+a.txt", "+blocked", "+blocked/b.txt"]);
    let local_blocked = case.local.join("blocked");
    fs::create_dir(&local_blocked).unwrap();
    assert_success(case.sync());

    write(&case.remote.join("a.txt"), "should not be copied");
    write(&case.remote.join("blocked/b.txt"), "blocked");

    let _guard = deny_write_dir(&local_blocked);
    let output = case.sync();

    assert_failure(&output);
    assert!(!case.local.join("a.txt").exists());
    assert!(!case.local.join("blocked/b.txt").exists());
}

#[test]
fn concurrent_apply_does_not_mutate_remote_when_local_apply_fails() {
    let case = SyncCase::new(&["+upload.txt", "+blocked", "+blocked/download.txt"]);
    let local_blocked = case.local.join("blocked");
    fs::create_dir(&local_blocked).unwrap();
    assert_success(case.sync());

    write(&case.local.join("upload.txt"), "upload");
    write(&case.remote.join("blocked/download.txt"), "download");

    let _guard = deny_write_dir(&local_blocked);
    let output = case.sync();

    assert_failure(&output);
    assert!(!case.remote.join("upload.txt").exists());
    assert!(!case.local.join("blocked/download.txt").exists());
}

#[test]
fn readonly_synced_directory_does_not_block_future_child_sync() {
    let case = SyncCase::new(&["+dir", "+dir/a.txt"]);
    let local_dir = case.local.join("dir");
    let remote_dir = case.remote.join("dir");
    fs::create_dir(&local_dir).unwrap();
    write(&local_dir.join("a.txt"), "initial");
    chmod(&local_dir, 0o555);
    assert_success(case.sync());

    chmod(&local_dir, 0o755);
    write(&local_dir.join("a.txt"), "updated contents");
    chmod(&local_dir, 0o555);
    assert_eq!(mode(&remote_dir), 0o555);
    let output = case.sync();

    assert_success(output);
    assert_eq!(read(&remote_dir.join("a.txt")), "updated contents");
    assert_eq!(mode(&remote_dir), 0o555);
}

#[test]
fn unreadable_local_state_file_fails_without_remote_mutation() {
    let case = SyncCase::new(&["+a.txt"]);
    let local_file = case.local.join("a.txt");
    let remote_file = case.remote.join("a.txt");
    write(&local_file, "initial");
    assert_success(case.sync());

    let _guard = deny_read_file(&case.local_state());
    write(&local_file, "updated contents");
    let output = case.sync();

    assert_failure(&output);
    assert_eq!(read(&remote_file), "initial");
}

#[test]
fn unusable_recovery_journals_stop_the_next_sync() {
    let case = SyncCase::new(&["+a.txt"]);
    let local_file = case.local.join("a.txt");
    let remote_file = case.remote.join("a.txt");
    write(&local_file, "initial");
    assert_success(case.sync());
    write(&local_file, "updated");
    let states = [case.local_state(), remote_state_file(&case)];
    let snapshots = states.clone().map(|state| fs::read(state).unwrap());

    for state in &states {
        let marker = apply_marker_for(state);
        for (contents, mode, problem) in [
            (
                "duet-apply-attempt-v1\nside: local\n",
                0o600,
                "another version of Duet wrote it",
            ),
            ("something else\n", 0o600, "it is damaged"),
            ("something else\n", 0o644, "its mode is not 0600"),
        ] {
            write(&marker, contents);
            chmod(&marker, mode);

            let output = case.sync();

            assert_failure(&output);
            let stderr = String::from_utf8_lossy(&output.stderr);
            for expected in [problem, marker.to_str().unwrap(), "duet recover"] {
                assert!(stderr.contains(expected), "{}", stderr);
            }
            assert_eq!(read(&marker), contents);
            assert_eq!(read(&remote_file), "initial");
        }
        fs::remove_file(&marker).unwrap();
    }
    assert_eq!(states.map(|state| fs::read(state).unwrap()), snapshots);
    assert_success(case.sync());
    assert_eq!(read(&remote_file), "updated");
}

#[test]
fn staged_validation_catches_remote_permission_race_before_commit() {
    let case = SyncCase::new(&["+link"]);
    let local_link = case.local.join("link");
    let remote_link = case.remote.join("link");
    write(&local_link, "initial");
    // Setting another mode below only races with the sync if this was not it already.
    chmod(&local_link, 0o644);
    assert_success(case.sync());

    fs::remove_file(&local_link).unwrap();
    std::os::unix::fs::symlink("target.txt", &local_link).unwrap();
    let remote_state = remote_state_file(&case);
    let marker = apply_marker_for(&remote_state);
    // The child is not interrupted here, so it resumes when the pause expires.
    let mut child =
        case.sync_child_paused_for("DUET_TEST_PAUSE_AFTER_STAGED_PREPARE_MS", 2_000, &[]);
    wait_for_marker_phase_while_child_runs(&marker, "prepared", &mut child);
    let guard = PermissionGuard::set(&remote_link, 0o600);
    // The abort still has to remove the staging directory from a read-only root.
    let root_guard = PermissionGuard::set(&case.remote, 0o555);

    let output = child.wait_with_output().unwrap();
    drop((guard, root_guard));

    assert_failure(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Sync stopped before modifying any files."),
        "{}",
        stderr
    );
    assert!(
        !marker.exists(),
        "unexpected recovery marker at {}",
        marker.display()
    );
    assert_eq!(read(&remote_link), "initial");
    assert_success(case.sync());
    assert_eq!(
        fs::read_link(&remote_link).unwrap(),
        PathBuf::from("target.txt")
    );
}

#[test]
fn sigint_after_staged_prepare_aborts_without_mutating_targets() {
    let case = SyncCase::new(&["+file.txt"]);
    let local_file = case.local.join("file.txt");
    let remote_file = case.remote.join("file.txt");
    write(&local_file, "initial");
    assert_success(case.sync());

    let local_state = case.local_state();
    let remote_state = remote_state_file(&case);
    let local_marker = apply_marker_for(&local_state);
    let remote_marker = apply_marker_for(&remote_state);
    let local_snapshot = fs::read(&local_state).unwrap();
    let remote_snapshot = fs::read(&remote_state).unwrap();
    write(&local_file, "updated");

    let mut child = case.sync_child_with_pause("DUET_TEST_PAUSE_AFTER_STAGED_PREPARE_MS");
    wait_for_marker_phase_while_child_runs(&remote_marker, "prepared", &mut child);
    send_sigint(&child);
    let output = child.wait_with_output().unwrap();

    assert_eq!(
        output.status.code(),
        Some(6),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Sync stopped before modifying any files."),
        "{}",
        stdout
    );
    assert_eq!(read(&remote_file), "initial");
    assert_eq!(fs::read(&local_state).unwrap(), local_snapshot);
    assert_eq!(fs::read(&remote_state).unwrap(), remote_snapshot);
    assert!(!local_marker.exists());
    assert!(!remote_marker.exists());
    assert_no_staging_directory(&case.local);
    assert_no_staging_directory(&case.remote);
}

/// Both sides have to receive a file, and both roots are read-only.
fn readonly_roots_case() -> (SyncCase, [PathBuf; 2]) {
    let case = SyncCase::new(&["+."]);
    write(&case.local.join("seed.txt"), "seed");
    assert_success(case.sync());
    write(&case.local.join("from-local.txt"), "local");
    write(&case.remote.join("from-remote.txt"), "remote");
    let markers = [
        apply_marker_for(&case.local_state()),
        apply_marker_for(&remote_state_file(&case)),
    ];
    (case, markers)
}

#[test]
fn sigint_after_staged_prepare_cleans_up_readonly_roots() {
    // Interrupt while only the local side is prepared, and once both are.
    for side in [0, 1] {
        let (case, markers) = readonly_roots_case();
        let guards = [&case.local, &case.remote].map(|root| PermissionGuard::set(root, 0o555));

        let mut child = case.sync_child_with_pause("DUET_TEST_PAUSE_AFTER_STAGED_PREPARE_MS");
        wait_for_marker_phase_while_child_runs(&markers[side], "prepared", &mut child);
        send_sigint(&child);
        let output = child.wait_with_output().unwrap();

        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(6), "stderr:\n{}", stderr);
        assert!(!stderr.contains("abort"), "stderr:\n{}", stderr);
        for (root, marker) in [&case.local, &case.remote].iter().zip(&markers) {
            assert!(!marker.exists());
            assert_no_staging_directory(root);
            assert_eq!(mode(root), 0o555);
        }
        assert_success(case.sync());
        assert_eq!(read(&case.remote.join("from-local.txt")), "local");
        assert_eq!(read(&case.local.join("from-remote.txt")), "remote");
        assert_eq!(mode(&case.local), 0o555);
        drop(guards);
    }
}

#[test]
fn failed_cleanup_after_an_interrupt_is_reported_once() {
    let (case, markers) = readonly_roots_case();
    let mut child = case.sync_child_with_pause("DUET_TEST_PAUSE_AFTER_STAGED_PREPARE_MS");
    wait_for_marker_phase_while_child_runs(&markers[0], "prepared", &mut child);
    let stage = fs::read_dir(&case.local)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with(".duet-stage-")
        })
        .unwrap();
    write(&stage.join("unexpected"), "not recorded by the attempt");
    send_sigint(&child);
    let output = child.wait_with_output().unwrap();

    assert_failure(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stderr.matches("local abort:").count(), 1, "{}", stderr);
    assert!(!stderr.contains("remote abort:"), "{}", stderr);
    assert!(markers[0].exists());
    assert!(!markers[1].exists());
}

#[test]
fn sigint_after_staged_commit_finishes_state_and_exits_successfully() {
    let case = SyncCase::new(&["+file.txt"]);
    let local_file = case.local.join("file.txt");
    let remote_file = case.remote.join("file.txt");
    write(&local_file, "initial");
    assert_success(case.sync());

    let local_marker = apply_marker_for(&case.local_state());
    let remote_marker = apply_marker_for(&remote_state_file(&case));
    write(&local_file, "updated");

    let mut child = case.sync_child_with_pause("DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS");
    wait_for_marker_phase_while_child_runs(&remote_marker, "committed", &mut child);
    send_sigint(&child);
    let output = child.wait_with_output().unwrap();

    assert_success(output);
    assert_eq!(read(&remote_file), "updated");
    assert!(!local_marker.exists());
    assert!(!remote_marker.exists());
    assert_no_staging_directory(&case.local);
    assert_no_staging_directory(&case.remote);
}

/// Replace one root after both sides have committed, but before they save snapshots.
fn replace_root_after_commit(symlinked: bool) {
    for replace_remote in [false, true] {
        let case = SyncCase::new(&["+file.txt"]);
        let root = if replace_remote {
            &case.remote
        } else {
            &case.local
        };
        let target = root.with_extension("target");
        if symlinked {
            fs::rename(root, &target).unwrap();
            std::os::unix::fs::symlink(&target, root).unwrap();
        }
        write(&case.local.join("file.txt"), "initial");
        assert_success(case.sync());
        let states = [case.local_state(), remote_state_file(&case)];
        let markers = [apply_marker_for(&states[0]), apply_marker_for(&states[1])];
        let replaced_state = &states[usize::from(replace_remote)];
        let snapshot = fs::read(replaced_state).unwrap();
        write(&case.local.join("file.txt"), "updated");

        let mut child = case.sync_child_with_pause("DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS");
        for marker in &markers {
            wait_for_marker_phase_while_child_runs(marker, "committed", &mut child);
        }
        fs::rename(root, root.with_extension("moved")).unwrap();
        fs::create_dir(root).unwrap();
        // This ends the pause.
        send_sigint(&child);
        let output = child.wait_with_output().unwrap();

        assert_failure(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        for expected in [
            "was replaced during the sync",
            "Sync was interrupted while applying changes.",
            "duet --profile-file",
        ] {
            assert!(stderr.contains(expected), "{}", stderr);
        }
        assert_eq!(fs::read(replaced_state).unwrap(), snapshot);
        for marker in &markers {
            assert!(marker.exists(), "missing {}", marker.display());
        }
        // The replacement must not be taken for a side that lost its files.
        let output = case.sync();
        assert_failure(&output);
        let stderr = String::from_utf8_lossy(&output.stderr);
        let problem = if symlinked {
            "sync root changed"
        } else {
            "is no longer the directory"
        };
        assert!(stderr.contains(problem), "{}", stderr);
        assert_eq!(fs::read_dir(root).unwrap().count(), 0);

        // Once it is back, nothing is left to do.
        fs::remove_dir(root).unwrap();
        fs::rename(root.with_extension("moved"), root).unwrap();
        let output = case.sync();
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_success(output);
        assert!(stdout.contains("both sides match"), "{}", stdout);
        for marker in &markers {
            assert!(!marker.exists(), "left {}", marker.display());
        }
    }
}

#[test]
fn roots_replaced_after_the_commit_are_not_recorded() {
    replace_root_after_commit(false);
}

#[test]
fn symlinked_roots_retargeted_after_the_commit_are_not_recorded() {
    replace_root_after_commit(true);
}

#[test]
fn local_roots_replaced_during_an_unchanged_save_are_not_recorded() {
    let case = SyncCase::new(&["+."]);
    write(&case.local.join("a.txt"), "from local");
    write(&case.remote.join("b.txt"), "from remote");
    assert_success(case.sync());
    // The received files can only be verified once their timestamps are in the past.
    thread::sleep(Duration::from_millis(1100));
    let remote_state = remote_state_file(&case);
    let local_snapshot = fs::read(case.local_state()).unwrap();
    let remote_inode = fs::metadata(&remote_state).unwrap().ino();

    // Each side now saves the verified identity of the file it received.
    let mut child = case.sync_child_with_pause("DUET_TEST_PAUSE_BEFORE_UNCHANGED_SAVE_MS");
    let deadline = Instant::now() + Duration::from_secs(10);
    while fs::metadata(&remote_state).unwrap().ino() == remote_inode {
        assert!(child.try_wait().unwrap().is_none(), "sync ended early");
        assert!(Instant::now() < deadline, "remote snapshot was not saved");
        thread::sleep(Duration::from_millis(10));
    }
    fs::rename(&case.local, case.local.with_extension("moved")).unwrap();
    fs::create_dir(&case.local).unwrap();
    // This ends the pause.
    send_sigint(&child);
    let output = child.wait_with_output().unwrap();

    assert_failure(&output);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("was replaced during the sync"),
        "{}",
        stderr
    );
    assert_eq!(fs::read(case.local_state()).unwrap(), local_snapshot);
}

#[test]
fn profile_names_do_not_control_the_terminal() {
    let mut case = SyncCase::new(&["+file.txt"]);
    let profile = case.profile.with_file_name("bad\x1b[2J\x07name");
    fs::rename(&case.profile, &profile).unwrap();
    case.profile = profile;
    write(&case.local.join("file.txt"), "initial");

    let output = case.sync();
    assert_success(output.clone());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let banner = stdout
        .lines()
        .find(|line| line.starts_with("Using profile: "))
        .unwrap();
    assert!(banner.contains(r"bad\u{1b}[2J\u{7}name"), "{:?}", banner);
    assert!(!banner.contains(char::is_control), "{:?}", banner);
}

#[test]
fn sigint_after_intermediate_wave_checkpoint_stops_before_next_wave() {
    let case = SyncCase::new(&["+."]);
    write(&case.local.join("seed.txt"), "baseline");
    assert_success(case.sync());

    let local_a = "a".repeat(3 * 1024);
    let local_c = "c".repeat(3 * 1024);
    let remote_b = "b".repeat(3 * 1024);
    let remote_d = "d".repeat(3 * 1024);
    write(&case.local.join("a-local.bin"), &local_a);
    write(&case.local.join("c-local.bin"), &local_c);
    write(&case.remote.join("b-remote.bin"), &remote_b);
    write(&case.remote.join("d-remote.bin"), &remote_d);

    let args = ["--staging-limit", "4KiB", "--staging-reserve", "0%"];
    let remote_marker = apply_marker_for(&remote_state_file(&case));
    let mut child =
        case.sync_child_with_pause_and_args("DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS", &args);
    wait_for_marker_phase_while_child_runs(&remote_marker, "committed", &mut child);
    send_sigint(&child);
    let output = child.wait_with_output().unwrap();

    assert_eq!(
        output.status.code(),
        Some(6),
        "stderr:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(read(&case.local.join("a-local.bin")), local_a);
    assert_eq!(read(&case.remote.join("a-local.bin")), local_a);
    assert_eq!(read(&case.local.join("b-remote.bin")), remote_b);
    assert_eq!(read(&case.remote.join("b-remote.bin")), remote_b);
    assert!(!case.remote.join("c-local.bin").exists());
    assert!(!case.local.join("d-remote.bin").exists());
    assert!(!apply_marker_for(&case.local_state()).exists());
    assert!(!remote_marker.exists());
    assert_no_staging_directory(&case.local);
    assert_no_staging_directory(&case.remote);

    assert_success(case.sync_with_args(&args));
    assert_eq!(read(&case.remote.join("c-local.bin")), local_c);
    assert_eq!(read(&case.local.join("d-remote.bin")), remote_d);
}

/// Write the snapshot that Duet 0.8 would have saved for some regular files.
fn write_v1_state(state: &Path, root: &Path, files: &[&str]) {
    #[derive(serde::Serialize)]
    struct Entry {
        path: PathBuf,
        size: u64,
        mtime: i64,
        ino: u64,
        mode: u32,
        target: Option<PathBuf>,
        is_dir: bool,
        checksum: u32,
    }
    let entries = files
        .iter()
        .map(|file| {
            let metadata = fs::metadata(root.join(file)).unwrap();
            Entry {
                path: file.into(),
                size: metadata.size(),
                mtime: metadata.mtime(),
                ino: metadata.ino(),
                mode: metadata.mode(),
                target: None,
                is_dir: false,
                checksum: adler32::adler32(&fs::read(root.join(file)).unwrap()[..]).unwrap(),
            }
        })
        .collect::<Vec<_>>();
    let bytes = bincode::serde::encode_to_vec(&entries, bincode::config::legacy()).unwrap();
    fs::write(state, bytes).unwrap();
}

#[test]
fn interrupted_multi_wave_migration_leaves_the_rest_for_the_next_sync() {
    let case = SyncCase::new(&["+."]);
    let files = ["a-edited", "b-edited", "c-removed", "d-edited", "e-same"];
    for file in files {
        write(&case.local.join(file), "initial");
    }
    assert_success(case.sync());
    let remote_state = remote_state_file(&case);
    write_v1_state(&case.local_state(), &case.local, &files);
    write_v1_state(&remote_state, &case.remote, &files);

    let new = |letter: &str| letter.repeat(3 * 1024);
    write(&case.local.join("a-edited"), &new("a"));
    write(&case.remote.join("b-edited"), &new("b"));
    fs::remove_file(case.local.join("c-removed")).unwrap();
    write(&case.local.join("d-edited"), &new("d"));
    write(&case.remote.join("f-added"), &new("f"));
    write(&case.local.join("g-added"), &new("g"));

    let args = ["--staging-limit", "4KiB", "--staging-reserve", "0%"];
    let remote_marker = apply_marker_for(&remote_state);
    let mut child =
        case.sync_child_with_pause_and_args("DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS", &args);
    wait_for_marker_phase_while_child_runs(&remote_marker, "committed", &mut child);
    send_sigint(&child);
    let output = child.wait_with_output().unwrap();
    assert_eq!(output.status.code(), Some(6), "{:?}", output);

    // Both snapshots have been upgraded, although only the first wave was applied.
    for state in [case.local_state(), remote_state] {
        assert!(fs::read(state).unwrap().starts_with(b"DUETSNP\0\x03"));
    }
    assert_eq!(read(&case.remote.join("a-edited")), new("a"));
    assert_eq!(read(&case.remote.join("d-edited")), "initial");
    assert!(!case.remote.join("g-added").exists());

    assert_success(case.sync_with_args(&args));
    for root in [&case.local, &case.remote] {
        for (file, letter) in [
            ("a-edited", "a"),
            ("b-edited", "b"),
            ("d-edited", "d"),
            ("f-added", "f"),
            ("g-added", "g"),
        ] {
            assert_eq!(read(&root.join(file)), new(letter), "{}", file);
        }
        assert!(!root.join("c-removed").exists());
        assert_eq!(read(&root.join("e-same")), "initial");
    }
    let output = case.sync();
    assert!(String::from_utf8_lossy(&output.stdout).contains("No changes detected"));
    assert_success(output);
}

#[test]
fn unreadable_remote_state_file_reports_path_aware_error() {
    let case = SyncCase::new(&["+a.txt"]);
    let local_file = case.local.join("a.txt");
    let remote_file = case.remote.join("a.txt");
    write(&local_file, "initial");
    assert_success(case.sync());
    let remote_state_file = remote_state_file(&case);

    let _guard = deny_read_file(&remote_state_file);
    write(&remote_file, "updated remotely");
    let output = case.sync();

    assert_failure(&output);
    assert_eq!(read(&local_file), "initial");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(remote_state_file.file_name().unwrap().to_str().unwrap())
            && stderr.to_lowercase().contains("permission"),
        "expected remote state permission error\nstderr:\n{}",
        stderr
    );
}

#[test]
fn unwritable_profile_directory_fails_before_remote_mutation() {
    let case = SyncCase::new(&["+a.txt"]);
    let local_file = case.local.join("a.txt");
    let remote_file = case.remote.join("a.txt");
    write(&local_file, "initial");
    assert_success(case.sync());

    write(&local_file, "updated contents");
    let profile_dir = case.profile.parent().unwrap().to_path_buf();
    let _guard = deny_write_dir(&profile_dir);
    let output = case.sync();

    assert_failure(&output);
    assert_eq!(read(&remote_file), "initial");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.to_lowercase().contains("state") || stderr.to_lowercase().contains("save"),
        "expected state-save failure context\nstderr:\n{}",
        stderr
    );
}

#[test]
fn overlapping_syncs_of_one_profile_are_refused_even_for_disjoint_paths() {
    let case = SyncCase::new(&["+."]);
    for name in ["one", "two"] {
        fs::create_dir(case.local.join(name)).unwrap();
        write(&case.local.join(name).join("file.txt"), "initial");
    }
    assert_success(case.sync());
    for name in ["one", "two"] {
        write(&case.local.join(name).join("file.txt"), "updated contents");
    }

    let remote_marker = apply_marker_for(&remote_state_file(&case));
    let mut first =
        case.sync_child_paused_for("DUET_TEST_PAUSE_AFTER_STAGED_PREPARE_MS", 2_000, &["one"]);
    wait_for_marker_phase_while_child_runs(&remote_marker, "prepared", &mut first);
    let second = case.sync_with_args(&["two"]);
    let first = first.wait_with_output().unwrap();

    assert_failure(&second);
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        stderr.contains("another duet operation is already running for this state file"),
        "{}",
        stderr
    );
    assert_success(first);
    assert_eq!(read(&case.remote.join("one/file.txt")), "updated contents");
    assert_eq!(read(&case.remote.join("two/file.txt")), "initial");

    // The refused sync neither lost its change nor touched the other's snapshot.
    assert_success(case.sync_with_args(&["two"]));
    assert_eq!(read(&case.remote.join("two/file.txt")), "updated contents");
    let output = case.sync();
    assert!(String::from_utf8_lossy(&output.stdout).contains("No changes detected"));
    assert_success(output);
}
