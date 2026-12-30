use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::MetadataExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::FromRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tempfile::TempDir;

#[path = "local_sync/reconcile.rs"]
mod reconcile;
#[path = "local_sync/recovery.rs"]
mod recovery;

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct HeaderFixture {
    pair_id: String,
    generation: u64,
    canonical_root: Option<PathBuf>,
    saved_at: i64,
    pending_checkpoint: Option<String>,
    reconcile_required: bool,
}

fn header(state: &Path) -> HeaderFixture {
    let bytes = fs::read(state).unwrap();
    let payload = bytes
        .strip_prefix(b"DUETSNP\0\x03")
        .expect("V3 snapshot magic");
    bincode::serde::decode_from_slice(payload, bincode::config::legacy())
        .unwrap()
        .0
}

#[derive(Serialize)]
struct LegacyEntryFixture {
    path: PathBuf,
    size: u64,
    mtime: i64,
    ino: u64,
    mode: u32,
    target: Option<PathBuf>,
    is_dir: bool,
    checksum: u32,
}

fn write_legacy_file_state(state: &Path, root: &Path, relative: &str, checksum: u32) {
    let metadata = fs::symlink_metadata(root.join(relative)).unwrap();
    let entries = vec![LegacyEntryFixture {
        path: PathBuf::from(relative),
        size: metadata.size(),
        mtime: metadata.mtime(),
        ino: metadata.ino(),
        mode: metadata.mode(),
        target: None,
        is_dir: false,
        checksum,
    }];
    let mut file = fs::File::create(state).unwrap();
    bincode::serde::encode_into_std_write(&entries, &mut file, bincode::config::legacy()).unwrap();
}

#[derive(Serialize)]
struct EntryV2Fixture {
    path: PathBuf,
    size: u64,
    mtime: i64,
    ino: u64,
    mode: u32,
    target: Option<PathBuf>,
    is_dir: bool,
    checksum: u32,
    digest: Option<[u8; 32]>,
}

/// Write the snapshot Duet 0.9.x would have saved for the given regular files.
fn write_v2_file_state(state: &Path, root: &Path, files: &[&str]) {
    let entries = files
        .iter()
        .map(|relative| {
            let metadata = fs::symlink_metadata(root.join(relative)).unwrap();
            let contents = fs::read(root.join(relative)).unwrap();
            let mut digest = [0; 32];
            digest.copy_from_slice(blake2_rfc::blake2b::blake2b(32, &[], &contents).as_bytes());
            EntryV2Fixture {
                path: PathBuf::from(relative),
                size: metadata.size(),
                mtime: metadata.mtime(),
                ino: metadata.ino(),
                mode: metadata.mode(),
                target: None,
                is_dir: false,
                checksum: adler32::adler32(&contents[..]).unwrap(),
                digest: Some(digest),
            }
        })
        .collect::<Vec<_>>();
    let mut bytes = b"DUETSNP\0\x02".to_vec();
    bincode::serde::encode_into_std_write(&entries, &mut bytes, bincode::config::legacy()).unwrap();
    fs::write(state, bytes).unwrap();
}

struct SyncCase {
    _temp: TempDir,
    local: PathBuf,
    remote: PathBuf,
    profile: PathBuf,
    home: PathBuf,
}

impl SyncCase {
    fn new() -> Self {
        Self::new_with_rules("+a.txt\n")
    }

    fn new_with_rules(rules: &str) -> Self {
        Self::new_with_rules_and_reserve(rules, Some("0%"))
    }

    fn new_without_staging_settings(rules: &str) -> Self {
        Self::new_with_rules_and_reserve(rules, None)
    }

    fn new_with_rules_and_reserve(rules: &str, reserve: Option<&str>) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let local = temp.path().join("local");
        let remote = temp.path().join("remote");
        let profile = temp.path().join("profile.prf");
        let home = temp.path().join("home");
        fs::create_dir(&home).unwrap();

        fs::create_dir(&local).unwrap();
        fs::create_dir(&remote).unwrap();
        let staging = reserve
            .map(|reserve| format!("\n[staging]\nreserve = {reserve}\n"))
            .unwrap_or_default();
        fs::write(
            &profile,
            format!(
                "{}\n{} {}\n{}{}",
                local.display(),
                duet_bin().display(),
                remote.display(),
                rules,
                staging,
            ),
        )
        .unwrap();

        Self {
            _temp: temp,
            local,
            remote,
            profile,
            home,
        }
    }

    fn sync(&self) -> Output {
        self.sync_with_args(&[])
    }

    fn sync_with_args(&self, args: &[&str]) -> Output {
        self.run(&[args, &["-b"]].concat())
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(duet_bin());
        command
            .arg("--profile-file")
            .arg(&self.profile)
            .args(args)
            .env("NO_COLOR", "1")
            .env("HOME", &self.home);
        command
    }
}

#[test]
fn profile_staging_reserve_is_enforced_and_cli_can_override_it() {
    let case = SyncCase::new_with_rules_and_reserve("+a.txt\n", Some("18EB"));
    write(&case.local.join("a.txt"), "from local");

    let blocked = case.sync();
    assert!(!blocked.status.success());
    let blocked_output = combined_output(&blocked);
    assert!(
        blocked_output.contains("minimum free-space reserve"),
        "{}",
        blocked_output
    );

    assert_success(case.sync_with_args(&["--staging-reserve", "0%"]));
    assert_eq!(read(&case.remote.join("a.txt")), "from local");
}

