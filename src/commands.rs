use std::path::PathBuf;

use color_eyre::eyre::{Result, WrapErr};
use colored::*;

use crate::actions::listing_size;
use crate::root::SyncRoot;
use crate::session::{self, StateLock};
use crate::sync_error::{display_path, escape_control_chars, escape_lines};
use crate::{full, profile, scan, state, sync};

mod built_info {
    include!(concat!(env!("OUT_DIR"), "/built.rs"));
}

pub(crate) fn show_help() {
    print!(
        "\
duet {}
bi-directional synchronization

USAGE:
    duet [FLAGS] <profile> [path]
    duet [FLAGS] --profile-file <file> [path]
    duet recover [--clear] [--yes] [--remote] <profile-or-statefile>

FLAGS:
    -i, --interactive   interactive conflict resolution
    -y, --yes           assume yes (i.e., synchronize, if there are no conflicts)
    -b, --batch         run as a batch (abort on conflict)
    -f, --force         in batch mode, apply what's possible, even if there are conflicts
    -v, --verbose       verbose output
    -n, --dry-run       check what sync would do without applying changes
        --debug-info    print the versions, protocol, and tuning in use
        --exclude <path>
                         exclude a subtree from this sync; may be repeated
        --prune-ignored delete ignored files/directories that block removing a synced parent
        --allow-bulk-delete
                         let -b or -y delete everything tracked, or at least 10 files
                         that are half or more of the tracked files, on either side
        --allow-root-change
                         use the saved snapshots although a sync root has moved
        --profile-performance
                         print sync phase timings and transfer counters
        --profile-performance-json <file>
                         write sync phase timings and transfer counters as JSON
        --staging-limit <size>
                         cap one staging wave (for example, 4GiB); unlimited by default
        --staging-reserve <size|percent>
                         preserve free staging space on each host; defaults to 5%

        --profile-file <file>
                         read profile from a local file and keep state next to it

        --version       prints version information
        --license       prints license information (including dependencies)
    -h, --help          prints help information

RECOVERY:
    recover <profile-or-statefile>
        inspect an unfinished local apply marker for a profile or state file
    recover --remote <profile>
        inspect an unfinished remote apply marker for a named profile
    recover --clear <profile-or-statefile>
        inspect and then interactively remove the marker after manual recovery
    recover --clear --yes <profile-or-statefile>
        remove the marker without prompting after manual recovery

    Local recovery accepts a profile name, such as `duet recover cole`, and falls
    back to treating the argument as an explicit state file path when no named
    profile exists. Remote recovery uses the profile's remote server and selected
    remote state id.

ARGS:
    <profile>    profile to synchronize
    <path>       path to synchronize

DRY RUN:
    --dry-run checks what sync would do, reports directory removal blockers on
    both sides, validates preflight checks, and exits without applying changes
    or saving state.

COMPATIBILITY:
    Both sides must run a duet with the same protocol version. Snapshots of older
    releases are still read, and are saved in the current format after the next
    sync.
",
        built_info::PKG_VERSION
    );
}

pub(crate) fn version(verbose: bool) {
    println!(
        "duet {}{}",
        built_info::PKG_VERSION,
        option_env!("DUET_VERSION_SUFFIX").unwrap_or("")
    );
    if verbose {
        for (name, version) in built_info::DEPENDENCIES {
            println!("  {} {}", name, version);
        }
    }
}

pub(crate) fn license() {
    println!("{}\n", include_str!("../LICENSE"));
    println!("{}", include_str!("../licenses/deps.txt"));
    println!("{}", include_str!("../licenses/included.txt"));
}

pub(crate) fn inspect(statefile: PathBuf) -> Result<()> {
    let snapshot = state::load_entries_with_format(&statefile)?;
    if let Some(header) = &snapshot.header {
        println!("{:?}", header);
    }
    for e in snapshot.entries {
        println!("{:?}", e);
    }
    Ok(())
}

pub(crate) async fn snapshot(name: String, statefile: Option<PathBuf>) -> Result<()> {
    let prf = profile::parse(&name).wrap_err_with(|| format!("Failed to read profile {}", name))?;
    println!("Using profile: {}", escape_control_chars(&name).cyan());

    let local_root = session::open_root(&full(&prf.local)?)?;
    let scan_ignore = prf.scan_ignore();

    let statefile = match statefile {
        Some(statefile) => statefile,
        None => profile::local_state(&name)?,
    };
    let _lock = StateLock::acquire(&statefile)?;
    let previous = state::load_summary(&statefile)?.and_then(|snapshot| snapshot.header);

    let scan_started = state::unix_seconds();
    let mut current_entries = state::scan_entries(
        &local_root,
        &PathBuf::from(""),
        &prf.locations,
        &scan_ignore,
    )
    .await?;
    state::hash_manifest(&local_root, &mut current_entries).await?;
    state::forget_unsettled_identities(&mut current_entries, scan_started);

    local_root.verify_in_place()?;
    // This replaces only one side's baseline, so it does not start a new generation.
    let header = state::SnapshotHeader {
        canonical_root: Some(local_root.path().to_path_buf()),
        saved_at: scan_started,
        ..previous.unwrap_or_default()
    };
    state::save_snapshot(&statefile, &current_entries, &header)?;
    Ok(())
}

