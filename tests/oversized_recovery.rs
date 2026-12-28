use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use blake2_rfc::blake2b::Blake2b;
use tempfile::TempDir;

const OPERATIONS: usize = 4_300;
const DONE: usize = 4_250;
const OUTPUT_LIMIT: usize = 128 * 1024;

struct RecoveryCase {
    temp: TempDir,
    home: PathBuf,
    local: PathBuf,
    remote: PathBuf,
    state: PathBuf,
    remote_state: PathBuf,
}

impl RecoveryCase {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        let config = home.join(".config/duet");
        let local = temp.path().join("local");
        let remote = temp.path().join("remote");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir(&local).unwrap();
        fs::create_dir(&remote).unwrap();
        fs::write(local.join("kept.txt"), b"synchronized contents\n").unwrap();
        fs::write(
            config.join("oversized.prf"),
            format!(
                "{}\n{} {}\n+kept.txt\n[staging]\nreserve = 0%\n",
                local.display(),
                env!("CARGO_BIN_EXE_duet"),
                remote.display(),
            ),
        )
        .unwrap();
        let mut case = Self {
            temp,
            home,
            local,
            remote,
            state: config.join("oversized.snp"),
            remote_state: PathBuf::new(),
        };
        assert_success(&case.command(&["oversized", "-b"]));
        let remote_states: Vec<_> = fs::read_dir(config.join("remotes"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            // The state's lock file sits next to it.
            .filter(|path| !path.file_name().unwrap().to_string_lossy().starts_with('.'))
            .collect();
        assert_eq!(remote_states.len(), 1);
        case.remote_state = remote_states.into_iter().next().unwrap();
        case
    }

    fn command(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_duet"))
            .args(args)
            .current_dir(self.temp.path())
            .env("HOME", &self.home)
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    /// The state file and root of one side.
    fn side(&self, remote: bool) -> (&Path, &Path) {
        if remote {
            (&self.remote_state, &self.remote)
        } else {
            (&self.state, &self.local)
        }
    }

    fn recover(&self, remote: bool, clear: bool) -> Output {
        let mut args = vec!["recover"];
        if remote {
            args.push("--remote");
        }
        if clear {
            args.extend(["--clear", "--yes"]);
        }
        args.push("oversized");
        self.command(&args)
    }
}

fn marker_path(state: &Path) -> PathBuf {
    state.with_file_name(format!(
        ".{}.duet-apply",
        state.file_name().unwrap().to_str().unwrap()
    ))
}

fn assert_success(output: &Output) {
    assert!(
        output.status.success(),
        "expected success\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

fn output_text(output: &Output) -> String {
    assert!(output.stdout.len() + output.stderr.len() < OUTPUT_LIMIT);
    let text = [&output.stdout[..], &output.stderr].concat();
    String::from_utf8(text).unwrap()
}

/// Names as a journal has them.
fn quote(text: &str) -> String {
    serde_json::to_string(text).unwrap()
}

fn digest(parts: &[&[u8]]) -> [u8; 32] {
    let mut hash = Blake2b::new(32);
    for part in parts {
        hash.update(part);
    }
    let mut digest = [0; 32];
    digest.copy_from_slice(hash.finalize().as_bytes());
    digest
}

fn hex(digest: &[u8]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// The slots of a journal that got to `applied` of the later phases.
fn phase_slots(applied: usize, header: [u8; 32]) -> String {
    let mut previous = header;
    let phases = [
        "prepared",
        "committing",
        "committed",
        "state-save",
        "finished",
    ];
    phases
        .iter()
        .enumerate()
        .map(|(index, phase)| {
            if index >= applied {
                return format!("phase-slot: {index} pending {} {phase}\n", "0".repeat(64));
            }
            previous = digest(&[
                b"duet journal phase slot v4\0",
                &(index as u64).to_be_bytes(),
                &previous,
                b"oversized-fixture",
                phase.as_bytes(),
            ]);
            let digest = hex(&previous);
            format!("phase-slot: {index} applied {digest} {phase}\n")
        })
        .collect()
}

/// Write the journal of a sync that stopped shortly before it had applied everything.
fn write_marker(path: &Path, root: &Path, state: &Path, side: &str, operations: usize) {
    let mut header = Vec::new();
    let metadata = fs::metadata(root).unwrap_or_else(|_| fs::metadata("/").unwrap());
    write!(
        header,
        "duet-journal-v4\nside: {}\nroot: {} {} {}\nstate: {}\nattempt-id: \"oversized-fixture\"\n\
         pair-id: \"0123456789abcdef0123456789abcdef\"\nbase-generation: 1\ntarget-generation: 2\n\
         operation-count: {operations}\n",
        quote(side),
        metadata.dev(),
        metadata.ino(),
        quote(root.to_str().unwrap()),
        quote(state.to_str().unwrap()),
    )
    .unwrap();
    let change = |index| format!("add-file \"{}file-{index:05}\"", "segment/".repeat(256));
    for index in 0..operations {
        writeln!(header, "operation: {}", change(index)).unwrap();
    }
    let mut previous = digest(&[b"duet journal header v4\0", &header]);
    let mut writer = BufWriter::new(File::create(path).unwrap());
    writer.write_all(&header).unwrap();
    writeln!(writer, "header-digest: {}", hex(&previous)).unwrap();
    writer
        .write_all(phase_slots(2, previous).as_bytes())
        .unwrap();
    for index in 0..operations.min(DONE) {
        let record = format!("done: {}", change(index));
        previous = digest(&[b"duet journal record v4\0", &previous, record.as_bytes()]);
        writeln!(writer, "{record} {}", hex(&previous[..16])).unwrap();
    }
    writer.flush().unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

fn marker_snapshot(path: &Path) -> (u64, u64, u32, u64, Vec<u8>) {
    let mut file = File::open(path).unwrap();
    let metadata = file.metadata().unwrap();
    let mut hash = Blake2b::new(32);
    let mut buffer = [0; 64 * 1024];
    loop {
        let length = file.read(&mut buffer).unwrap();
        if length == 0 {
            break;
        }
        hash.update(&buffer[..length]);
    }
    (
        metadata.dev(),
        metadata.ino(),
        metadata.mode(),
        metadata.len(),
        hash.finalize().as_bytes().to_vec(),
    )
}

fn recovers_from_an_oversized_journal(remote: bool) {
    let case = RecoveryCase::new();
    let (state, root) = case.side(remote);
    let side = if remote { "remote" } else { "local" };
    let marker = marker_path(state);
    write_marker(&marker, root, state, side, OPERATIONS);
    assert!(fs::metadata(&marker).unwrap().len() > 16 * 1024 * 1024);
    let original_marker = marker_snapshot(&marker);

    let output = case.recover(remote, false);
    assert_success(&output);
    let text = output_text(&output);
    let expected = format!("at least {DONE} of {OPERATIONS} changes done");
    assert!(text.contains(&expected), "{}", text);
    assert_eq!(marker_snapshot(&marker), original_marker);

    let output = case.command(&["oversized", "-b"]);
    assert_success(&output);
    let text = output_text(&output);
    assert!(text.contains("both sides match"), "{}", text);
    assert!(!marker.exists());
    for root in [&case.local, &case.remote] {
        assert_eq!(
            fs::read(root.join("kept.txt")).unwrap(),
            b"synchronized contents\n",
        );
    }
}

#[test]
fn oversized_local_journals_are_read_completely() {
    recovers_from_an_oversized_journal(false);
}

#[test]
fn oversized_remote_journals_are_read_completely() {
    recovers_from_an_oversized_journal(true);
}

fn notices_damage_at_the_end(remote: bool) {
    let case = RecoveryCase::new();
    let (state, root) = case.side(remote);
    let marker = marker_path(state);
    let side = if remote { "remote" } else { "local" };
    write_marker(&marker, root, state, side, OPERATIONS);
    OpenOptions::new()
        .append(true)
        .open(&marker)
        .unwrap()
        .write_all(b"stage-entry: invalid-identity\n")
        .unwrap();
    let original_marker = marker_snapshot(&marker);
    let contents = fs::read(state).unwrap();
    let name = marker.file_name().unwrap().to_str().unwrap();

    let sync = case.command(&["oversized", "-b"]);
    assert!(!sync.status.success());
    let inspect = case.recover(remote, false);
    assert_success(&inspect);
    for output in [sync, inspect] {
        let text = output_text(&output);
        assert!(text.contains(name), "{}", text);
        assert!(text.contains("cannot be used"), "{}", text);
    }
    assert_eq!(marker_snapshot(&marker), original_marker);
    assert_eq!(fs::read(state).unwrap(), contents);

    // Giving up on it keeps it, but no longer trusts the snapshot.
    let output = case.recover(remote, true);
    assert_success(&output);
    let text = output_text(&output);
    assert!(text.contains("compares both sides in full"), "{}", text);
    assert!(!marker.exists());
    let kept = fs::read_dir(state.parent().unwrap())
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.to_string_lossy().contains(".duet-damaged-"))
        .unwrap();
    assert_eq!(marker_snapshot(&kept), original_marker);
    let output = case.command(&["oversized", "-b"]);
    assert_success(&output);
    let text = output_text(&output);
    assert!(text.contains("both sides match"), "{}", text);
}

#[test]
fn damage_at_the_end_of_an_oversized_local_journal_is_noticed() {
    notices_damage_at_the_end(false);
}

#[test]
fn damage_at_the_end_of_an_oversized_remote_journal_is_noticed() {
    notices_damage_at_the_end(true);
}

#[test]
fn recovery_descriptions_do_not_control_the_terminal() {
    let case = RecoveryCase::new();
    for remote in [false, true] {
        let (state, root) = case.side(remote);
        let marker = marker_path(state);
        let missing = root.join("bad\x1b[2J\x07name");
        write_marker(&marker, &missing, state, "local", 1);

        for clear in [false, true] {
            let output = case.recover(remote, clear);
            assert_success(&output);
            let text = output_text(&output);
            assert!(text.contains(r"bad\u{1b}[2J\u{7}name"), "{}", text);
            assert!(
                !text.contains(|c: char| c.is_control() && c != '\n'),
                "{}",
                text
            );
        }
        assert!(!marker.exists());
    }
}