#[test]
fn unconfigured_profile_uses_default_policy_after_bootstrap() {
    let case = SyncCase::new_without_staging_settings("+a.txt\n");
    write(&case.local.join("a.txt"), "from local");
    assert_success(case.sync_with_args(&["--staging-reserve", "0%"]));

    let mut permissions = fs::metadata(case.local.join("a.txt"))
        .unwrap()
        .permissions();
    permissions.set_mode(0o640);
    fs::set_permissions(case.local.join("a.txt"), permissions).unwrap();

    assert_success(case.sync());
    assert_eq!(
        fs::metadata(case.remote.join("a.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o640
    );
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

fn combined_output(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn write(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
}

fn write_bytes(path: &Path, contents: &[u8]) {
    fs::write(path, contents).unwrap();
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

fn patterned_bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

#[test]
fn local_added_file_copies_to_remote() {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "from local");

    assert_success(case.sync());

    assert_eq!(read(&case.remote.join("a.txt")), "from local");
}

/// Lock files and recovery markers sit next to the state files.
fn is_hidden(path: &Path) -> bool {
    path.file_name().unwrap().to_string_lossy().starts_with('.')
}

fn remote_state_file(case: &SyncCase) -> PathBuf {
    fs::read_dir(case.profile.with_extension("remotes"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.is_file() && !is_hidden(path))
        .expect("remote state file")
}

fn overwrite_keeping_mtime(path: &Path, contents: &str) {
    let mtime = filetime::FileTime::from_last_modification_time(&fs::metadata(path).unwrap());
    write(path, contents);
    filetime::set_file_mtime(path, mtime).unwrap();
}

#[test]
fn same_size_edit_with_unchanged_mtime_propagates_in_both_directions() {
    let case = SyncCase::new_with_rules("+.\n");
    write(&case.local.join("a.txt"), "initial");
    write(&case.remote.join("b.txt"), "initial");
    assert_success(case.sync());

    overwrite_keeping_mtime(&case.local.join("a.txt"), "updated");
    overwrite_keeping_mtime(&case.remote.join("b.txt"), "changed");
    assert_success(case.sync());

    assert_eq!(read(&case.remote.join("a.txt")), "updated");
    assert_eq!(read(&case.local.join("b.txt")), "changed");
}

#[test]
fn v2_snapshots_upgrade_without_conflicts() {
    let case = SyncCase::new_with_rules("+.\n");
    let files = ["a.txt", "b.txt", "c.txt"];
    for file in files {
        write(&case.local.join(file), "initial");
    }
    assert_success(case.sync());
    let local_state = case.profile.with_extension("snp");
    let remote_state = remote_state_file(&case);
    write_v2_file_state(&local_state, &case.local, &files);
    write_v2_file_state(&remote_state, &case.remote, &files);

    // Every file still has to match its imprecise baseline on the unedited side.
    overwrite_keeping_mtime(&case.local.join("a.txt"), "updated");
    overwrite_keeping_mtime(&case.remote.join("b.txt"), "changed");
    assert_success(case.sync());

    for (file, expected) in files.iter().zip(["updated", "changed", "initial"]) {
        assert_eq!(read(&case.local.join(file)), expected);
        assert_eq!(read(&case.remote.join(file)), expected);
    }
    for state in [local_state, remote_state] {
        assert!(fs::read(state).unwrap().starts_with(b"DUETSNP\0\x03"));
    }
}

#[test]
fn reverted_chmod_does_not_conflict_with_a_change_on_the_other_side() {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "initial");
    assert_success(case.sync());

    let mode = fs::metadata(case.local.join("a.txt"))
        .unwrap()
        .permissions();
    fs::set_permissions(case.local.join("a.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    fs::set_permissions(case.local.join("a.txt"), mode).unwrap();
    write(&case.remote.join("a.txt"), "from remote");
    assert_success(case.sync());

    assert_eq!(read(&case.local.join("a.txt")), "from remote");
}

#[test]
fn excluded_change_is_discovered_when_rerun_without_exclusion() {
    let case = SyncCase::new_with_rules("+.\n");
    fs::create_dir(case.local.join("held")).unwrap();
    write(&case.local.join("held/file.txt"), "baseline");
    assert_success(case.sync());

    write(&case.local.join("held/file.txt"), "accumulated");
    assert_success(case.sync_with_args(&["--exclude", "held"]));
    assert_eq!(read(&case.remote.join("held/file.txt")), "baseline");

    assert_success(case.sync());
    assert_eq!(read(&case.remote.join("held/file.txt")), "accumulated");
}

#[test]
fn exclusion_composes_with_restricted_synchronization() {
    let case = SyncCase::new_with_rules("+.\n");
    fs::create_dir(case.local.join("scope")).unwrap();
    write(&case.local.join("scope/included.txt"), "included baseline");
    write(&case.local.join("scope/excluded.txt"), "excluded baseline");
    write(&case.local.join("outside.txt"), "outside baseline");
    assert_success(case.sync());

    write(&case.local.join("scope/included.txt"), "included updated");
    write(&case.local.join("scope/excluded.txt"), "excluded updated");
    write(&case.local.join("outside.txt"), "outside updated");

    assert_success(case.sync_with_args(&["--exclude", "scope/excluded.txt", "scope"]));

    assert_eq!(
        read(&case.remote.join("scope/included.txt")),
        "included updated"
    );
    assert_eq!(
        read(&case.remote.join("scope/excluded.txt")),
        "excluded baseline"
    );
    assert_eq!(read(&case.remote.join("outside.txt")), "outside baseline");

    assert_success(case.sync());
    assert_eq!(
        read(&case.remote.join("scope/excluded.txt")),
        "excluded updated"
    );
    assert_eq!(read(&case.remote.join("outside.txt")), "outside updated");
}

const REPLACEMENT_SCOPE: &str = "Research/Optimization/learned-gradient";
const REPLACEMENT_RUNS: &str = "Research/Optimization/learned-gradient/runs";

fn directory_symlink_case(local_source: bool) -> (SyncCase, PathBuf, PathBuf, PathBuf) {
    let case = SyncCase::new_with_rules(&format!(
        "+{REPLACEMENT_SCOPE}\n-{REPLACEMENT_RUNS}/private\n"
    ));
    let source = if local_source {
        &case.local
    } else {
        &case.remote
    };
    let destination = if local_source {
        &case.remote
    } else {
        &case.local
    };
    let source_runs = source.join(REPLACEMENT_RUNS);
    let destination_runs = destination.join(REPLACEMENT_RUNS);
    fs::create_dir_all(source_runs.join("nested/deeper")).unwrap();
    fs::create_dir(source_runs.join("empty")).unwrap();
    write(&source_runs.join("top.txt"), "top baseline");
    write(
        &source_runs.join("nested/deeper/result.txt"),
        "nested baseline",
    );
    assert_success(case.sync_with_args(&[REPLACEMENT_SCOPE]));

    // Both CLI processes can reach this target, but it is outside both roots.
    let target = case._temp.path().join("moved-runs");
    fs::rename(&source_runs, &target).unwrap();
    std::os::unix::fs::symlink(&target, &source_runs).unwrap();
    write(
        &target.join("target-only.txt"),
        "must never be scanned or removed",
    );
    write(
        &target.join("nested/deeper/result.txt"),
        "moved target contents",
    );
    (case, source_runs, destination_runs, target)
}

fn assert_replacement_target_untouched(target: &Path) {
    assert_eq!(read(&target.join("top.txt")), "top baseline");
    assert_eq!(
        read(&target.join("nested/deeper/result.txt")),
        "moved target contents"
    );
    assert_eq!(
        read(&target.join("target-only.txt")),
        "must never be scanned or removed"
    );
    assert!(target.join("empty").is_dir());
    assert_eq!(fs::read_dir(target).unwrap().count(), 4);
}

fn snapshot_bytes(case: &SyncCase) -> Vec<(PathBuf, Vec<u8>)> {
    let mut paths = vec![case.profile.with_extension("snp")];
    paths.extend(
        fs::read_dir(case.profile.with_extension("remotes"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.is_file() && !is_hidden(path)),
    );
    assert!(paths.len() >= 2, "expected local and remote snapshots");
    paths.sort();
    paths
        .into_iter()
        .map(|path| {
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

fn assert_directory_symlink_propagates(local_source: bool) {
    let (case, source, destination, target) = directory_symlink_case(local_source);
    // An unrelated change must not leak through the restricted sync.
    write(
        &case.local.join("outside.txt"),
        "outside restricted subtree",
    );
    assert_success(case.sync_with_args(&["--allow-bulk-delete", REPLACEMENT_SCOPE]));

    for path in [&source, &destination] {
        assert!(fs::symlink_metadata(path).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_link(path).unwrap(), target);
    }
    assert!(!case.remote.join("outside.txt").exists());
    assert_replacement_target_untouched(&target);

    // A second sync must leave the checkpoint manifests unchanged.
    let before = snapshot_bytes(&case);
    assert_success(case.sync_with_args(&[REPLACEMENT_SCOPE]));
    assert_eq!(snapshot_bytes(&case), before);
    assert_eq!(fs::read_link(&source).unwrap(), target);
    assert_eq!(fs::read_link(&destination).unwrap(), target);
    assert_replacement_target_untouched(&target);
}

#[test]
fn directory_symlink_replacement_propagates_local_to_remote() {
    assert_directory_symlink_propagates(true);
}

#[test]
fn directory_symlink_replacement_propagates_remote_to_local() {
    assert_directory_symlink_propagates(false);
}

#[test]
fn directory_symlink_replacement_preserves_excluded_untracked_blocker_and_snapshots() {
    for local_source in [true, false] {
        let (case, source, destination, target) = directory_symlink_case(local_source);
        fs::create_dir(destination.join("private")).unwrap();
        write(
            &destination.join("private/untracked.txt"),
            "keep private data",
        );
        let before = snapshot_bytes(&case);

        let output = case.sync_with_args(&[REPLACEMENT_SCOPE]);
        let text = combined_output(&output);
        assert!(!output.status.success(), "{}", text);
        assert!(fs::symlink_metadata(&destination).unwrap().is_dir());
        assert_eq!(
            read(&destination.join("private/untracked.txt")),
            "keep private data"
        );
        assert_eq!(read(&destination.join("top.txt")), "top baseline");
        assert_eq!(
            read(&destination.join("nested/deeper/result.txt")),
            "nested baseline"
        );
        assert_eq!(fs::read_link(&source).unwrap(), target);
        assert_replacement_target_untouched(&target);
        assert_eq!(snapshot_bytes(&case), before);
    }
}

#[test]
fn directory_symlink_replacement_preserves_conflicting_descendant_and_snapshots() {
    for local_source in [true, false] {
        let (case, source, destination, target) = directory_symlink_case(local_source);
        write(
            &destination.join("nested/deeper/result.txt"),
            "destination changed independently",
        );
        let before = snapshot_bytes(&case);

        let output = case.sync_with_args(&[REPLACEMENT_SCOPE]);
        let text = combined_output(&output);
        assert!(!output.status.success(), "{}", text);
        assert!(fs::symlink_metadata(&destination).unwrap().is_dir());
        assert_eq!(
            read(&destination.join("nested/deeper/result.txt")),
            "destination changed independently"
        );
        assert_eq!(read(&destination.join("top.txt")), "top baseline");
        assert_eq!(fs::read_link(&source).unwrap(), target);
        assert_replacement_target_untouched(&target);
        assert_eq!(snapshot_bytes(&case), before);

        // --force skips unresolved conflicts; it must not publish their
        // destructive ancestor's replacement through the retained directory.
        let output = case.sync_with_args(&["--force", REPLACEMENT_SCOPE]);
        assert_success(output);
        assert!(fs::symlink_metadata(&destination).unwrap().is_dir());
        assert_eq!(
            read(&destination.join("nested/deeper/result.txt")),
            "destination changed independently"
        );
        assert_eq!(fs::read_link(&source).unwrap(), target);
        assert_replacement_target_untouched(&target);
    }
}

#[test]
fn checkpointed_staging_runs_multiple_bidirectional_waves() {
    let case = SyncCase::new_with_rules("+.\n");
    let local_a = vec![b'a'; 3 * 1024];
    let local_c = vec![b'c'; 3 * 1024];
    let remote_b = vec![b'b'; 3 * 1024];
    let remote_d = vec![b'd'; 3 * 1024];
    write_bytes(&case.local.join("a-local.bin"), &local_a);
    write_bytes(&case.local.join("c-local.bin"), &local_c);
    write_bytes(&case.remote.join("b-remote.bin"), &remote_b);
    write_bytes(&case.remote.join("d-remote.bin"), &remote_d);
    let profile_json = case.local.parent().unwrap().join("wave-performance.json");

    assert_success(case.sync_with_args(&[
        "--staging-limit",
        "4KiB",
        "--profile-performance-json",
        profile_json.to_str().unwrap(),
    ]));

    let profile: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&profile_json).unwrap()).unwrap();
    let staging = &profile["counters"]["staging"];
    assert_eq!(staging["wave_count"], 2);
    assert_eq!(staging["local_reconstructed_bytes"], 6 * 1024);
    assert_eq!(staging["remote_reconstructed_bytes"], 6 * 1024);
    assert_eq!(staging["local_staged_regular_outputs"], 2);
    assert_eq!(staging["remote_staged_regular_outputs"], 2);
    assert_eq!(staging["local_budget_bytes"], 4 * 1024);
    assert_eq!(staging["remote_budget_bytes"], 4 * 1024);
    // Each wave saves its own checkpoint.
    assert_eq!(paired_headers(&case)[0].generation, 2);

    for (name, expected) in [
        ("a-local.bin", &local_a),
        ("b-remote.bin", &remote_b),
        ("c-local.bin", &local_c),
        ("d-remote.bin", &remote_d),
    ] {
        assert_eq!(fs::read(case.local.join(name)).unwrap(), *expected);
        assert_eq!(fs::read(case.remote.join(name)).unwrap(), *expected);
    }

    assert_success(case.sync_with_args(&["--staging-limit", "4KiB"]));
}

/// The contents of a new directory only have to fit into the staging limit one by one.
#[test]
fn new_directories_can_be_larger_than_the_staging_limit() {
    for local_source in [true, false] {
        for bits in [0o755, 0o555, 0o2750] {
            let case = SyncCase::new_with_rules("+.\n");
            let (source, destination) = source_and_destination(&case, local_source);
            // A file makes room for one of the directories.
            write(&source.join("replaced"), "file");
            assert_success(case.sync());
            fs::remove_file(source.join("replaced")).unwrap();
            for directory in ["new", "replaced"] {
                let directory = source.join(directory);
                fs::create_dir(&directory).unwrap();
                write(&directory.join("a"), &"a".repeat(3000));
                write(&directory.join("b"), &"b".repeat(3000));
                chmod(&directory, bits);
                let mtime = filetime::FileTime::from_unix_time(1_000_000_000, 0);
                filetime::set_file_mtime(&directory, mtime).unwrap();
            }

            assert_success(case.sync_with_args(&["--staging-limit", "4096"]));

            assert_eq!(paired_headers(&case)[0].generation, 1 + 4);
            for directory in ["new", "replaced"] {
                let metadata = fs::metadata(destination.join(directory)).unwrap();
                assert_eq!(metadata.mode() & 0o7777, bits);
                assert_eq!(metadata.mtime(), 1_000_000_000);
            }
            assert_in_sync(&case);
            for root in [&source, &destination] {
                chmod(&root.join("new"), 0o755);
                chmod(&root.join("replaced"), 0o755);
            }
        }
    }
}

#[test]
fn existing_directories_change_their_mode_after_several_waves() {
    for (before, after) in [(0o555, 0o755), (0o755, 0o555)] {
        let case = SyncCase::new_with_rules("+.\n");
        for root in [&case.local, &case.remote] {
            fs::create_dir(root.join("dir")).unwrap();
            chmod(&root.join("dir"), before);
        }
        assert_success(case.sync());
        chmod(&case.local.join("dir"), 0o755);
        write(&case.local.join("dir/a"), &"a".repeat(3000));
        write(&case.local.join("dir/b"), &"b".repeat(3000));
        chmod(&case.local.join("dir"), after);

        assert_success(case.sync_with_args(&["--staging-limit", "4096"]));

        assert_eq!(mode(&case.remote.join("dir")), after);
        assert_in_sync(&case);
        for root in [&case.local, &case.remote] {
            chmod(&root.join("dir"), 0o755);
        }
    }
}

/// A directory stays private until everything in it has arrived.
#[test]
fn partly_filled_directories_are_finished_by_the_next_sync() {
    // The last mode is private even without this. A replaced file must not matter.
    for (bits, private) in [(0o555, 0o700), (0o700, 0o1700)] {
        for replaces_file in [false, true] {
            let case = SyncCase::new_with_rules("+.\n");
            let (source, destination) = (case.local.join("dir"), case.remote.join("dir"));
            write(&case.local.join("other"), "other");
            if replaces_file {
                write(&source, "file");
            }
            assert_success(case.sync());
            if replaces_file {
                fs::remove_file(&source).unwrap();
            }
            fs::create_dir(&source).unwrap();
            for file in ["a", "b", "c", "d"] {
                write(&source.join(file), &file.repeat(3000));
            }
            chmod(&source, bits);
            let mtime = filetime::FileTime::from_unix_time(1_000_000_000, 0);
            filetime::set_file_mtime(&source, mtime).unwrap();

            let interrupt_after = |file: &str| {
                let mut sync = case.command(&["-b", "--staging-limit", "4096"]);
                sync.env("DUET_TEST_PAUSE_AFTER_STAGED_COMMIT_MS", "30000");
                let done = || destination.join(file).exists();
                let (status, output) = run_on_terminal(sync, &[], done);
                assert_eq!(status.code(), Some(6), "{}", output);
                assert!(!destination.join("d").exists(), "{}", output);
                assert_eq!(mode(&destination), private);
            };
            interrupt_after("a");
            interrupt_after("b");
            assert_success(case.sync());

            let metadata = fs::metadata(&destination).unwrap();
            assert_eq!(metadata.mode() & 0o7777, bits);
            assert_eq!(metadata.mtime(), 1_000_000_000);
            assert_in_sync(&case);
            for directory in [&source, &destination] {
                chmod(directory, 0o755);
            }
        }
    }
}

#[test]
fn legacy_migration_reports_metadata_hidden_adler_collision() {
    let case = SyncCase::new();
    let original = [10, 10, 10, 10];
    let collision = [11, 9, 9, 11];
    let checksum = adler32::adler32(&original[..]).unwrap();
    assert_eq!(checksum, adler32::adler32(&collision[..]).unwrap());
    write_bytes(&case.local.join("a.txt"), &original);
    assert_success(case.sync());

    let local_state = case.profile.with_extension("snp");
    let remote_state = remote_state_file(&case);
    write_legacy_file_state(&local_state, &case.local, "a.txt", checksum);
    write_legacy_file_state(&remote_state, &case.remote, "a.txt", checksum);
    let local_state_before = fs::read(&local_state).unwrap();
    let remote_state_before = fs::read(&remote_state).unwrap();

    let metadata = fs::metadata(case.local.join("a.txt")).unwrap();
    write_bytes(&case.local.join("a.txt"), &collision);
    filetime::set_file_mtime(
        case.local.join("a.txt"),
        filetime::FileTime::from_unix_time(metadata.mtime(), 0),
    )
    .unwrap();

    let output = case.sync();
    let text = combined_output(&output);
    assert!(!output.status.success(), "{}", text);
    assert!(text.contains("conflict"), "{}", text);
    assert_eq!(fs::read(case.local.join("a.txt")).unwrap(), collision);
    assert_eq!(fs::read(case.remote.join("a.txt")).unwrap(), original);
    assert_eq!(fs::read(local_state).unwrap(), local_state_before);
    assert_eq!(fs::read(remote_state).unwrap(), remote_state_before);
}

#[test]
fn dot_root_include_synchronizes_the_whole_root() {
    let case = SyncCase::new_with_rules("+.\n");
    fs::create_dir(case.local.join("dir")).unwrap();
    write(&case.local.join("root.txt"), "root");
    write(&case.local.join("dir/nested.txt"), "nested");

    assert_success(case.sync());

    assert_eq!(read(&case.remote.join("root.txt")), "root");
    assert_eq!(read(&case.remote.join("dir/nested.txt")), "nested");
}

#[test]
fn bare_root_include_synchronizes_the_whole_root() {
    let case = SyncCase::new_with_rules("+\n");
    fs::create_dir(case.local.join("dir")).unwrap();
    write(&case.local.join("root.txt"), "root");
    write(&case.local.join("dir/nested.txt"), "nested");

    assert_success(case.sync());

    assert_eq!(read(&case.remote.join("root.txt")), "root");
    assert_eq!(read(&case.remote.join("dir/nested.txt")), "nested");
}

#[test]
fn later_equivalent_location_rule_wins() {
    let case = SyncCase::new_with_rules("+selected.txt\n-./selected.txt\n");
    write(&case.local.join("selected.txt"), "excluded");

    assert_success(case.sync());

    assert!(!case.remote.join("selected.txt").exists());
}

#[test]
fn nested_specific_location_rule_wins() {
    let case = SyncCase::new_with_rules("+tree\n-tree/private\n+tree/private/keep\n");
    fs::create_dir_all(case.local.join("tree/private/keep")).unwrap();
    write(&case.local.join("tree/public.txt"), "public");
    write(&case.local.join("tree/private/hidden.txt"), "hidden");
    write(
        &case.local.join("tree/private/keep/included.txt"),
        "included",
    );

    assert_success(case.sync());

    assert_eq!(read(&case.remote.join("tree/public.txt")), "public");
    assert!(!case.remote.join("tree/private/hidden.txt").exists());
    assert_eq!(
        read(&case.remote.join("tree/private/keep/included.txt")),
        "included"
    );
}

#[test]
fn dry_run_does_not_apply_changes() {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "from local");

    let output = case.sync_with_args(&["--dry-run"]);

    assert_success(output);
    assert!(!case.remote.join("a.txt").exists());
}

/// When everything at or below `root` was last changed in any way.
fn change_times(root: &Path) -> Vec<(PathBuf, [i64; 4])> {
    let mut paths = vec![root.to_path_buf()];
    paths.extend(tree(root).into_keys().map(|path| root.join(path)));
    let times = |path: PathBuf| {
        let metadata = fs::symlink_metadata(&path).unwrap();
        let times = [
            metadata.mtime(),
            metadata.mtime_nsec(),
            metadata.ctime(),
            metadata.ctime_nsec(),
        ];
        (path, times)
    };
    paths.into_iter().map(times).collect()
}

#[test]
fn dry_run_does_not_touch_either_root() {
    let case = SyncCase::new_with_rules("+.\n");
    let roots = [&case.local, &case.remote];
    for file in ["to-local", "to-remote", "removed", "kept"] {
        write(&case.local.join(file), &"old".repeat(3000));
    }
    assert_success(case.sync());
    write(&case.remote.join("to-local"), &"new".repeat(3000));
    write(&case.local.join("to-remote"), &"new".repeat(3000));
    fs::remove_file(case.local.join("removed")).unwrap();
    fs::create_dir(case.local.join("added")).unwrap();
    write(&case.local.join("added/file"), "added");

    for bits in [0o755, 0o555] {
        for root in roots {
            chmod(root, bits);
        }
        let before = roots.map(|root| change_times(root));
        // Any change from now on has another time.
        std::thread::sleep(Duration::from_millis(20));
        for args in [
            &["--dry-run"][..],
            &["--dry-run", "--staging-limit", "4096"],
        ] {
            assert_success(case.sync_with_args(args));
            assert_eq!(roots.map(|root| change_times(root)), before);
        }
    }
    for root in roots {
        chmod(root, 0o755);
    }
}

/// The size of the blocks that the filesystem allocates.
#[allow(clippy::unnecessary_cast)]
fn block_size(path: &Path) -> u64 {
    let path = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    assert_eq!(
        unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) },
        0
    );
    unsafe { stats.assume_init() }.f_frsize as u64
}

/// Whether a filesystem can clone files is only known after creating some.
#[test]
fn dry_run_says_that_it_did_not_test_cloning() {
    let case = SyncCase::new();
    let block = block_size(&case.remote);
    // More than is going to be available.
    let contents = |byte: &str| byte.repeat(3 * block as usize);
    write(&case.local.join("a.txt"), &contents("o"));
    assert_success(case.sync());
    write(&case.local.join("a.txt"), &contents("n"));

    let sync = |args: &[&str], available: u64| {
        let mut command = case.command(&[args, &["-b"]].concat());
        // The server inherits it.
        command.env("DUET_TEST_AVAILABLE_BYTES", available.to_string());
        command.output().unwrap()
    };

    // Nothing can be written without a free block, not even into a clone.
    for args in [&["--dry-run"][..], &[]] {
        assert_refused(sync(args, 0), "not enough free space");
    }

    let output = sync(&["--dry-run"], 2 * block);
    let text = combined_output(&output);
    assert_success(output);
    let note = "Note: the remote side has too little space";
    assert!(text.contains(note), "{}", text);
}

#[test]
fn dry_run_shows_what_would_be_pruned() {
    for local_source in [true, false] {
        let case = SyncCase::new_with_rules("+.\n\n[prune]\ncache\n");
        let (source, destination) = source_and_destination(&case, local_source);
        fs::create_dir(source.join("dir")).unwrap();
        write(&source.join("dir/tracked"), "tracked");
        write(&source.join("kept"), "kept");
        assert_success(case.sync());
        fs::remove_dir_all(source.join("dir")).unwrap();
        write(&destination.join("dir/cache"), "cache");

        let output = case.sync_with_args(&["--dry-run"]);

        let text = combined_output(&output);
        assert_success(output);
        assert!(text.contains("dir/cache matched \"cache\""), "{}", text);
        assert!(text.contains("will prune"), "{}", text);
        assert_eq!(read(&destination.join("dir/cache")), "cache");
        assert_success(case.sync());
        assert!(!destination.join("dir").exists());
    }
}

/// Changes that write no contents do not need any of the space that has to stay free.
#[test]
fn syncs_without_contents_work_on_full_filesystems() {
    let case = SyncCase::new_with_rules("+.\n");
    for file in ["kept", "removed", "private"] {
        write(&case.local.join(file), file);
    }
    assert_success(case.sync());
    let full = ["--staging-reserve", "18EB"];
    let dry_run = ["--staging-reserve", "18EB", "--dry-run"];

    fs::remove_file(case.local.join("removed")).unwrap();
    chmod(&case.local.join("private"), 0o600);
    fs::create_dir(case.local.join("directory")).unwrap();
    write(&case.local.join("empty"), "");
    assert_success(case.sync_with_args(&dry_run));
    assert_success(case.sync_with_args(&full));
    assert_in_sync(&case);

    write(&case.local.join("not-empty"), "x");
    for args in [&dry_run[..], &full] {
        assert_refused(case.sync_with_args(args), "minimum free-space reserve");
    }
    assert!(!case.remote.join("not-empty").exists());
}

/// Neither scanning nor hashing nor staging may open more files than the process can.
#[test]
fn many_files_can_be_synchronized_with_few_descriptors() {
    let case = SyncCase::new_with_rules("+.\n");
    for (root, name) in [(&case.local, "l"), (&case.remote, "r")] {
        for directory in 0..150 {
            let directory = root.join(format!("{name}{directory}/nested"));
            fs::create_dir_all(&directory).unwrap();
            for file in ["a", "b"] {
                write(&directory.join(file), file);
            }
            // Hashing it takes long enough for others to start meanwhile.
            let large = fs::File::create(directory.join("large")).unwrap();
            large.set_len(32 * 1024).unwrap();
        }
    }
    let sync = || {
        let mut command = case.command(&["-b"]);
        // More than the limit allows, even if there are few processors.
        command.env("DUET_HASH_WORKERS", "64");
        // The server inherits both.
        unsafe {
            std::os::unix::process::CommandExt::pre_exec(&mut command, || {
                let limit = libc::rlimit {
                    rlim_cur: 48,
                    rlim_max: 48,
                };
                match libc::setrlimit(libc::RLIMIT_NOFILE, &limit) {
                    0 => Ok(()),
                    _ => Err(std::io::Error::last_os_error()),
                }
            });
        }
        command.output().unwrap()
    };

    assert_success(sync());
    assert_eq!(tree(&case.local), tree(&case.remote));
    for directory in 0..150 {
        write(
            &case.local.join(format!("r{directory}/nested/a")),
            "changed",
        );
    }
    assert_success(sync());
    assert_in_sync(&case);
}

#[test]
fn dry_run_reports_ignored_directory_removal_blockers() {
    let case = SyncCase::new_with_rules("+dir\n\n[ignore]\n__pycache__\n");
    fs::create_dir_all(case.local.join("dir")).unwrap();
    write(&case.local.join("dir/tracked.txt"), "tracked");
    assert_success(case.sync());

    fs::remove_dir_all(case.local.join("dir")).unwrap();
    fs::create_dir_all(case.remote.join("dir/__pycache__")).unwrap();
    write(&case.remote.join("dir/__pycache__/cache.pyc"), "cache");

    let output = case.sync_with_args(&["--dry-run"]);
    let output_text = combined_output(&output);

    assert!(!output.status.success(), "{}", output_text);
    assert!(output_text.contains("ignored"), "{}", output_text);
    assert!(output_text.contains("__pycache__"), "{}", output_text);
    assert!(output_text.contains("--prune-ignored"), "{}", output_text);
    assert!(case.remote.join("dir/tracked.txt").exists());
    assert!(case.remote.join("dir/__pycache__/cache.pyc").exists());
}

#[test]
fn dry_run_validates_remote_apply_preflight() {
    let case = SyncCase::new_with_rules("+.\n\n[prune]\ncache\n");
    fs::create_dir(case.local.join("dir")).unwrap();
    write(&case.local.join("dir/a.txt"), "from local");
    write(&case.local.join("keep.txt"), "from local");
    assert_success(case.sync());

    fs::remove_dir_all(case.local.join("dir")).unwrap();
    let cache = case.remote.join("dir/cache");
    fs::create_dir(&cache).unwrap();
    chmod(&cache, 0o555);
    let output = case.sync_with_args(&["--dry-run"]);
    chmod(&cache, 0o755);

    let output_text = combined_output(&output);
    assert!(!output.status.success(), "{}", output_text);
    let reason = "not writable for pruning";
    assert!(output_text.contains(reason), "{}", output_text);
    assert!(case.remote.join("dir/a.txt").exists());
}

#[test]
fn remote_added_file_copies_to_local() {
    let case = SyncCase::new();
    write(&case.remote.join("a.txt"), "from remote");

    assert_success(case.sync());

    assert_eq!(read(&case.local.join("a.txt")), "from remote");
}

#[test]
fn local_modified_file_copies_to_remote() {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "initial");
    assert_success(case.sync());

    write(&case.local.join("a.txt"), "updated from local");
    assert_success(case.sync());

    assert_eq!(read(&case.remote.join("a.txt")), "updated from local");
}

#[test]
fn remote_modified_file_copies_to_local() {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "initial");
    assert_success(case.sync());

    write(&case.remote.join("a.txt"), "updated from remote");
    assert_success(case.sync());

    assert_eq!(read(&case.local.join("a.txt")), "updated from remote");
}

#[test]
fn local_removed_file_removes_remote() {
    let case = SyncCase::new();
    let local_file = case.local.join("a.txt");
    let remote_file = case.remote.join("a.txt");
    write(&local_file, "initial");
    assert_success(case.sync());

    fs::remove_file(local_file).unwrap();
    assert_success(case.sync_with_args(&["--allow-bulk-delete"]));

    assert!(!remote_file.exists());
}

#[test]
fn remote_removed_file_removes_local() {
    let case = SyncCase::new();
    let local_file = case.local.join("a.txt");
    let remote_file = case.remote.join("a.txt");
    write(&local_file, "initial");
    assert_success(case.sync());

    fs::remove_file(remote_file).unwrap();
    assert_success(case.sync_with_args(&["--allow-bulk-delete"]));

    assert!(!local_file.exists());
}

#[test]
fn nested_tracked_directory_removal_removes_children_before_parents() {
    let case = SyncCase::new_with_rules("+.\n");
    fs::create_dir_all(case.local.join("tree/child/grandchild")).unwrap();
    write(&case.local.join("tree/root.txt"), "root");
    write(&case.local.join("tree/child/child.txt"), "child");
    write(&case.local.join("tree/child/grandchild/leaf.txt"), "leaf");
    assert_success(case.sync());

    fs::remove_dir_all(case.local.join("tree")).unwrap();
    assert_success(case.sync_with_args(&["--allow-bulk-delete"]));

    assert!(!case.remote.join("tree").exists());
}

#[test]
fn batch_conflict_aborts_without_changing_files() {
    let case = SyncCase::new();
    let local_file = case.local.join("a.txt");
    let remote_file = case.remote.join("a.txt");
    write(&local_file, "initial");
    assert_success(case.sync());

    write(&local_file, "local changed");
    write(&remote_file, "remote changed");

    let output = case.sync();

    assert_eq!(output.status.code(), Some(1));
    assert_eq!(read(&local_file), "local changed");
    assert_eq!(read(&remote_file), "remote changed");
}

#[test]
fn forced_descendant_conflict_keeps_destructive_ancestor_pending() {
    let case = SyncCase::new_with_rules("+.\n");
    fs::create_dir(case.local.join("tree")).unwrap();
    write(&case.local.join("tree/conflict.txt"), "initial");
    write(&case.local.join("independent.txt"), "initial");
    assert_success(case.sync());

    fs::remove_dir_all(case.local.join("tree")).unwrap();
    write(&case.remote.join("tree/conflict.txt"), "remote changed");
    write(&case.local.join("independent.txt"), "local changed");

    let output = case.sync_with_args(&["--force"]);
    let text = combined_output(&output);

    assert_success(output);
    assert!(
        text.contains("Skipping tree") && text.contains("structurally dependent"),
        "{}",
        text
    );
    assert!(!case.local.join("tree").exists());
    assert_eq!(
        read(&case.remote.join("tree/conflict.txt")),
        "remote changed"
    );
    assert_eq!(read(&case.remote.join("independent.txt")), "local changed");
}

#[test]
fn debug_info_reports_versions_and_tuning() {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "from local");

    let output = case.sync_with_args(&["--debug-info"]);

    assert_success(output);

    let output = case.sync_with_args(&["--debug-info"]);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();
    assert_success(output);
    assert!(stdout.contains("Debug information:"), "{}", stdout);
    assert!(stdout.contains("client version:"), "{}", stdout);
    assert!(stdout.contains("server version:"), "{}", stdout);
    assert!(stdout.contains("protocol: 6"), "{}", stdout);
    assert!(stdout.contains("sync tuning:"), "{}", stdout);
    assert!(stdout.contains("detail-batch-frames=256"), "{}", stdout);
}

#[test]
fn named_profile_debug_info_reports_versions_and_tuning() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = home.join(".config").join("duet");
    let local = temp.path().join("local");
    let remote = temp.path().join("remote");

    fs::create_dir_all(&config).unwrap();
    fs::create_dir(&local).unwrap();
    fs::create_dir(&remote).unwrap();
    fs::write(
        config.join("work.prf"),
        format!(
            "{}\n{} {}\n+a.txt\n[staging]\nreserve = 0%\n",
            local.display(),
            duet_bin().display(),
            remote.display()
        ),
    )
    .unwrap();
    write(&local.join("a.txt"), "from local");

    let output = Command::new(duet_bin())
        .arg("--debug-info")
        .arg("work")
        .arg("-b")
        .env("HOME", &home)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    assert_success(output);
    assert!(stdout.contains("Debug information:"), "{}", stdout);
    assert!(stdout.contains("server version:"), "{}", stdout);
    assert!(stdout.contains("protocol: 6"), "{}", stdout);
    assert!(stdout.contains("sync tuning:"), "{}", stdout);
    assert!(stdout.contains("detail-batch-frames=256"), "{}", stdout);
    assert_eq!(read(&remote.join("a.txt")), "from local");
}

#[test]
fn performance_profile_reports_human_and_json_output() {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "from local");
    let profile_json = case.local.parent().unwrap().join("performance.json");
    let profile_json_arg = profile_json.to_str().unwrap();

    let output = case.sync_with_args(&[
        "--profile-performance",
        "--profile-performance-json",
        profile_json_arg,
    ]);
    let stdout = String::from_utf8_lossy(&output.stdout).to_string();

    assert_success(output);
    assert!(stdout.contains("Performance profile:"), "{}", stdout);
    assert!(stdout.contains("phases:"), "{}", stdout);
    assert!(stdout.contains("local_scan"), "{}", stdout);
    assert!(stdout.contains("remote_scan_rpc"), "{}", stdout);
    assert!(stdout.contains("staged_validation"), "{}", stdout);
    assert!(
        stdout.contains("staged_local_commit_revalidation"),
        "{}",
        stdout
    );
    assert!(
        stdout.contains("staged_remote_commit_forward_apply"),
        "{}",
        stdout
    );
    for phase in [
        "staged_local_marker_preparing_to_prepared",
        "staged_remote_marker_preparing_to_prepared",
        "staged_local_marker_committed_to_state_save",
        "staged_remote_marker_committed_to_state_save",
        "staged_local_marker_state_save_to_finished",
        "staged_remote_marker_state_save_to_finished",
        "staged_local_marker_unlink",
        "staged_remote_marker_unlink",
        "staged_local_marker_parent_sync",
        "staged_remote_marker_parent_sync",
    ] {
        assert!(stdout.contains(phase), "missing {} in {}", phase, stdout);
    }
    assert!(stdout.contains("signatures:"), "{}", stdout);
    assert!(stdout.contains("staging: waves="), "{}", stdout);
    assert!(stdout.contains("stream remote->local"), "{}", stdout);
    assert!(stdout.contains("stream local->remote"), "{}", stdout);
    assert!(stdout.contains("remote server stream:"), "{}", stdout);

    let json = fs::read_to_string(profile_json).unwrap();
    let profile: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert!(profile["total_ms"].is_u64());
    assert!(profile["phases"].is_array());
    assert!(profile["phases"]
        .as_array()
        .unwrap()
        .iter()
        .any(|phase| phase["name"] == "staged_validation"));
    assert!(profile["phases"]
        .as_array()
        .unwrap()
        .iter()
        .any(|phase| phase["name"] == "staged_local_commit_durability"));
    assert!(profile["phases"]
        .as_array()
        .unwrap()
        .iter()
        .any(|phase| phase["name"] == "staged_remote_commit_forward_apply"));
    for name in [
        "staged_local_marker_preparing_to_prepared",
        "staged_remote_marker_committed_to_state_save",
        "staged_local_marker_state_save_to_finished",
        "staged_remote_marker_unlink",
        "staged_local_marker_parent_sync",
    ] {
        assert!(profile["phases"]
            .as_array()
            .unwrap()
            .iter()
            .any(|phase| phase["name"] == name));
    }
    assert!(profile["sync_tuning"].is_object());
    let counters = &profile["counters"];
    assert_eq!(counters["streamed_details"], true);
    assert_eq!(counters["staging"]["wave_count"], 1);
    assert_eq!(counters["staging"]["local_staged_regular_outputs"], 0);
    assert_eq!(counters["staging"]["remote_staged_regular_outputs"], 1);
    assert!(counters["staging"]["remote_budget_bytes"].as_u64().unwrap() > 0);
    assert!(counters["streaming"]["local_to_remote"].is_object());
    assert!(counters["streaming"]["remote_server"].is_object());
    assert!(counters["streaming"]["remote_server"]["apply_frames_ms"].is_u64());
    assert_eq!(read(&case.remote.join("a.txt")), "from local");
}