pub(crate) async fn changes(name: String, statefile: Option<PathBuf>) -> Result<()> {
    let prf = profile::parse(&name).wrap_err_with(|| format!("Failed to read profile {}", name))?;
    println!("Using profile: {}", escape_control_chars(&name).cyan());

    let local_root = SyncRoot::open(&full(&prf.local)?)?;
    let scan_ignore = prf.scan_ignore();

    let statefile = match statefile {
        Some(statefile) => statefile,
        None => profile::local_state(&name)?,
    };

    let changes = state::old_and_changes(
        &local_root,
        &scan::ScanScope::default(),
        &prf.locations,
        &scan_ignore,
        Some(&statefile),
    )
    .await?;

    for c in changes.changes {
        println!("{} {} {}", c, listing_size(&c), display_path(c.path()));
    }

    Ok(())
}

pub(crate) fn info(name: String) -> Result<()> {
    println!(
        "Profile {} located at {}",
        escape_control_chars(&name).cyan(),
        display_path(&profile::location(&name)?).yellow()
    );
    Ok(())
}

pub(crate) async fn walk(path: PathBuf) -> Result<()> {
    let root = SyncRoot::open(&path)?;
    let locations = vec![scan::location::Location::Include(PathBuf::from("."))];
    let entries = state::scan_entries(&root, &PathBuf::new(), &locations, &Vec::new()).await?;
    for e in entries {
        println!("{}", display_path(e.path()));
    }
    Ok(())
}

pub(crate) fn recover(target: PathBuf, clear: bool, yes: bool) -> Result<()> {
    let statefile = recovery_statefile(&target)?;
    let report_no_marker = || {
        println!(
            "No unfinished Duet apply attempt for {}",
            display_path(&statefile)
        )
    };
    // Without a state directory there is nothing to recover. Locking would create it.
    if let Some(parent) = statefile.parent().filter(|p| !p.as_os_str().is_empty()) {
        if !parent.try_exists()? {
            report_no_marker();
            return Ok(());
        }
    }
    let _lock = StateLock::acquire(&statefile)?;
    match sync::describe_apply_attempt(&statefile)? {
        Some(description) => {
            println!("{}", escape_lines(&description));
            if clear && confirm_clear_recovery_marker(yes)? {
                sync::clear_apply_attempt(&statefile)?;
                println!("Removed recovery marker for {}", display_path(&statefile));
            }
        }
        None => report_no_marker(),
    }
    Ok(())
}

fn recovery_statefile(target: &PathBuf) -> Result<PathBuf> {
    if let Some(name) = profile_name_recovery_target(target) {
        if profile::location(name)?.try_exists()? {
            return Ok(profile::local_state(name)?);
        }
    }

    Ok(target.clone())
}

fn profile_name_recovery_target(target: &PathBuf) -> Option<&str> {
    if target.components().count() != 1 {
        return None;
    }
    target
        .to_str()
        .filter(|name| !name.is_empty() && *name != "." && *name != ".." && !name.contains('\\'))
}

pub(crate) fn confirm_clear_recovery_marker(yes: bool) -> Result<bool> {
    if yes {
        return Ok(true);
    }

    Ok(dialoguer::Confirm::new()
        .with_prompt("Remove this recovery marker now? Only do this after inspecting both sides")
        .default(false)
        .interact()?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn walk_reports_scan_errors() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");

        assert!(walk(missing).await.is_err());
    }

    #[test]
    fn recover_clear_yes_removes_apply_marker() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("profile.snp");
        let marker = dir.path().join(".profile.snp.duet-apply");
        std::fs::write(
            &marker,
            "duet-apply-attempt-v1\nside: local\nphase: apply\npath-count: 0\noperation-count: 0\nunstaged-operation-count: 0\n",
        )
        .unwrap();

        recover(state, true, true).unwrap();

        assert!(!marker.exists());
    }

    #[test]
    fn recover_refuses_while_the_state_is_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("profile.snp");
        let marker = dir.path().join(".profile.snp.duet-apply");
        std::fs::write(
            &marker,
            "duet-apply-attempt-v1\nside: local\nphase: apply\npath-count: 0\noperation-count: 0\nunstaged-operation-count: 0\n",
        )
        .unwrap();

        let lock = StateLock::acquire(&state).unwrap();
        let error = recover(state.clone(), true, true).unwrap_err().to_string();
        assert!(error.contains("already running"), "{}", error);
        assert!(marker.exists());

        drop(lock);
        recover(state, true, true).unwrap();
        assert!(!marker.exists());

        // Looking at a mistyped path must not create anything.
        let missing = dir.path().join("missing");
        recover(missing.join("profile.snp"), false, false).unwrap();
        assert!(!missing.exists());
    }

    #[test]
    fn recover_treats_explicit_path_as_statefile() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("profile.snp");
        let marker = dir.path().join(".profile.snp.duet-apply");
        std::fs::write(
            &marker,
            "duet-apply-attempt-v1\nside: local\nphase: apply\npath-count: 0\noperation-count: 0\nunstaged-operation-count: 0\n",
        )
        .unwrap();

        recover(state, true, true).unwrap();

        assert!(!marker.exists());
    }

    #[test]
    fn recovery_profile_targets_must_be_plain_names() {
        assert_eq!(
            profile_name_recovery_target(&PathBuf::from("cole")),
            Some("cole")
        );
        assert_eq!(profile_name_recovery_target(&PathBuf::from("./cole")), None);
        assert_eq!(
            profile_name_recovery_target(&PathBuf::from("/tmp/cole.snp")),
            None
        );
        assert_eq!(
            profile_name_recovery_target(&PathBuf::from("work\\old")),
            None
        );
    }

    #[test]
    fn recover_clear_yes_rejects_malformed_marker() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("profile.snp");
        let marker = dir.path().join(".profile.snp.duet-apply");
        std::fs::write(&marker, "not a duet marker\n").unwrap();

        assert!(recover(state, true, true).is_err());
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap(),
            "not a duet marker\n"
        );
    }
}