#[test]
fn large_local_added_file_streams_to_remote() {
    let case = SyncCase::new();
    let contents = patterned_bytes(3 * 1024 * 1024 + 17);
    write_bytes(&case.local.join("a.txt"), &contents);

    assert_success(case.sync());

    assert_eq!(fs::read(case.remote.join("a.txt")).unwrap(), contents);
}

#[test]
fn large_remote_modified_file_streams_to_local() {
    let case = SyncCase::new();
    let initial = patterned_bytes(3 * 1024 * 1024 + 17);
    write_bytes(&case.local.join("a.txt"), &initial);
    assert_success(case.sync());

    let mut updated = initial;
    for byte in &mut updated[1024 * 1024..1024 * 1024 + 64 * 1024] {
        *byte = byte.wrapping_add(17);
    }
    write_bytes(&case.remote.join("a.txt"), &updated);

    assert_success(case.sync());

    assert_eq!(fs::read(case.local.join("a.txt")).unwrap(), updated);
}

#[test]
fn large_local_modified_file_streams_to_remote() {
    let case = SyncCase::new();
    let initial = patterned_bytes(3 * 1024 * 1024 + 17);
    write_bytes(&case.local.join("a.txt"), &initial);
    assert_success(case.sync());

    let mut updated = initial;
    for byte in &mut updated[1024 * 1024..1024 * 1024 + 64 * 1024] {
        *byte = byte.wrapping_add(17);
    }
    write_bytes(&case.local.join("a.txt"), &updated);

    assert_success(case.sync());

    assert_eq!(fs::read(case.remote.join("a.txt")).unwrap(), updated);
}

fn states(case: &SyncCase) -> [PathBuf; 2] {
    [case.profile.with_extension("snp"), remote_state_file(case)]
}

/// Return both headers after checking that they describe the same sync.
fn paired_headers(case: &SyncCase) -> [HeaderFixture; 2] {
    let [local, remote] = states(case);
    let headers = [header(&local), header(&remote)];
    assert_eq!(headers[0].pair_id, headers[1].pair_id);
    assert_eq!(headers[0].generation, headers[1].generation);
    headers
}

fn assert_refused(output: Output, reason: &str) {
    let text = combined_output(&output);
    assert!(!output.status.success(), "{}", text);
    assert!(text.contains(reason), "expected {:?} in {}", reason, text);
}

/// Files touched in the same second as a scan are never trusted by it.
fn let_files_settle() {
    std::thread::sleep(std::time::Duration::from_millis(1100));
}

#[test]
fn snapshots_share_a_pair_id_and_count_committed_syncs() {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "initial");
    assert_success(case.sync());
    let first = paired_headers(&case);
    assert_eq!(first[0].generation, 1);
    for (header, root) in first.iter().zip([&case.local, &case.remote]) {
        assert_eq!(header.canonical_root, Some(root.canonicalize().unwrap()));
    }

    write(&case.remote.join("a.txt"), "updated remotely");
    assert_success(case.sync());
    let second = paired_headers(&case);
    assert_eq!(second[0].generation, 2);
    assert_eq!(second[0].pair_id, first[0].pair_id);
}

#[test]
fn unchanged_sync_saves_verified_identities_once_and_reports_performance() {
    let case = SyncCase::new_with_rules("+.\n");
    write(&case.local.join("a.txt"), "from local");
    write(&case.remote.join("b.txt"), "from remote");
    assert_success(case.sync());
    let_files_settle();

    let json = case.local.parent().unwrap().join("performance.json");
    let phases = || {
        assert_success(
            case.sync_with_args(&["--profile-performance-json", json.to_str().unwrap()]),
        );
        let profile: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&json).unwrap()).unwrap();
        fs::remove_file(&json).unwrap();
        profile["phases"]
            .as_array()
            .unwrap()
            .iter()
            .map(|phase| phase["name"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };
    let saved = |phases: Vec<String>| {
        assert!(phases.contains(&"local_scan".to_string()), "{:?}", phases);
        phases.contains(&"unchanged_state_save".to_string())
    };

    let before = snapshot_bytes(&case);
    assert!(saved(phases()));
    let refreshed = snapshot_bytes(&case);
    // Each side received one file, so both snapshots had something to verify.
    for (before, refreshed) in before.iter().zip(&refreshed) {
        assert_ne!(before, refreshed);
    }
    assert_eq!(paired_headers(&case)[0].generation, 1);

    assert!(!saved(phases()));
    assert_eq!(snapshot_bytes(&case), refreshed);
    let human = case.sync_with_args(&["--profile-performance"]);
    assert!(combined_output(&human).contains("Performance profile:"));
}

#[test]
fn unchanged_sync_saves_neither_snapshot_unless_both_can_be_saved() {
    for migrate in [true, false] {
        for read_only_local in [true, false] {
            let case = if migrate {
                legacy_case()
            } else {
                let case = SyncCase::new_with_rules("+.\n");
                write(&case.local.join("a.txt"), "from local");
                write(&case.remote.join("b.txt"), "from remote");
                let_files_settle();
                assert_success(case.sync());
                let_files_settle();
                case
            };
            let [local, remote] = states(&case);
            let state = if read_only_local { local } else { remote };
            fs::set_permissions(&state, fs::Permissions::from_mode(0o400)).unwrap();
            let before = snapshot_bytes(&case);

            assert_refused(case.sync(), "is not writable");
            assert_eq!(snapshot_bytes(&case), before);

            fs::set_permissions(&state, fs::Permissions::from_mode(0o600)).unwrap();
            assert_success(case.sync());
            assert_ne!(snapshot_bytes(&case), before);
        }
    }
}

/// Both sides synchronized by a release that only recorded whole-second mtimes and
/// Adler-32 checksums.
fn legacy_case() -> SyncCase {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "initial");
    assert_success(case.sync());
    let checksum = adler32::adler32(&b"initial"[..]).unwrap();
    for (state, root) in states(&case).iter().zip([&case.local, &case.remote]) {
        write_legacy_file_state(state, root, "a.txt", checksum);
    }
    case
}

#[test]
fn migration_keeps_hidden_edits_that_the_peer_deleted_or_modified() {
    for edit_local in [true, false] {
        for delete in [true, false] {
            let case = legacy_case();
            let (edited, peer) = if edit_local {
                (&case.local, &case.remote)
            } else {
                (&case.remote, &case.local)
            };
            overwrite_keeping_mtime(&edited.join("a.txt"), "updated");
            if delete {
                fs::remove_file(peer.join("a.txt")).unwrap();
            } else {
                write(&peer.join("a.txt"), "changed by the peer");
            }

            // The conflict, and not the deletion guard, has to protect the edit.
            let output = case.sync_with_args(&["--allow-bulk-delete"]);

            assert_refused(output, "1 conflicts found");
            assert_eq!(read(&edited.join("a.txt")), "updated");
            assert_eq!(peer.join("a.txt").exists(), !delete);
            for state in states(&case) {
                assert!(!fs::read(state).unwrap().starts_with(b"DUETSNP"));
            }
        }
    }
}

#[test]
fn migration_propagates_hidden_edits_that_do_not_conflict() {
    for edit_local in [true, false] {
        let case = legacy_case();
        let edited = if edit_local {
            &case.local
        } else {
            &case.remote
        };
        overwrite_keeping_mtime(&edited.join("a.txt"), "updated");

        assert_success(case.sync());

        assert_eq!(read(&case.local.join("a.txt")), "updated");
        assert_eq!(read(&case.remote.join("a.txt")), "updated");
        assert_eq!(paired_headers(&case)[0].generation, 1);
    }
}

#[test]
fn migration_without_changes_saves_both_snapshots() {
    let case = legacy_case();

    let output = case.sync();
    assert!(combined_output(&output).contains("Migrating"));
    assert_success(output);
    assert_eq!(paired_headers(&case)[0].generation, 1);

    let output = case.sync();
    assert!(!combined_output(&output).contains("Migrating"));
    assert_success(output);
}

#[test]
fn symlinked_roots_synchronize_and_moving_one_needs_confirmation() {
    for move_local in [true, false] {
        let case = SyncCase::new_with_rules("+.\n");
        let temp = case.local.parent().unwrap();
        for root in [&case.local, &case.remote] {
            let target = root.with_extension("target");
            fs::rename(root, &target).unwrap();
            std::os::unix::fs::symlink(&target, root).unwrap();
        }
        write(&case.local.join("a.txt"), "from local");
        write(&case.remote.join("b.txt"), "from remote");
        assert_success(case.sync());
        assert_eq!(read(&case.remote.join("a.txt")), "from local");
        assert_eq!(read(&case.local.join("b.txt")), "from remote");

        let (moved, side) = if move_local {
            (&case.local, "local")
        } else {
            (&case.remote, "remote")
        };
        let old_root = moved.canonicalize().unwrap();
        let new_root = temp.canonicalize().unwrap().join("moved");
        fs::create_dir(&new_root).unwrap();
        for file in ["a.txt", "b.txt"] {
            let copy = new_root.join(file);
            fs::copy(old_root.join(file), &copy).unwrap();
            let metadata = fs::metadata(old_root.join(file)).unwrap();
            filetime::set_file_mtime(
                copy,
                filetime::FileTime::from_last_modification_time(&metadata),
            )
            .unwrap();
        }
        fs::remove_file(moved).unwrap();
        std::os::unix::fs::symlink(&new_root, moved).unwrap();

        let output = case.sync();
        let text = combined_output(&output);
        for root in [&old_root, &new_root] {
            assert!(text.contains(root.to_str().unwrap()), "{}", text);
        }
        assert_refused(output, &format!("the {} sync root changed", side));

        // Accepting it once is enough, even if there is nothing to synchronize.
        assert_success(case.sync_with_args(&["--allow-root-change"]));
        let headers = paired_headers(&case);
        assert_eq!(headers[0].generation, 1);
        assert_eq!(
            headers[usize::from(!move_local)].canonical_root,
            Some(new_root)
        );
        assert_success(case.sync());
    }
}

#[test]
fn unattended_sync_refuses_to_empty_a_side() {
    for empty_local in [true, false] {
        let case = SyncCase::new_with_rules("+.\n");
        for file in ["a.txt", "b.txt"] {
            write(&case.local.join(file), "contents");
        }
        assert_success(case.sync());
        let (emptied, kept, side) = if empty_local {
            (&case.local, &case.remote, "remote")
        } else {
            (&case.remote, &case.local, "local")
        };
        for file in ["a.txt", "b.txt"] {
            fs::remove_file(emptied.join(file)).unwrap();
        }
        let before = snapshot_bytes(&case);

        let reason = format!("delete everything it tracks on the {} side (2 files", side);
        assert_refused(case.sync(), &reason);
        assert!(kept.join("a.txt").exists() && kept.join("b.txt").exists());
        assert_eq!(snapshot_bytes(&case), before);

        // A dry run only mentions it.
        let output = case.sync_with_args(&["--dry-run"]);
        assert!(combined_output(&output).contains(&reason));
        assert_success(output);

        assert_success(case.sync_with_args(&["--allow-bulk-delete"]));
        assert_eq!(fs::read_dir(kept).unwrap().count(), 0);
    }
}

#[test]
fn yes_without_batch_refuses_to_empty_a_side() {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "contents");
    assert_success(case.run(&["-y"]));
    fs::remove_file(case.local.join("a.txt")).unwrap();
    let before = snapshot_bytes(&case);

    assert_refused(
        case.run(&["-y"]),
        "delete everything it tracks on the remote side",
    );
    assert!(case.remote.join("a.txt").exists());
    assert_eq!(snapshot_bytes(&case), before);

    assert_success(case.run(&["-y", "--allow-bulk-delete"]));
    assert!(!case.remote.join("a.txt").exists());
}

#[test]
fn unattended_sync_refuses_to_empty_a_side_of_directories() {
    for empty_local in [true, false] {
        let case = SyncCase::new_with_rules("+.\n");
        fs::create_dir_all(case.local.join("tree/child")).unwrap();
        assert_success(case.sync());
        let (emptied, kept, side) = if empty_local {
            (&case.local, &case.remote, "remote")
        } else {
            (&case.remote, &case.local, "local")
        };
        fs::remove_dir_all(emptied.join("tree")).unwrap();

        let reason = format!("on the {} side (0 files, 2 directories)", side);
        assert_refused(case.sync(), &reason);
        assert!(kept.join("tree/child").is_dir());

        assert_success(case.sync_with_args(&["--allow-bulk-delete"]));
        assert!(!kept.join("tree").exists());

        // Even a snapshot without entries makes a missing counterpart suspicious.
        let state = if empty_local {
            case.profile.with_extension("snp")
        } else {
            remote_state_file(&case)
        };
        fs::remove_file(state).unwrap();
        fs::create_dir(emptied.join("new")).unwrap();
        assert_refused(case.sync(), "1 conflicts found");
        assert!(emptied.join("new").is_dir());
        assert!(!kept.join("new").exists());
    }
}

/// Run a sync without `-b` in a terminal and answer its prompt with `y`.
fn confirmed_sync(case: &SyncCase) -> (bool, String) {
    interactive_sync(case, &[], &[("Do you want to continue?", b"y")])
}

/// Run a sync on a terminal, sending each answer once its prompt appears.
fn interactive_sync(case: &SyncCase, args: &[&str], answers: &[(&str, &[u8])]) -> (bool, String) {
    let mut command = Command::new(duet_bin());
    command
        .arg("--profile-file")
        .arg(&case.profile)
        .args(args)
        .env("NO_COLOR", "1")
        .env("HOME", &case.home);
    let (status, output) = run_on_terminal(command, answers, || false);
    (status.success(), output)
}

/// Like `interactive_sync`. Also interrupt the command once `interrupt_when` holds.
fn run_on_terminal(
    mut command: Command,
    answers: &[(&str, &[u8])],
    interrupt_when: impl Fn() -> bool + Sync,
) -> (std::process::ExitStatus, String) {
    let (mut master, mut slave) = (0, 0);
    let opened = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0);
    let (mut terminal, slave) =
        unsafe { (fs::File::from_raw_fd(master), fs::File::from_raw_fd(slave)) };
    command
        .stdin(slave.try_clone().unwrap())
        .stdout(slave.try_clone().unwrap())
        .stderr(slave);
    let mut child = command.spawn().unwrap();
    // Close this process's copies, so that reading ends when the child exits.
    drop(command);

    let (mut output, mut buffer) = (Vec::new(), [0; 4096]);
    let (mut answers, mut searched) = (answers.iter().peekable(), 0);
    let (process, finished) = (child.id() as libc::pid_t, AtomicBool::new(false));
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !finished.load(Ordering::SeqCst) {
                if interrupt_when() {
                    assert_eq!(unsafe { libc::kill(process, libc::SIGINT) }, 0);
                    break;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
        while let Ok(count @ 1..) = terminal.read(&mut buffer) {
            output.extend_from_slice(&buffer[..count]);
            while let Some((prompt, answer)) = answers.peek() {
                let text = String::from_utf8_lossy(&output[searched..]).into_owned();
                if !text.contains(prompt) {
                    break;
                }
                searched = output.len();
                terminal.write_all(answer).unwrap();
                answers.next();
            }
        }
        finished.store(true, Ordering::SeqCst);
    });
    let output = String::from_utf8_lossy(&output).into_owned();
    assert!(answers.peek().is_none(), "{}", output);
    (child.wait().unwrap(), output)
}

#[test]
fn confirmed_sync_may_empty_a_side() {
    let case = SyncCase::new_with_rules("+.\n");
    write(&case.local.join("a.txt"), "contents");
    assert_success(case.sync());
    fs::remove_file(case.local.join("a.txt")).unwrap();

    let (succeeded, output) = confirmed_sync(&case);
    assert!(succeeded, "{}", output);
    assert!(!case.remote.join("a.txt").exists());
}

#[test]
fn unattended_sync_refuses_to_delete_half_of_many_files() {
    let case = SyncCase::new_with_rules("+.\n");
    let file = |index: usize| format!("{}.txt", index);
    for index in 0..21 {
        write(&case.local.join(file(index)), "contents");
    }
    assert_success(case.sync());

    for index in 0..10 {
        fs::remove_file(case.local.join(file(index))).unwrap();
    }
    assert_success(case.sync());
    assert!(!case.remote.join(file(0)).exists());

    for index in 10..20 {
        fs::remove_file(case.local.join(file(index))).unwrap();
    }
    assert_refused(
        case.sync(),
        "delete 10 of 11 tracked files on the remote side",
    );
    assert!(case.remote.join(file(10)).exists());
}

#[test]
fn missing_mountpoint_on_either_side_stops_the_sync() {
    let case = SyncCase::new_with_rules("+.\n[mountpoint]\n# comment\ndata/.mounted\n");
    write(&case.local.join("a.txt"), "from local");
    assert_refused(case.sync(), "required mountpoint");

    for root in [&case.local, &case.remote] {
        assert_refused(case.sync(), root.join("data/.mounted").to_str().unwrap());
        assert!(!case.remote.join("a.txt").exists());
        fs::create_dir(root.join("data")).unwrap();
        write(&root.join("data/.mounted"), "");
        filetime::set_file_mtime(
            root.join("data/.mounted"),
            filetime::FileTime::from_unix_time(1_000_000_000, 0),
        )
        .unwrap();
    }
    assert_success(case.sync());
    assert_eq!(read(&case.remote.join("a.txt")), "from local");
}

#[test]
fn snapshots_of_different_syncs_are_reconciled() {
    for index in [0, 1] {
        for missing in [false, true] {
            let case = SyncCase::new_with_rules("+.\n");
            for file in ["edited", "same"] {
                write(&case.local.join(file), "initial");
            }
            assert_success(case.sync());
            let state = states(&case)[index].clone();
            let outdated = fs::read(&state).unwrap();
            write(&case.local.join("edited"), "second version");
            write(&case.local.join("added"), "second version");
            assert_success(case.sync());
            if missing {
                fs::remove_file(&state).unwrap();
            } else {
                fs::write(&state, outdated).unwrap();
            }

            // Both sides are the same, whatever the snapshots say.
            let output = case.sync();
            let text = combined_output(&output);
            assert_success(output);
            assert!(text.contains("snapshots do not match"), "{}", text);
            assert!(text.contains("both sides match"), "{}", text);
            let headers = paired_headers(&case);
            assert_eq!(headers[0].generation, 3);
            assert_in_sync(&case);
        }
    }
}

#[test]
fn snapshots_of_different_pairs_are_refused() {
    let [case, other] = [SyncCase::new(), SyncCase::new()];
    for case in [&case, &other] {
        write(&case.local.join("a.txt"), "initial");
        assert_success(case.sync());
    }
    fs::copy(&states(&other)[0], &states(&case)[0]).unwrap();
    write(&case.local.join("a.txt"), "updated");
    assert_refused(
        case.sync_with_args(&["--allow-root-change"]),
        "not saved by the same pair of replicas",
    );
    assert_eq!(read(&case.remote.join("a.txt")), "initial");
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().mode() & 0o7777
}

/// The type, mode, and contents of everything below `root`.
fn tree(root: &Path) -> std::collections::BTreeMap<PathBuf, (u32, Vec<u8>)> {
    fn visit(
        root: &Path,
        directory: &Path,
        tree: &mut std::collections::BTreeMap<PathBuf, (u32, Vec<u8>)>,
    ) {
        for entry in fs::read_dir(directory).unwrap() {
            let path = entry.unwrap().path();
            let metadata = fs::symlink_metadata(&path).unwrap();
            let contents = if metadata.is_dir() {
                visit(root, &path, tree);
                Vec::new()
            } else if metadata.is_file() {
                fs::read(&path).unwrap()
            } else {
                let target = fs::read_link(&path).unwrap();
                target.to_str().unwrap().as_bytes().to_vec()
            };
            tree.insert(
                path.strip_prefix(root).unwrap().to_path_buf(),
                (metadata.mode(), contents),
            );
        }
    }
    let mut result = Default::default();
    visit(root, root, &mut result);
    result
}

fn assert_in_sync(case: &SyncCase) {
    assert_eq!(tree(&case.local), tree(&case.remote));
    let output = case.sync();
    let text = combined_output(&output);
    assert_success(output);
    assert!(text.contains("No changes detected"), "{}", text);
}

fn source_and_destination(case: &SyncCase, local_source: bool) -> (PathBuf, PathBuf) {
    if local_source {
        (case.local.clone(), case.remote.clone())
    } else {
        (case.remote.clone(), case.local.clone())
    }
}

#[test]
fn files_and_symlinks_become_nonempty_directories() {
    for local_source in [true, false] {
        for symlink in [true, false] {
            let case = SyncCase::new_with_rules("+.\n");
            let (source, _) = source_and_destination(&case, local_source);
            // Every path below the new directory also exists below the old target.
            let outside = case._temp.path().join("outside");
            fs::create_dir_all(outside.join("sub/deeper")).unwrap();
            for name in ["a.txt", "sub/b.txt", "sub/deeper/c.txt"] {
                write(&outside.join(name), "outside of both roots");
            }
            let untouched = tree(&outside);
            let item = source.join("item");
            if symlink {
                std::os::unix::fs::symlink(&outside, &item).unwrap();
            } else {
                write(&item, "a file");
            }
            write(
                &source.join("item.txt"),
                "sorts between item and item/a.txt",
            );
            assert_success(case.sync());

            fs::remove_file(&item).unwrap();
            fs::create_dir_all(item.join("sub/deeper")).unwrap();
            fs::create_dir(item.join("empty")).unwrap();
            write(&item.join("a.txt"), "a");
            write(&item.join("sub/b.txt"), "b");
            write(&item.join("sub/deeper/c.txt"), "c");
            std::os::unix::fs::symlink("../a.txt", item.join("sub/link")).unwrap();
            chmod(&item.join("sub/deeper"), 0o555);
            let output = case.sync_with_args(&["--staging-limit", "4KiB"]);

            assert_success(output);
            assert_in_sync(&case);
            assert_eq!(tree(&outside), untouched);
            for root in [&case.local, &case.remote] {
                chmod(&root.join("item/sub/deeper"), 0o755);
            }
        }
    }
}

/// A synchronized directory that `source` has since replaced with a file.
fn directory_to_file_case(rules: &str, local_source: bool, nested: bool) -> SyncCase {
    let case = SyncCase::new_with_rules(rules);
    let (source, _) = source_and_destination(&case, local_source);
    let item = source.join("item");
    fs::create_dir(&item).unwrap();
    write(&item.join("top.txt"), "top");
    if nested {
        fs::create_dir_all(item.join("sub/deeper")).unwrap();
        fs::create_dir(item.join("empty")).unwrap();
        write(&item.join("sub/deeper/leaf.txt"), "leaf");
        std::os::unix::fs::symlink("top.txt", item.join("link")).unwrap();
    }
    write(
        &source.join("item.txt"),
        "sorts between item and item/top.txt",
    );
    assert_success(case.sync());

    fs::remove_dir_all(&item).unwrap();
    write_bytes(&item, &patterned_bytes(200_000));
    chmod(&item, 0o640);
    case
}

#[test]
fn directories_become_files() {
    for local_source in [true, false] {
        for nested in [true, false] {
            for limit in [&[][..], &["--staging-limit", "4KiB"]] {
                let case = directory_to_file_case("+.\n", local_source, nested);
                let (_, destination) = source_and_destination(&case, local_source);
                write(&case.local.join("other-local.txt"), "from local");
                write(&case.remote.join("other-remote.txt"), "from remote");

                assert_success(case.sync_with_args(&[limit, &["--allow-bulk-delete"]].concat()));

                assert_eq!(
                    fs::read(destination.join("item")).unwrap(),
                    patterned_bytes(200_000)
                );
                assert_eq!(mode(&destination.join("item")), 0o640);
                assert_in_sync(&case);
            }
        }
    }
}

#[test]
fn directories_become_files_only_after_removal_blockers_are_pruned() {
    for local_source in [true, false] {
        for (section, args) in [("ignore", &["--prune-ignored"][..]), ("prune", &[])] {
            let rules = format!("+.\n\n[{section}]\ncache\n");
            let case = directory_to_file_case(&rules, local_source, true);
            let (_, destination) = source_and_destination(&case, local_source);
            let cache = destination.join("item/sub/cache");
            fs::create_dir(&cache).unwrap();
            write(&cache.join("cached.txt"), "cached");
            let extra = destination.join("item/sub/extra.txt");
            write(&extra, "not synchronized yet");

            let sync =
                |args: &[&str]| case.sync_with_args(&[args, &["--allow-bulk-delete"]].concat());
            // A file that only one side has must block even a permitted prune.
            let before = (tree(&destination), snapshot_bytes(&case));
            assert!(!sync(args).status.success());
            assert_eq!((tree(&destination), snapshot_bytes(&case)), before);
            fs::remove_file(&extra).unwrap();

            if !args.is_empty() {
                let before = (tree(&destination), snapshot_bytes(&case));
                assert_refused(sync(&[]), "--prune-ignored");
                assert_eq!((tree(&destination), snapshot_bytes(&case)), before);
            }
            assert_success(sync(args));
            assert_in_sync(&case);
        }
    }
}

#[test]
fn identical_directory_to_file_replacements_need_no_changes() {
    let case = directory_to_file_case("+.\n", true, true);
    let item = case.remote.join("item");
    fs::remove_dir_all(&item).unwrap();
    assert!(Command::new("cp")
        .arg("-p")
        .arg(case.local.join("item"))
        .arg(&item)
        .status()
        .unwrap()
        .success());
    write(&case.local.join("other.txt"), "unrelated");

    assert_success(case.sync_with_args(&["--staging-limit", "4KiB", "--allow-bulk-delete"]));
    assert_in_sync(&case);
}

/// `x` and `y` are one file in `linked`, but separate files on the other side.
fn hard_link_case(local_linked: bool) -> (SyncCase, PathBuf, PathBuf) {
    let case = SyncCase::new_with_rules("+.\n");
    let (linked, other) = source_and_destination(&case, local_linked);
    write_bytes(&linked.join("x"), &patterned_bytes(200_000));
    chmod(&linked.join("x"), 0o644);
    fs::hard_link(linked.join("x"), linked.join("y")).unwrap();
    assert_success(case.sync());
    let inode = |root: &Path, name: &str| fs::metadata(root.join(name)).unwrap().ino();
    assert_eq!(inode(&linked, "x"), inode(&linked, "y"));
    assert_ne!(inode(&other, "x"), inode(&other, "y"));
    (case, linked, other)
}

#[test]
fn metadata_changes_do_not_reach_other_hard_links() {
    for local_linked in [true, false] {
        let (case, linked, other) = hard_link_case(local_linked);
        chmod(&other.join("x"), 0o600);
        filetime::set_file_mtime(
            other.join("x"),
            filetime::FileTime::from_unix_time(1_000_000_000, 0),
        )
        .unwrap();
        let y = fs::metadata(linked.join("y")).unwrap();

        assert_success(case.sync_with_args(&["--exclude", "y"]));

        assert_eq!(mode(&linked.join("x")), 0o600);
        assert_eq!(
            fs::metadata(linked.join("x")).unwrap().mtime(),
            1_000_000_000
        );
        assert_eq!(
            fs::read(linked.join("x")).unwrap(),
            patterned_bytes(200_000)
        );
        let after = fs::metadata(linked.join("y")).unwrap();
        assert_eq!((after.mode(), after.mtime()), (y.mode(), y.mtime()));
        assert_eq!((after.ino(), after.nlink()), (y.ino(), 1));

        assert_success(case.sync());
        assert_eq!(mode(&other.join("y")), 0o644);
        assert_in_sync(&case);
    }
}

#[test]
fn hard_links_can_change_metadata_together() {
    for local_linked in [true, false] {
        for modes in [[0o600, 0o600], [0o600, 0o640]] {
            let (case, linked, other) = hard_link_case(local_linked);
            for (name, mode) in ["x", "y"].iter().zip(modes) {
                chmod(&other.join(name), mode);
            }

            assert_success(case.sync());

            assert_eq!([mode(&linked.join("x")), mode(&linked.join("y"))], modes);
            assert_in_sync(&case);
        }
    }
}

#[test]
fn hard_link_copies_respect_the_staging_limit() {
    for local_linked in [true, false] {
        let (case, linked, other) = hard_link_case(local_linked);
        for name in ["x", "y"] {
            chmod(&other.join(name), 0o600);
        }

        // Either copy fits, but not both at once.
        let limit = ["--staging-limit", "300KiB"];
        let output = case.sync_with_args(&[&limit[..], &["--dry-run"]].concat());
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        assert_success(output);
        assert!(stdout.contains("Staging: 2 wave(s)"), "{}", stdout);
        assert_eq!(mode(&linked.join("x")), 0o644);

        assert_success(case.sync_with_args(&limit));
        assert_eq!(mode(&linked.join("x")), 0o600);
        assert_in_sync(&case);
    }
}

#[test]
fn read_only_directories_stay_read_only_while_their_entries_change() {
    for local_source in [true, false] {
        let case = SyncCase::new_with_rules("+.\n");
        let (source, destination) = source_and_destination(&case, local_source);
        let directories = |root: &Path| [root.join("dir/sub"), root.join("dir")];
        let edit = |edit: &dyn Fn(&Path)| {
            for directory in directories(&source).iter().rev() {
                chmod(directory, 0o755);
            }
            edit(&source.join("dir"));
            for directory in directories(&source) {
                chmod(&directory, 0o555);
            }
            assert_success(case.sync());
            for directory in directories(&destination) {
                assert_eq!(mode(&directory), 0o555);
            }
            assert_in_sync(&case);
        };
        fs::create_dir_all(source.join("dir/sub/old/empty")).unwrap();
        for name in ["sub/a.txt", "sub/b.txt", "c.txt", "sub/old/d.txt"] {
            write(&source.join("dir").join(name), name);
        }
        std::os::unix::fs::symlink("a.txt", source.join("dir/sub/link")).unwrap();
        edit(&|_| {});

        // Removals of a file, a symlink's metadata change, and a whole directory.
        let inode = |root: &Path| {
            fs::symlink_metadata(root.join("dir/sub/link"))
                .unwrap()
                .ino()
        };
        let link = inode(&destination);
        edit(&|dir| {
            fs::remove_file(dir.join("sub/a.txt")).unwrap();
            fs::remove_dir_all(dir.join("sub/old")).unwrap();
            filetime::set_symlink_file_times(
                dir.join("sub/link"),
                filetime::FileTime::from_unix_time(1_000_000_000, 0),
                filetime::FileTime::from_unix_time(1_000_000_000, 0),
            )
            .unwrap();
        });
        assert_eq!(inode(&destination), link);
        let metadata = fs::symlink_metadata(destination.join("dir/sub/link")).unwrap();
        assert_eq!(metadata.mtime(), 1_000_000_000);

        // Additions and replacements of every type.
        edit(&|dir| {
            fs::create_dir_all(dir.join("sub/new/nested")).unwrap();
            write(&dir.join("sub/new/nested/e.txt"), "e");
            std::os::unix::fs::symlink("new", dir.join("sub/new-link")).unwrap();
            fs::remove_file(dir.join("sub/b.txt")).unwrap();
            fs::create_dir(dir.join("sub/b.txt")).unwrap();
            write(&dir.join("sub/b.txt/f.txt"), "f");
        });
        edit(&|dir| {
            fs::remove_dir_all(dir.join("sub/new")).unwrap();
            write(&dir.join("sub/new"), "now a file");
            fs::remove_dir_all(dir.join("sub/b.txt")).unwrap();
            std::os::unix::fs::symlink("new", dir.join("sub/b.txt")).unwrap();
        });

        for root in [&source, &destination] {
            for directory in directories(root).iter().rev() {
                chmod(directory, 0o755);
            }
        }
    }
}

#[test]
fn restoring_a_conflicting_entry_keeps_the_directories_above_it() {
    for interactive in [false, true] {
        for (local_removed, restore) in [(true, true), (true, false), (false, true), (false, false)]
        {
            let case = SyncCase::new_with_rules("+.\n");
            let (removed, edited) = source_and_destination(&case, local_removed);
            fs::create_dir_all(edited.join("tree/sub/deeper")).unwrap();
            fs::create_dir(edited.join("tree/unrelated")).unwrap();
            chmod(&edited.join("tree/sub"), 0o750);
            write(&edited.join("tree/sub/deeper/file.txt"), "initial");
            write(&edited.join("tree/sub/other.txt"), "other");
            assert_success(case.sync());

            fs::remove_dir_all(removed.join("tree")).unwrap();
            write(&edited.join("tree/sub/deeper/file.txt"), "edited");
            // Update the side that removed the file, or remove it from the other one.
            let answer = if local_removed == restore { b"l" } else { b"r" };
            let resolve: (&str, &[u8]) = ("c = keep conflict", answer);
            let (succeeded, output) = if interactive {
                let select_sub: (&str, &[u8]) = ("▾ tree/", b"\t");
                let select_deeper: (&str, &[u8]) = ("tree/sub/", b"\t");
                let select_file: (&str, &[u8]) = ("tree/sub/deeper/", b"\t");
                let confirm: (&str, &[u8]) = ("y/g = proceed", b"y");
                interactive_sync(
                    &case,
                    &["--interactive"],
                    &[select_sub, select_deeper, select_file, resolve, confirm],
                )
            } else {
                let confirm: (&str, &[u8]) = ("Do you want to continue?", b"y");
                interactive_sync(&case, &[], &[resolve, confirm])
            };

            assert!(succeeded, "{}", output);
            assert_eq!(
                output.contains("Keeping directory tree/sub"),
                restore,
                "{}",
                output
            );
            assert_eq!(removed.join("tree").exists(), restore);
            if restore {
                assert_eq!(read(&removed.join("tree/sub/deeper/file.txt")), "edited");
                assert_eq!(mode(&removed.join("tree/sub")), 0o750);
                assert!(!edited.join("tree/unrelated").exists());
                assert!(!edited.join("tree/sub/other.txt").exists());
            }
            assert_in_sync(&case);
        }
    }
}

#[test]
fn restoring_a_conflicting_entry_undoes_the_replacement_of_its_directory() {
    for symlink in [false, true] {
        for local_replaced in [true, false] {
            for (interactive, answer) in [
                (false, "restore"),
                (false, "decline"),
                (false, "replace"),
                (true, "restore"),
                (true, "decline"),
                (true, "force"),
                (true, "decline force"),
                (true, "replace"),
            ] {
                let case = SyncCase::new_with_rules("+.\n");
                let (replaced, edited) = source_and_destination(&case, local_replaced);
                fs::create_dir_all(edited.join("tree/sub")).unwrap();
                chmod(&edited.join("tree"), 0o750);
                write(&edited.join("tree/sub/file.txt"), "initial");
                write(&edited.join("tree/other.txt"), "other");
                assert_success(case.sync());

                fs::remove_dir_all(replaced.join("tree")).unwrap();
                if symlink {
                    std::os::unix::fs::symlink("elsewhere", replaced.join("tree")).unwrap();
                } else {
                    write(&replaced.join("tree"), "a file");
                }
                write(&edited.join("tree/sub/file.txt"), "edited");
                let before = (tree(&case.local), tree(&case.remote));
                let restore = answer != "replace";
                // Update the side with the replacement, or the one with the directory.
                let key: &[u8] = if local_replaced == restore {
                    b"l"
                } else {
                    b"r"
                };
                let resolve: (&str, &[u8]) = ("c = keep conflict", key);
                let declines = answer.starts_with("decline");
                let last: &[u8] = if declines { b"n" } else { b"y" };
                let confirm = ("Do you want to continue?", last);
                let select_sub: (&str, &[u8]) = ("▾ tree/", b"\t");
                let select_file: (&str, &[u8]) = ("tree/sub/", b"\t");
                let accept: &[u8] = if answer.ends_with("force") {
                    b"f"
                } else {
                    b"y"
                };
                let proceed = ("y/g = proceed", accept);
                let (succeeded, output) = if !interactive {
                    interactive_sync(&case, &[], &[resolve, confirm])
                } else if restore {
                    // The plan changed after it was accepted, so it is confirmed again.
                    let answers = [select_sub, select_file, resolve, proceed, confirm];
                    interactive_sync(&case, &["--interactive"], &answers)
                } else {
                    interactive_sync(
                        &case,
                        &["--interactive"],
                        &[select_sub, select_file, resolve, proceed],
                    )
                };

                let notice = format!(
                    "Keeping directory tree and discarding the {} that replaced it",
                    if symlink { "symlink" } else { "file" }
                );
                assert_eq!(output.contains(&notice), restore, "{}", output);
                if declines {
                    assert_eq!((tree(&case.local), tree(&case.remote)), before);
                    continue;
                }
                assert!(succeeded, "{}", output);
                assert_eq!(replaced.join("tree/sub/file.txt").exists(), restore);
                if restore {
                    assert_eq!(read(&replaced.join("tree/sub/file.txt")), "edited");
                    assert_eq!(mode(&replaced.join("tree")), 0o750);
                    assert!(!edited.join("tree/other.txt").exists());
                }
                assert_in_sync(&case);
            }
        }
    }
}

/// Synchronize through a server command that runs `script`, which can use `$duet`.
fn sync_through_script(script: &str) -> (SyncCase, Output, Duration) {
    let case = SyncCase::new();
    write(&case.local.join("a.txt"), "from local");
    use_server_script(&case, script);
    let start = Instant::now();
    let output = Command::new(duet_bin())
        .arg("--profile-file")
        .arg(&case.profile)
        .arg("-b")
        .env("NO_COLOR", "1")
        .env("HOME", &case.home)
        .env("DUET_STARTUP_TIMEOUT_MS", "5000")
        .output()
        .unwrap();
    (case, output, start.elapsed())
}

fn use_server_script(case: &SyncCase, script: &str) {
    let command = case.home.join("server.sh");
    let duet = duet_bin();
    write(
        &command,
        &format!("#!/bin/sh\nduet={}\n{script}\n", duet.display()),
    );
    fs::set_permissions(&command, fs::Permissions::from_mode(0o755)).unwrap();
    let profile = read(&case.profile);
    let remote = |command: &Path| format!("\n{} ", command.display());
    write(
        &case.profile,
        &profile.replace(&remote(&duet), &remote(&command)),
    );
}

#[test]
fn server_commands_can_be_scripts() {
    let (case, output, _) = sync_through_script(r#"echo "stderr is fine" >&2; exec "$duet" "$@""#);
    assert_success(output);
    assert_eq!(read(&case.remote.join("a.txt")), "from local");
}

#[test]
fn output_of_shell_startup_files_is_reported_without_waiting() {
    for script in [
        r#"echo "Welcome to the cluster"; exec "$duet" "$@""#,
        // Nothing ever closes the connection.
        r#"echo "Welcome to the cluster"; sleep 60"#,
    ] {
        let (case, output, elapsed) = sync_through_script(script);
        assert!(!output.status.success());
        let output = combined_output(&output);
        assert!(output.contains("Welcome to the cluster"), "{}", output);
        assert!(output.contains(".bashrc"), "{}", output);
        assert!(elapsed < Duration::from_secs(4), "{:?}", elapsed);
        assert!(!case.remote.join("a.txt").exists());
    }
}

#[test]
fn servers_that_never_answer_time_out_and_are_stopped() {
    let (case, output, elapsed) = sync_through_script(r#"sleep 60 & echo $! >"$0.pid"; wait"#);
    assert!(!output.status.success());
    let output = combined_output(&output);
    assert!(output.contains("within 5 seconds"), "{}", output);
    assert!(output.contains("DUET_STARTUP_TIMEOUT_MS"), "{}", output);
    assert!(elapsed < Duration::from_secs(30), "{:?}", elapsed);

    let child: i32 = read(&case.home.join("server.sh.pid"))
        .trim()
        .parse()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    // Its new parent may take a moment to reap it.
    while unsafe { libc::kill(child, 0) } == 0 {
        assert!(Instant::now() < deadline, "process {} is running", child);
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn other_protocol_versions_are_refused() {
    let (case, output, elapsed) =
        sync_through_script(r"printf 'DUETRPC\000\002\000\000\000'; sleep 60");
    assert!(!output.status.success());
    let output = combined_output(&output);
    assert!(output.contains("speaks version 2"), "{}", output);
    assert!(output.contains("needs version 6"), "{}", output);
    assert!(elapsed < Duration::from_secs(4), "{:?}", elapsed);
    assert!(!case.remote.join("a.txt").exists());
}

#[test]
fn servers_refuse_clients_that_do_not_speak_the_protocol() {
    let home = tempfile::tempdir().unwrap();
    let mut server = Command::new(duet_bin())
        .arg("--server")
        .env("HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = server.stdin.take().unwrap();
    // This is how releases before protocol 3 started. They wait for an answer.
    stdin.write_all(b"\x07\0\0\0set_base").unwrap();
    let output = server.wait_with_output().unwrap();
    drop(stdin);

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("does not speak protocol 6"), "{}", stderr);
    // The log names synchronized files.
    let log = home.path().join(".config/duet/remote.log");
    assert_eq!(fs::metadata(log).unwrap().mode() & 0o7777, 0o600);
}

#[test]
fn a_server_that_ignores_the_exclusions_is_refused() {
    let case = SyncCase::new_with_rules("+.\n-private\n");
    write(&case.local.join("a.txt"), "from local");
    fs::create_dir(case.remote.join("private")).unwrap();
    write(&case.remote.join("private/keys"), "from remote");
    use_server_script(&case, r#"cat <"$0.out" & exec cat >"$0.in""#);
    let pipe = |name: &str| {
        let path = case.home.join(name);
        assert!(Command::new("mkfifo")
            .arg(&path)
            .status()
            .unwrap()
            .success());
        path
    };
    let (requests, responses) = (pipe("server.sh.in"), pipe("server.sh.out"));
    let mut server = Command::new(duet_bin());
    server
        .arg("--server")
        .env("HOME", &case.home)
        .stdin(Stdio::piped());
    // Runs a real server, but never lets it know what the profile excludes.
    let relay = std::thread::spawn(move || {
        let mut requests = fs::File::open(requests).unwrap();
        server.stdout(fs::OpenOptions::new().write(true).open(responses).unwrap());
        let mut child = server.spawn().unwrap();
        drop(server);
        let mut stdin = child.stdin.take().unwrap();
        let mut hidden = false;
        let mut buffer = [0; 64 * 1024];
        loop {
            let length = requests.read(&mut buffer).unwrap();
            if length == 0 {
                break;
            }
            let request = &mut buffer[..length];
            let rule = request.windows(7).position(|bytes| bytes == b"private");
            if let Some(start) = rule {
                request[start..start + 7].copy_from_slice(b"nothing");
                hidden = true;
            }
            if stdin.write_all(request).is_err() {
                break;
            }
        }
        drop(stdin);
        child.wait().unwrap();
        hidden
    });

    let output = case.sync();

    assert!(relay.join().unwrap());
    assert!(!output.status.success());
    let output = combined_output(&output);
    assert!(output.contains("invalid changes"), "{}", output);
    assert!(output.contains("outside the scope"), "{}", output);
    assert!(!case.local.join("private").exists());
    assert!(!case.remote.join("a.txt").exists());
}

#[test]
fn excluded_files_that_only_one_snapshot_lists_are_not_removed() {
    let case = SyncCase::new_with_rules("+.\n-private\n");
    write(&case.local.join("a.txt"), "initial");
    assert_success(case.sync());
    // As if the rule had not been there yet when one side recorded this file.
    let snapshots = [
        (case.local.clone(), case.profile.with_extension("snp")),
        (case.remote.clone(), remote_state_file(&case)),
    ];
    for (root, _) in &snapshots {
        write(&root.join("private"), "contents");
    }
    for listing in 0..2 {
        for (index, (root, state)) in snapshots.iter().enumerate() {
            let files: &[&str] = if index == listing {
                &["a.txt", "private"]
            } else {
                &["a.txt"]
            };
            write_v2_file_state(state, root, files);
        }
        let contents = format!("edit {}", listing);
        write(&case.local.join("a.txt"), &contents);

        assert_success(case.sync());

        for (root, _) in &snapshots {
            assert_eq!(read(&root.join("a.txt")), contents);
            assert_eq!(read(&root.join("private")), "contents");
        }
    }
}

#[test]
fn files_that_become_excluded_leave_both_snapshots() {
    let case = SyncCase::new_with_rules("+.\n");
    let included = fs::read_to_string(&case.profile).unwrap();
    let excluded = included.replace("+.\n", "+.\n-private\n");
    write(&case.local.join("a.txt"), "contents");
    write(&case.local.join("private"), "contents");
    assert_success(case.sync());
    let snapshots = || states(&case).map(|state| fs::read(state).unwrap());
    let lists_private = || {
        snapshots().map(|snapshot| {
            snapshot
                .windows("private".len())
                .any(|bytes| bytes == b"private")
        })
    };
    assert_eq!(lists_private(), [true, true]);

    // Leaving a file out of one sync does not forget it.
    write(&case.local.join("a.txt"), "edited");
    assert_success(case.sync_with_args(&["--exclude", "private"]));
    assert_eq!(lists_private(), [true, true]);
    let generation = paired_headers(&case)[0].generation;
    let listing = snapshots();

    write(&case.profile, &excluded);
    // One side may already have saved its snapshot, before the other could.
    for listed in [&[0, 1][..], &[0], &[1]] {
        let list = || {
            for &side in listed {
                fs::write(&states(&case)[side], &listing[side]).unwrap();
            }
        };
        list();
        assert_success(case.sync());
        assert_eq!(lists_private(), [false, false], "{:?}", listed);
        assert_eq!(paired_headers(&case)[0].generation, generation);

        // A file that is not synchronized anymore does not count as one that is left.
        for (deleted, side) in [(&case.local, "remote"), (&case.remote, "local")] {
            list();
            fs::rename(deleted.join("a.txt"), deleted.join("../a.txt")).unwrap();
            let reason = format!("delete everything it tracks on the {} side", side);
            assert_refused(case.sync(), &reason);
            fs::rename(deleted.join("../a.txt"), deleted.join("a.txt")).unwrap();
        }
        for root in [&case.local, &case.remote] {
            assert_eq!(read(&root.join("a.txt")), "edited");
            assert_eq!(read(&root.join("private")), "contents");
        }
        assert_success(case.sync());
    }

    write(&case.profile, &included);
    assert_success(case.sync());
    assert_eq!(lists_private(), [true, true]);
    write(&case.remote.join("private"), "edited remotely");
    assert_success(case.sync());
    assert_eq!(read(&case.local.join("private")), "edited remotely");

    // Excluding a previously tracked file still drops it from both snapshots even if the
    // user skips every remaining active change in interactive mode.
    let gen_before_skip = paired_headers(&case)[0].generation;
    write(&case.profile, &excluded);
    write(&case.local.join("a.txt"), "skipped edit");
    let (ok, output) = interactive_sync(
        &case,
        &["-i"],
        &[("x = skip", b"x"), ("y/g = proceed", b"y")],
    );
    assert!(ok, "{}", output);
    assert_eq!(lists_private(), [false, false]);
    assert_eq!(paired_headers(&case)[0].generation, gen_before_skip);
    assert_eq!(read(&case.remote.join("a.txt")), "edited");
    // Deleting one copy of `private` and re-including it rediscovers the surviving copy
    // rather than propagating a deletion.
    fs::remove_file(case.local.join("private")).unwrap();
    write(&case.profile, &included);
    assert_success(case.sync());
    assert_eq!(read(&case.local.join("private")), "edited remotely");
    assert_eq!(read(&case.remote.join("a.txt")), "skipped edit");
}

#[test]
fn names_in_errors_do_not_control_the_terminal() {
    let case = SyncCase::new_with_rules("+.\n");
    let name = "bad\x1b[2J\nname";
    for root in [&case.local, &case.remote] {
        let socket = root.join(name);
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        for args in [&["--dry-run"][..], &[]] {
            let output = case.sync_with_args(args);
            let text = combined_output(&output);
            assert!(!text.contains("\x1b[2J"), "{:?}", text);
            assert_refused(output, "bad\\u{1b}[2J\\nname");
        }
        fs::remove_file(&socket).unwrap();
    }
}

#[test]
fn cli_errors_are_readable_and_hide_rust_boilerplate_unless_backtrace_enabled() {
    let case = SyncCase::new_with_rules("+.\n");
    for (is_local, root) in [(true, &case.local), (false, &case.remote)] {
        let socket = root.join("admin.sock");
        let _listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();

        for backtrace in [None, Some("0")] {
            let mut cmd = case.command(&["-b"]);
            match backtrace {
                Some(val) => {
                    cmd.env("RUST_BACKTRACE", val);
                }
                None => {
                    cmd.env_remove("RUST_BACKTRACE");
                }
            }
            let output = cmd.output().unwrap();
            assert_eq!(output.status.code(), Some(1));
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.starts_with("Error: "), "{}", stderr);
            assert!(
                stderr.contains("unsupported special file (Unix socket)"),
                "{}",
                stderr
            );
            assert!(
                stderr.contains(&socket.display().to_string()),
                "expected full socket path in stderr: {}",
                stderr
            );
            assert!(!stderr.contains("\\n"), "{}", stderr);
            assert!(stderr.contains("\nHint: "), "{}", stderr);
            assert!(stderr.contains("\n  --exclude admin.sock"), "{}", stderr);
            assert!(!stderr.contains("Location:"), "{}", stderr);
            assert!(!stderr.contains("RUST_BACKTRACE"), "{}", stderr);
            assert!(!stderr.contains("\n   0:"), "{}", stderr);
        }

        let debug = case
            .command(&["-b"])
            .env("RUST_BACKTRACE", "1")
            .output()
            .unwrap();
        assert_eq!(debug.status.code(), Some(1));
        let debug_stderr = String::from_utf8_lossy(&debug.stderr);
        assert!(debug_stderr.contains("Location:"), "{}", debug_stderr);
        if is_local {
            assert!(
                debug_stderr.contains("src/scan/mod.rs"),
                "expected original scanner location in debug output: {}",
                debug_stderr
            );
        }
        assert!(
            debug_stderr.contains("\nHint: "),
            "expected advice in debug output: {}",
            debug_stderr
        );
        assert!(
            debug_stderr.contains("\n  --exclude admin.sock"),
            "{}",
            debug_stderr
        );

        fs::remove_file(&socket).unwrap();
    }
}

#[test]
fn depth_flag_summarizes_display_without_limiting_sync() {
    let case = SyncCase::new_with_rules("+.\n");
    fs::create_dir_all(case.local.join("Projects/iPad/src")).unwrap();
    fs::create_dir_all(case.local.join("Notes")).unwrap();
    write(&case.local.join("Projects/iPad/src/a.rs"), "aaaa");
    write(&case.local.join("Projects/iPad/src/b.rs"), "bbbbbbbb");
    write(&case.local.join("Notes/todo.md"), "todo");

    // -n -d 0 produces a single total summary line.
    let d0 = case.sync_with_args(&["-n", "-d", "0"]);
    let d0_text = combined_output(&d0);
    assert_success(d0);
    assert!(d0_text.contains("./ (7 changes: 7 +)"), "{}", d0_text);
    assert!(!d0_text.contains("a.rs"), "{}", d0_text);

    // -n -d 2 shows Notes/todo.md directly and rolls up Projects/iPad/.
    let d2 = case.sync_with_args(&["-n", "-d", "2"]);
    let d2_text = combined_output(&d2);
    assert_success(d2);
    assert!(d2_text.contains("Notes/todo.md"), "{}", d2_text);
    assert!(
        d2_text.contains("Projects/iPad/ (4 changes: 4 +)"),
        "{}",
        d2_text
    );
    assert!(!d2_text.contains("a.rs"), "{}", d2_text);

    // Restricted -n -d 1 on Projects counts depth relative to Projects.
    let rel1 = case.sync_with_args(&["-n", "-d", "1", "Projects"]);
    let rel1_text = combined_output(&rel1);
    assert_success(rel1);
    assert!(
        rel1_text.contains("Projects/iPad/ (4 changes: 4 +)"),
        "{}",
        rel1_text
    );
    assert!(!rel1_text.contains("Notes"), "{}", rel1_text);

    // -b -d 1 still synchronizes all deeper files even though output is rolled up.
    let sync = case.sync_with_args(&["-d", "1"]);
    let sync_text = combined_output(&sync);
    assert_success(sync);
    assert!(
        sync_text.contains("Projects/ (5 changes: 5 +)"),
        "{}",
        sync_text
    );
    assert!(
        sync_text.contains("Notes/ (2 changes: 2 +)"),
        "{}",
        sync_text
    );
    assert_eq!(read(&case.remote.join("Projects/iPad/src/a.rs")), "aaaa");
    assert_eq!(
        read(&case.remote.join("Projects/iPad/src/b.rs")),
        "bbbbbbbb"
    );
    assert_eq!(read(&case.remote.join("Notes/todo.md")), "todo");

    // -d 0 on an unchanged tree still prints the single 0-changes summary line in both -n and sync modes.
    let empty_dry = case.sync_with_args(&["-n", "-d", "0"]);
    let empty_dry_text = combined_output(&empty_dry);
    assert_success(empty_dry);
    assert!(
        empty_dry_text.contains("./ (0 changes)"),
        "{}",
        empty_dry_text
    );
    assert!(
        empty_dry_text.contains("Dry run completed: no changes detected"),
        "{}",
        empty_dry_text
    );

    let empty_sync = case.sync_with_args(&["-d", "0"]);
    let empty_sync_text = combined_output(&empty_sync);
    assert_success(empty_sync);
    assert!(
        empty_sync_text.contains("./ (0 changes)"),
        "{}",
        empty_sync_text
    );
    assert!(
        empty_sync_text.contains("No changes detected"),
        "{}",
        empty_sync_text
    );

    // Identical-only changes at -n -d 0 without -v show 0 visible changes plus the skipped-identical note.
    let identical_time = filetime::FileTime::from_unix_time(1_700_000_123, 0);
    write(&case.local.join("Notes/todo.md"), "same update");
    write(&case.remote.join("Notes/todo.md"), "same update");
    filetime::set_file_mtime(case.local.join("Notes/todo.md"), identical_time).unwrap();
    filetime::set_file_mtime(case.remote.join("Notes/todo.md"), identical_time).unwrap();
    let ident_dry = case.sync_with_args(&["-n", "-d", "0"]);
    let ident_dry_text = combined_output(&ident_dry);
    assert_success(ident_dry);
    assert!(
        ident_dry_text.contains("./ (0 changes)"),
        "{}",
        ident_dry_text
    );
    assert!(
        ident_dry_text.contains("Skipped 1 identical changes"),
        "{}",
        ident_dry_text
    );

    // Sync identical change to return to a clean baseline.
    assert_success(case.sync());

    // Restricted -n -d 0 on a single modified file does not add a trailing slash.
    write(&case.local.join("Notes/todo.md"), "local edit only");
    let single_file = case.sync_with_args(&["-n", "-d", "0", "Notes/todo.md"]);
    let single_file_text = combined_output(&single_file);
    assert_success(single_file);
    assert!(
        single_file_text.contains("Notes/todo.md (1 change: 1 M)")
            && !single_file_text.contains("Notes/todo.md/"),
        "{}",
        single_file_text
    );

    // Conflicts are rolled up with * <===> * and still abort batch mode.
    write(
        &case.remote.join("Notes/todo.md"),
        "remote conflicting edit",
    );
    let conflict = case.sync_with_args(&["-d", "1"]);
    let conflict_text = combined_output(&conflict);
    assert_eq!(conflict.status.code(), Some(1), "{}", conflict_text);
    assert!(
        conflict_text.contains("* <===> *") && conflict_text.contains("Notes/ (1 change: 1 !)"),
        "{}",
        conflict_text
    );
    assert!(
        conflict_text.contains("1 conflicts found"),
        "{}",
        conflict_text
    );

    // Resolve the conflict back to matching state before testing bulk deletion.
    write(&case.local.join("Notes/todo.md"), "resolved");
    write(&case.remote.join("Notes/todo.md"), "resolved");
    filetime::set_file_mtime(case.local.join("Notes/todo.md"), identical_time).unwrap();
    filetime::set_file_mtime(case.remote.join("Notes/todo.md"), identical_time).unwrap();
    assert_success(case.sync());

    // Deleting everything tracked in scope is still blocked by the bulk-deletion guard under -d 0.
    fs::remove_dir_all(case.local.join("Projects")).unwrap();
    fs::remove_dir_all(case.local.join("Notes")).unwrap();
    let bulk_del = case.sync_with_args(&["-d", "0"]);
    let bulk_del_text = combined_output(&bulk_del);
    assert_eq!(bulk_del.status.code(), Some(1), "{}", bulk_del_text);
    assert!(
        bulk_del_text.contains("./ (7 changes: 7 -)"),
        "{}",
        bulk_del_text
    );
    assert!(
        bulk_del_text.contains("--allow-bulk-delete"),
        "{}",
        bulk_del_text
    );
    assert!(case.remote.join("Notes/todo.md").exists());
}

#[test]
fn changes_subcommand_supports_depth_with_empty_and_explicit_statefile() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("home");
    let config = home.join(".config").join("duet");
    let local = temp.path().join("local");
    let remote = temp.path().join("remote");

    fs::create_dir_all(&config).unwrap();
    fs::create_dir_all(local.join("dir/sub")).unwrap();
    fs::create_dir_all(&remote).unwrap();
    write(&local.join("dir/sub/a.txt"), "hello");
    fs::write(
        config.join("work.prf"),
        format!(
            "{}\n{} {}\n+.\n[staging]\nreserve = 0%\n",
            local.display(),
            duet_bin().display(),
            remote.display()
        ),
    )
    .unwrap();

    // Establish initial snapshot.
    let sync = Command::new(duet_bin())
        .args(["work", "-b"])
        .env("HOME", &home)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_success(sync);

    // _changes -d 0 on an unchanged tree prints ./ (0 changes).
    let unchanged = Command::new(duet_bin())
        .args(["_changes", "-d", "0", "work"])
        .env("HOME", &home)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let unchanged_text = combined_output(&unchanged);
    assert_success(unchanged);
    assert!(
        unchanged_text.contains("./ (0 changes)"),
        "{}",
        unchanged_text
    );

    // Copy statefile to an explicit path, add deeper files, and run _changes -d 1 with explicit statefile.
    let statefile = config.join("work.snp");
    let explicit_state = temp.path().join("explicit-state.snp");
    fs::copy(&statefile, &explicit_state).unwrap();

    write(&local.join("dir/sub/b.txt"), "world");
    write(&local.join("top.txt"), "top");

    let rolled = Command::new(duet_bin())
        .args([
            "_changes",
            "-d",
            "1",
            "work",
            explicit_state.to_str().unwrap(),
        ])
        .env("HOME", &home)
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    let rolled_text = combined_output(&rolled);
    assert_success(rolled);
    assert!(
        rolled_text.contains("dir/ (1 change: 1 +)"),
        "{}",
        rolled_text
    );
    assert!(rolled_text.contains("top.txt"), "{}", rolled_text);
    assert!(!rolled_text.contains("b.txt"), "{}", rolled_text);
}

#[test]
fn interactive_tree_folding_starts_at_depth_expands_and_bulk_resolves_conflicts() {
    let case = SyncCase::new_with_rules("+.\n");
    fs::create_dir_all(case.local.join("Notes")).unwrap();
    fs::create_dir_all(case.local.join("Projects/iPad")).unwrap();
    fs::create_dir_all(case.local.join("Projects/Mac")).unwrap();
    write(&case.local.join("Notes/todo.md"), "init");
    write(&case.local.join("Projects/iPad/a.rs"), "init-a");
    write(&case.local.join("Projects/iPad/b.rs"), "init-b");
    write(&case.local.join("Projects/Mac/c.rs"), "init-c");
    assert_success(case.sync());

    // Create two conflicts under Projects/iPad and a normal edit under Notes.
    write(&case.local.join("Notes/todo.md"), "updated-note");
    write(&case.local.join("Projects/iPad/a.rs"), "local-a");
    write(&case.remote.join("Projects/iPad/a.rs"), "remote-a");
    write(&case.local.join("Projects/iPad/b.rs"), "local-b");
    write(&case.remote.join("Projects/iPad/b.rs"), "remote-b");

    // Start folded at depth 1: Notes/ and Projects/ are collapsed.
    // 1. Tab jumps to collapsed Projects/ (2 conflicts).
    // 2. Space expands Projects/ to show collapsed iPad/.
    // 3. Tab lands on collapsed iPad/.
    // 4. 'r' bulk-resolves both conflicts under iPad/ to update remote (keep local).
    // 5. 'y' proceeds and synchronizes everything.
    let answers: &[(&str, &[u8])] = &[
        ("▸ Projects/", b"\t"),
        ("c = keep all conflicts", b" "),
        ("▸ iPad/", b"\t"),
        ("iPad/  (2 changes", b"r"),
        ("y/g = proceed", b"y"),
    ];
    let (succeeded, output) = interactive_sync(&case, &["-i", "-d", "1"], answers);
    assert!(succeeded, "{}", output);
    assert_eq!(read(&case.remote.join("Notes/todo.md")), "updated-note");
    assert_eq!(read(&case.remote.join("Projects/iPad/a.rs")), "local-a");
    assert_eq!(read(&case.remote.join("Projects/iPad/b.rs")), "local-b");
    assert_in_sync(&case);
}

#[test]
fn interactive_depth_zero_shows_full_plan_when_restoring_directory_discards_replacement() {
    let case = SyncCase::new_with_rules("+.\n");
    fs::create_dir_all(case.local.join("tree/sub")).unwrap();
    write(&case.local.join("tree/sub/file.txt"), "initial");
    assert_success(case.sync());

    // Remote replaces `tree` directory with a file, while local edits `tree/sub/file.txt`.
    fs::remove_dir_all(case.remote.join("tree")).unwrap();
    write(&case.remote.join("tree"), "replacement file");
    write(&case.local.join("tree/sub/file.txt"), "edited");

    // Start folded at depth 0, bulk-resolve to update remote (keeping local's edited file),
    // accept with 'y', and verify the full revised plan (not folded) is printed before confirming.
    let answers: &[(&str, &[u8])] = &[
        ("▸ ./ (", b"r"),
        ("y/g = proceed", b"y"),
        ("Do you want to continue?", b"y"),
    ];
    let (succeeded, output) = interactive_sync(&case, &["-i", "-d", "0"], answers);
    assert!(succeeded, "{}", output);
    let warning = "Keeping directory tree and discarding the file that replaced it";
    let warning_pos = output.find(warning).expect("discard warning");
    let confirm_pos = output[warning_pos..]
        .find("Do you want to continue?")
        .expect("confirmation prompt after discard warning")
        + warning_pos;
    let revised_plan = &output[warning_pos..confirm_pos];
    assert!(
        revised_plan.contains("tree/sub/file.txt"),
        "expected full revised plan between discard warning and confirmation prompt: {}",
        revised_plan
    );
    assert_eq!(read(&case.remote.join("tree/sub/file.txt")), "edited");
    assert_in_sync(&case);
}

#[test]
fn interactive_skip_leaves_skipped_files_and_conflicts_unsynchronized() {
    let case = SyncCase::new_with_rules("+.\n");
    write(&case.local.join("keep.txt"), "init");
    write(&case.local.join("skip_me.txt"), "init");
    write(&case.local.join("conflict.txt"), "init");
    assert_success(case.sync());

    write(&case.local.join("keep.txt"), "synced-edit");
    write(&case.local.join("skip_me.txt"), "skipped-edit");
    write(&case.local.join("conflict.txt"), "local-conflict");
    write(&case.remote.join("conflict.txt"), "remote-conflict");

    // Alphabetical order: conflict.txt (0), keep.txt (1), skip_me.txt (2).
    // 1. Skip conflict.txt with 'x' (advances to keep.txt).
    // 2. Move down to skip_me.txt with 'j'.
    // 3. Skip skip_me.txt with 'x'.
    // 4. Proceed with 'y' (no unresolved conflicts left).
    let answers: &[(&str, &[u8])] = &[
        ("x = skip", b"x"),
        ("y/g = proceed", b"j"),
        ("skip_me.txt", b"x"),
        ("[skipped]", b"y"),
    ];
    let (succeeded, output) = interactive_sync(&case, &["-i"], answers);
    assert!(succeeded, "{}", output);
    assert!(
        output.contains("Skipped 2 entries (marked skipped)"),
        "{}",
        output
    );

    // keep.txt synchronized, while both skipped entries remain untouched on both sides.
    assert_eq!(read(&case.remote.join("keep.txt")), "synced-edit");
    assert_eq!(read(&case.local.join("skip_me.txt")), "skipped-edit");
    assert_eq!(read(&case.remote.join("skip_me.txt")), "init");
    assert_eq!(read(&case.local.join("conflict.txt")), "local-conflict");
    assert_eq!(read(&case.remote.join("conflict.txt")), "remote-conflict");

    // A subsequent dry run still sees both skipped changes (snapshots stayed consistent).
    let dry = case.sync_with_args(&["-n"]);
    let dry_text = combined_output(&dry);
    assert_success(dry);
    assert!(dry_text.contains("skip_me.txt"), "{}", dry_text);
    assert!(dry_text.contains("conflict.txt"), "{}", dry_text);
    assert!(!dry_text.contains("keep.txt"), "{}", dry_text);

    // Skipping all remaining entries and proceeding applies nothing cleanly.
    let skip_all_answers: &[(&str, &[u8])] = &[("▸ ./ (", b"x"), ("y/g = proceed", b"y")];
    let (all_ok, all_output) = interactive_sync(&case, &["-i", "-d", "0"], skip_all_answers);
    assert!(all_ok, "{}", all_output);
    assert!(all_output.contains("No changes applied"), "{}", all_output);
    assert_eq!(read(&case.remote.join("skip_me.txt")), "init");
    assert_eq!(read(&case.remote.join("conflict.txt")), "remote-conflict");
}

#[test]
fn interactive_subtree_skip_also_skips_hidden_identical_entries_and_propagates_dependencies() {
    // 1. Subtree skip must not advance hidden identical entries in either snapshot.
    let case = SyncCase::new_with_rules("+.\n");
    fs::create_dir_all(case.local.join("dir")).unwrap();
    write(&case.local.join("dir/a.txt"), "init");
    write(&case.local.join("dir/b.txt"), "init");
    write(&case.local.join("other.txt"), "init");
    assert_success(case.sync());

    let identical_time = filetime::FileTime::from_unix_time(1_700_000_234, 0);
    write(&case.local.join("dir/a.txt"), "local-edit");
    write(&case.local.join("dir/b.txt"), "same-edit");
    write(&case.remote.join("dir/b.txt"), "same-edit");
    filetime::set_file_mtime(case.local.join("dir/b.txt"), identical_time).unwrap();
    filetime::set_file_mtime(case.remote.join("dir/b.txt"), identical_time).unwrap();
    write(&case.local.join("other.txt"), "synced-other");

    // Folded at depth 1 (non-verbose): `▸ dir/` hides identical `dir/b.txt`.
    // Skip `dir/` with `x` and proceed with `y`.
    let (ok, output) = interactive_sync(
        &case,
        &["-i", "-d", "1"],
        &[("▸ dir/", b"x"), ("y/g = proceed", b"y")],
    );
    assert!(ok, "{}", output);
    assert_eq!(read(&case.remote.join("other.txt")), "synced-other");
    assert_eq!(read(&case.remote.join("dir/a.txt")), "init");

    // Verbose dry run must still see BOTH `dir/a.txt` AND identical `dir/b.txt`
    // (confirming neither snapshot advanced for `dir/b.txt`).
    let dry = case.sync_with_args(&["-n", "-v"]);
    let dry_text = combined_output(&dry);
    assert_success(dry);
    assert!(dry_text.contains("dir/a.txt"), "{}", dry_text);
    assert!(
        dry_text.contains("--I--") && dry_text.contains("dir/b.txt"),
        "expected hidden identical entry to remain unapplied in snapshots:\n{}",
        dry_text
    );

    // 2. Transitive structural dependency propagation: locally replace/remove `tree` while
    // remote edits `tree/old` and adds `tree/new`, plus an independent file change.
    for replace_with_file in [true, false] {
        let case = SyncCase::new_with_rules("+.\n");
        fs::create_dir_all(case.local.join("tree")).unwrap();
        write(&case.local.join("tree/old.txt"), "init");
        write(&case.local.join("independent.txt"), "init");
        assert_success(case.sync());

        fs::remove_dir_all(case.local.join("tree")).unwrap();
        if replace_with_file {
            write(&case.local.join("tree"), "now a file");
        }
        write(&case.remote.join("tree/old.txt"), "remote-edit");
        write(&case.remote.join("tree/new.txt"), "remote-new");
        write(&case.local.join("independent.txt"), "synced-independent");

        // Tab stops on `▾ tree/` first, then on the conflict leaf `tree/old.txt`; `x` skips it and `y` proceeds.
        let (ok, output) = interactive_sync(
            &case,
            &["-i"],
            &[
                ("next/previous conflict", b"\t"),
                ("c = keep all conflicts", b"\t"),
                ("c = keep conflict", b"x"),
                ("y/g = proceed", b"y"),
            ],
        );
        assert!(ok, "replace_with_file={}: {}", replace_with_file, output);
        assert!(
            output
                .contains("Skipping tree because it is structurally dependent on a skipped change"),
            "{}",
            output
        );
        assert!(
            output.contains(
                "Skipping tree/new.txt because it is structurally dependent on a skipped change"
            ),
            "{}",
            output
        );
        assert_eq!(
            read(&case.remote.join("independent.txt")),
            "synced-independent"
        );
        if replace_with_file {
            assert_eq!(read(&case.local.join("tree")), "now a file");
        } else {
            assert!(
                !case.local.join("tree").exists(),
                "local deleted directory must not be implicitly recreated"
            );
        }
        assert_eq!(read(&case.remote.join("tree/old.txt")), "remote-edit");
        assert_eq!(read(&case.remote.join("tree/new.txt")), "remote-new");
    }
}
