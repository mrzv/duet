//! What happens after a sync did not get to its end.
//!
//! Each side inspects its own journals before anything else. The client then decides for
//! both. If no synchronized file was touched, only temporary files have to go. Otherwise
//! the snapshots no longer tell what either side has, so both are compared in full, and
//! wherever they differ the user chooses.

use std::collections::BTreeSet;
use std::ffi::CStr;
use std::fs::File;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};

use color_eyre::eyre::{eyre, Result, WrapErr};
use serde::{Deserialize, Serialize};

use crate::journal::{self, AttemptJournal, Contents, Phase, Quarantined};
use crate::root::{directory_names, openat_file, Stat, SyncRoot};
use crate::session::{PairGeneration, StateSession};
use crate::state::{self, SnapshotHeader};
use crate::sync::{self, DirectoryIdentity, MutationDurabilityLedger, WritableDirGuard};
use crate::sync_error::display_path;

/// What one journal says about the sync that left it behind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Interrupted {
    pub phase: Phase,
    pub root: PathBuf,
    pub attempt_id: String,
    /// What the snapshots were going to be saved as.
    pub target: PairGeneration,
    pub operations: u64,
    pub done: u64,
}

impl Interrupted {
    fn new(contents: &Contents) -> Self {
        Self {
            phase: contents.phase,
            root: contents.root.clone(),
            attempt_id: contents.attempt_id.clone(),
            target: PairGeneration {
                pair_id: contents.pair_id.clone(),
                generation: contents.target_generation,
            },
            operations: contents.operations,
            done: contents.done,
        }
    }
}

/// Read all journals of a state file, or fail if any of them cannot be used.
pub fn inspect(state: &Path) -> Result<Vec<Interrupted>> {
    journal::find(state)?
        .iter()
        .map(|path| {
            let contents = journal::read(path)?;
            check_root(&contents)?;
            Ok(Interrupted::new(&contents))
        })
        .collect::<Result<_>>()
        .map_err(|error| {
            let advice = match crate::sync_error::shell_quote_path(state) {
                Some(quoted) => crate::sync_error::Advice::next(
                    "inspect or clear the recovery state with:",
                    [
                        format!("duet recover {quoted}"),
                        format!("duet recover --clear {quoted}"),
                    ],
                ),
                None => crate::sync_error::Advice::hint(
                    "Inspect or clear the recovery state with `duet recover` for this profile.",
                ),
            };
            crate::sync_error::wrap_with_advice(
                error,
                "Duet cannot recover from an interrupted sync by itself. Nothing was changed.",
                advice,
            )
        })
}

/// Fail unless the sync root is still where the interrupted sync left its temporary files.
fn check_root(contents: &Contents) -> Result<()> {
    open_recorded_root(contents).map(|_| ())
}

/// Inode numbers repeat on other file systems, the ones of their roots even usually do. So
/// if the device has another number now, nothing tells that this is the same directory.
fn open_recorded_root(contents: &Contents) -> Result<SyncRoot> {
    SyncRoot::open(&contents.root)
        .ok()
        .filter(|root| {
            sync::directory_path_identity(root, root.path(), "sync root")
                .map_or(false, |identity| identity == contents.root_identity)
        })
        .ok_or_else(|| {
            eyre!(
                "{} is no longer the directory that an interrupted sync used, maybe because a \
                 file system is not mounted or was mounted as another device",
                display_path(&contents.root)
            )
        })
}

/// What both sides have to do before they can sync.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Plan {
    Nothing,
    /// Remove what a sync left behind before it changed any files.
    CleanUp,
    /// Remove what a sync left behind after both sides had saved their snapshots.
    FinishCleanUp,
    /// Do not rely on the snapshots, but compare both sides.
    Reconcile,
}

/// Decide what to do about both sides, without changing anything.
pub fn plan(local: &StateSession, remote: &StateSession) -> Result<Plan> {
    PairGeneration::agree(local, remote)?;
    for (side, session) in [("local", local), ("remote", remote)] {
        for journal in &session.interrupted {
            if journal.root != session.canonical_root {
                return Err(eyre!(
                    "the last sync was interrupted while it used {} as the {side} sync root, but \
                     the profile now leads to {}. Restore the profile, or any symlinks and mounts \
                     it depends on, and run duet again to recover",
                    display_path(&journal.root),
                    display_path(&session.canonical_root)
                ));
            }
        }
    }
    let sides = [local, remote];
    let journals = || sides.iter().flat_map(|side| &side.interrupted);
    let flagged = sides
        .iter()
        .filter_map(|side| side.header())
        .any(SnapshotHeader::needs_reconciliation);
    // The snapshots are only saved after both sides have durably applied everything.
    let is_saved = |journal: &Interrupted| {
        journal.phase >= Phase::StateSave
            && sides.iter().all(|side| journal.target.is_recorded_by(side))
    };
    Ok(
        if !flagged && journals().next().is_some() && journals().all(is_saved) {
            Plan::FinishCleanUp
        } else if flagged
            || PairGeneration::out_of_step(local, remote)
            || journals().any(|journal| journal.phase.may_have_changed_files())
        {
            Plan::Reconcile
        } else if journals().next().is_some() {
            Plan::CleanUp
        } else {
            Plan::Nothing
        },
    )
}

/// Clean up after all interrupted syncs of one side. With `reconcile`, first make sure
/// that the snapshot is not relied on until both sides have been compared, because
/// nothing else remembers that once the journals are gone.
pub fn settle(state: &Path, reconcile: bool) -> Result<()> {
    let journals = journal::find(state)?;
    let interrupted = inspect(state)?;
    if reconcile {
        let last = interrupted.last();
        require_reconciliation(
            state,
            last.map(|journal| journal.root.as_path()),
            last.map(|journal| journal.attempt_id.as_str()),
        )?;
    }
    journals.iter().try_for_each(|path| {
        remove_journal(state, path, |_| Ok(())).wrap_err("unable to clean up after the last sync")
    })
}

/// Discard an attempt of this process that has not changed any files.
pub(crate) fn abort(state: &Path, attempt_id: &str) -> Result<()> {
    remove_journal(state, &journal::journal_path(state)?, |contents| {
        if contents.attempt_id != attempt_id {
            return Err(eyre!("the recovery journal belongs to another sync"));
        }
        if contents.phase.may_have_changed_files() {
            return Err(eyre!("the sync has already started to change files"));
        }
        Ok(())
    })
}

/// Remove a journal and everything temporary that it lists.
fn remove_journal(
    state: &Path,
    path: &Path,
    check: impl FnOnce(&Contents) -> Result<()>,
) -> Result<()> {
    let mut journal = Quarantined::take(state, path)?;
    let result = journal.read().and_then(|contents| {
        check(&contents)?;
        journal.clean_up(&contents, |journal| clean_up(&contents, journal))
    });
    match result {
        Ok(()) => journal.remove(),
        Err(error) => Err(journal.put_back(error)),
    }
}

/// Mark a snapshot, creating an empty one if there is none.
fn require_reconciliation(
    state: &Path,
    root: Option<&Path>,
    attempt_id: Option<&str>,
) -> Result<()> {
    let snapshot = state::load_entries_with_format(state)?;
    let saved_at = snapshot.saved_at.unwrap_or(0);
    let mut header = snapshot.header.unwrap_or_else(|| SnapshotHeader {
        canonical_root: root.map(Path::to_path_buf),
        saved_at,
        ..SnapshotHeader::default()
    });
    let previous = header.clone();
    header.reconcile_required = true;
    if let Some(attempt_id) = attempt_id {
        header.pending_checkpoint = Some(attempt_id.to_string());
    }
    if header == previous {
        return Ok(());
    }
    state::save_snapshot(state, &snapshot.entries, &header)
}

fn clean_up(contents: &Contents, journal: &AttemptJournal) -> Result<()> {
    let cleanup = Cleanup {
        root: open_recorded_root(contents)?,
        contents,
        journal,
        #[cfg(test)]
        hook: None,
    };
    cleanup.run()
}

struct Cleanup<'a> {
    root: SyncRoot,
    contents: &'a Contents,
    /// Records the directories that the cleanup itself makes writable for a while.
    journal: &'a AttemptJournal,
    /// Runs before each file or directory is removed, and before the root is synced.
    #[cfg(test)]
    hook: Option<&'a dyn Fn(Step<'_>)>,
}

#[cfg(test)]
#[derive(Debug, PartialEq, Eq)]
enum Step<'a> {
    Remove(&'a CStr),
    SyncRoot,
}

/// Inspect a path that may be gone, or have something else above it by now.
fn stat_if_exists(root: &SyncRoot, path: &Path) -> Result<Option<Stat>> {
    match root.stat(path) {
        Ok(stat) => Ok(Some(stat)),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::NotADirectory
            ) =>
        {
            Ok(None)
        }
        Err(error) => Err(error).wrap_err_with(|| format!("unable to inspect {}", path.display())),
    }
}

fn is_recorded(stat: &Stat, recorded: DirectoryIdentity) -> bool {
    (stat.dev(), stat.ino()) == (recorded.dev, recorded.ino)
}

impl Cleanup<'_> {
    fn run(&self) -> Result<()> {
        self.root.verify_in_place()?;
        self.remove_prunes()?;
        self.remove_stage()?;
        self.restore_dir_modes()?;
        // Otherwise the journal has to stay with the directory that it is about.
        self.root.verify_in_place()
    }

    /// Finish removing ignored directories that were already moved out of the way.
    fn remove_prunes(&self) -> Result<()> {
        let mut ledger =
            MutationDurabilityLedger::with_journal(self.root.clone(), self.journal.clone(), &[]);
        let mut parents = BTreeSet::new();
        for (path, identity) in &self.contents.prunes {
            let path = self.root.path().join(path);
            match stat_if_exists(&self.root, &path)? {
                Some(stat) if stat.is_dir() && is_recorded(&stat, *identity) => {
                    sync::remove_quarantined_ignored_path(&path, stat.dev(), &mut ledger)?;
                }
                Some(_) => {}
                // The crash may have come before its removal was durable.
                None => parents.extend(path.parent().map(Path::to_path_buf)),
            }
        }
        ledger.sync_remaining()?;
        for parent in parents {
            if stat_if_exists(&self.root, &parent)?.map_or(false, |stat| stat.is_dir()) {
                let directory = self.root.open_directory(&parent)?;
                sync::sync_retained_directory(
                    &parent,
                    &directory,
                    None,
                    Some((self.journal, self.root.path())),
                    "directory",
                )?;
            }
        }
        Ok(())
    }

    /// Make it durable that the staging directory is gone.
    fn sync_root(&self) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = self.hook {
            hook(Step::SyncRoot);
        }
        let root = self.root.open_directory(self.root.path())?;
        let expected = Some(self.contents.root_identity);
        sync::sync_retained_directory(
            self.root.path(),
            &root,
            expected,
            Some((self.journal, self.root.path())),
            "sync root",
        )
    }

    /// Remove a file or directory, unless something else has taken its place. Returns
    /// whether it was still the expected one.
    fn remove_expected(
        &self,
        parent: &File,
        name: &CStr,
        expected: DirectoryIdentity,
        flags: libc::c_int,
    ) -> io::Result<bool> {
        #[cfg(test)]
        if let Some(hook) = self.hook {
            hook(Step::Remove(name));
        }
        if !is_recorded(&Stat::at(parent.as_raw_fd(), name)?, expected) {
            return Ok(false);
        }
        sync::unlinkat(parent.as_raw_fd(), name, flags)?;
        Ok(true)
    }

    /// Remove the staging directory, but only what Duet has put there.
    fn remove_stage(&self) -> Result<()> {
        let Some(name) = &self.contents.stage_name else {
            return Ok(());
        };
        let path = self.root.path().join(name);
        let refuse = |problem: &str| {
            eyre!(
                "{} {problem}, so Duet does not remove it. Move it out of the sync root and try \
                 again",
                path.display()
            )
        };
        let Some(found) = stat_if_exists(&self.root, &path)? else {
            // The crash may have come before its removal was durable.
            return self.sync_root();
        };
        // The attempt creates things before it records them, but only while it prepares.
        let may_be_unrecorded = self.contents.phase == Phase::Preparing;
        let is_ours = found.is_dir()
            && found.uid() == unsafe { libc::geteuid() }
            && match self.contents.stage {
                Some(stage) => is_recorded(&found, stage),
                None => may_be_unrecorded && found.mode() & 0o077 == 0,
            };
        if !is_ours {
            return Err(refuse("is not the staging directory of the last sync"));
        }
        let (parent, name) = self.root.open_parent(&path)?;
        let stage = openat_file(
            parent.as_raw_fd(),
            &name,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
        .wrap_err_with(|| format!("unable to open {}", path.display()))?;
        let opened = Stat::of(&stage)?;
        let identity = DirectoryIdentity {
            dev: found.dev(),
            ino: found.ino(),
        };
        if !is_recorded(&opened, identity) {
            return Err(refuse("was replaced"));
        }

        let mut entries = Vec::new();
        for name in directory_names(&stage)? {
            let c_name = sync::path_component_cstring(&name, "staged file name")?;
            let stat = Stat::at(stage.as_raw_fd(), &c_name)?;
            let name = name.to_string_lossy();
            let recorded = self.contents.stage_entries.get(name.as_ref());
            let is_ours = stat.is_file()
                && stat.uid() == unsafe { libc::geteuid() }
                && match recorded {
                    Some(entry) => (stat.dev(), stat.ino()) == (entry.dev, entry.ino),
                    None => {
                        may_be_unrecorded && stat.nlink() == 1 && sync::is_staged_output_name(&name)
                    }
                };
            if !is_ours {
                return Err(refuse("contains something else"));
            }
            let identity = DirectoryIdentity {
                dev: stat.dev(),
                ino: stat.ino(),
            };
            entries.push((c_name, identity));
        }
        for (name, identity) in entries {
            if !self.remove_expected(&stage, &name, identity, 0)? {
                return Err(refuse("contains something else"));
            }
        }
        stage.sync_all()?;
        let guard = WritableDirGuard::from_retained(self.root.path(), &parent, Some(self.journal))?;
        let removed = self
            .remove_expected(&parent, &name, identity, libc::AT_REMOVEDIR)
            .wrap_err_with(|| format!("unable to remove {}", path.display()));
        sync::restore_parent_guard(guard)?;
        if !removed? {
            return Err(refuse("was replaced"));
        }
        self.sync_root()
    }

    /// Give directories the modes they should have, unless someone has changed those.
    fn restore_dir_modes(&self) -> Result<()> {
        // Going backwards visits directories before those that contain them, which may
        // become inaccessible.
        for (relative, mode) in self.contents.dir_modes.iter().rev() {
            let path = self.root.path().join(relative);
            let is_temporary = |stat: &Stat| {
                stat.is_dir() && is_recorded(stat, mode.identity) && mode.is_temporary(stat.mode())
            };
            if !stat_if_exists(&self.root, &path)?.map_or(false, |stat| is_temporary(&stat)) {
                sync::retire_dir_mode(Some(self.journal), self.root.path(), &path, *mode);
                continue;
            }
            (|| -> Result<()> {
                let directory = self.root.open_listing(&path)?;
                if is_temporary(&Stat::of(&directory)?) {
                    directory.set_permissions(std::fs::Permissions::from_mode(mode.intended))?;
                    self.journal.write(|journal| {
                        journal.record_dir_mode_restored(relative, mode.identity)
                    })?;
                    directory.sync_all()?;
                }
                Ok(())
            })()
            .wrap_err_with(|| format!("unable to restore the mode of {}", path.display()))?;
        }
        Ok(())
    }
}

/// What `duet recover` shows about one side.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub interrupted: Vec<Interrupted>,
    /// Why journals cannot be used.
    pub unusable: Vec<String>,
    /// Whether the next sync compares both sides in full in any case.
    pub needs_reconciliation: bool,
}

impl Status {
    pub fn read(state: &Path) -> Result<Self> {
        let mut status = Self::default();
        for path in journal::find(state)? {
            let contents =
                journal::read(&path).and_then(|contents| check_root(&contents).map(|()| contents));
            match contents {
                Ok(contents) => status.interrupted.push(Interrupted::new(&contents)),
                Err(error) => status.unusable.push(format!("{error:#}")),
            }
        }
        // Only the journals matter if the snapshot is unreadable.
        status.needs_reconciliation = matches!(
            state::load_summary(state),
            Ok(Some(summary)) if summary
                .header
                .as_ref()
                .map_or(false, SnapshotHeader::needs_reconciliation)
        );
        Ok(status)
    }

    pub fn has_journals(&self) -> bool {
        !self.interrupted.is_empty() || !self.unusable.is_empty()
    }

    /// Explain the situation and what to do. `side` is `local` or `remote`, `sync` is
    /// the runnable command that syncs the profile (when known), and `clear_cmd` clears
    /// the recovery journal (when directly runnable).
    pub fn describe(&self, side: &str, sync: Option<&str>, clear_cmd: Option<&str>) -> String {
        let mut lines = Vec::new();
        for journal in &self.interrupted {
            let Interrupted {
                operations, done, ..
            } = journal;
            lines.push(format!("A sync was interrupted on the {side} side."));
            lines.push(match journal.phase {
                Phase::Preparing | Phase::Prepared => {
                    "It was still preparing, so no files were changed.".to_string()
                }
                Phase::Committing => format!(
                    "It was applying changes: at least {done} of {} done.",
                    count(*operations)
                ),
                Phase::Committed | Phase::StateSave => format!(
                    "It had applied everything ({}), but may not have saved its snapshot.",
                    count(*operations)
                ),
                Phase::Finished => format!(
                    "It had applied everything ({}) and saved both snapshots.",
                    count(*operations)
                ),
            });
        }
        for problem in &self.unusable {
            lines.push(format!(
                "A sync was interrupted on the {side} side, but {problem}."
            ));
        }
        if !self.unusable.is_empty() {
            lines.push(String::new());
            match clear_cmd {
                Some(cmd) => {
                    lines.push(
                        "To give up on cleaning up after it (leaving temporary files .duet-stage-*, \
                         .duet-prune-* and directory modes as they are; the next sync compares both \
                         sides in full if files may have changed), run:"
                            .to_string(),
                    );
                    lines.push(format!("  {cmd}"));
                }
                None => {
                    lines.push(
                        "Re-run `duet recover --clear` with the same target to give up on cleaning \
                         up after it (leaving temporary files .duet-stage-*, .duet-prune-* and \
                         directory modes as they are; the next sync compares both sides in full if \
                         files may have changed)."
                            .to_string(),
                    );
                }
            }
        } else if self.has_journals() {
            lines.push(String::new());
            match sync {
                Some(cmd) => {
                    lines.push("Next: run this to recover automatically:".to_string());
                    lines.push(format!("  {cmd}"));
                }
                None => {
                    lines.push(
                        "Next: run duet on this profile to recover automatically.".to_string(),
                    );
                }
            }
        } else if self.needs_reconciliation {
            lines.push(format!(
                "Nothing is left to clean up on the {side} side, but the next sync compares both \
                 sides in full, because an earlier one was interrupted."
            ));
            lines.push(String::new());
            match sync {
                Some(cmd) => {
                    lines.push("Next:".to_string());
                    lines.push(format!("  {cmd}"));
                }
                None => {
                    lines.push("Next: run duet on this profile.".to_string());
                }
            }
        } else {
            lines.push(format!("Nothing to recover on the {side} side."));
        }
        lines.join("\n")
    }

    /// What clearing did, given what is left to do.
    pub fn describe_cleared(&self) -> &'static str {
        if self.needs_reconciliation {
            "Cleared. The next sync compares both sides in full and asks about any differences."
        } else {
            "Cleared."
        }
    }
}

fn count(changes: u64) -> String {
    format!("{changes} change{}", if changes == 1 { "" } else { "s" })
}

/// Clean up one side without looking at the other. Unless it is certain that no files
/// were changed, or that everything was saved, the next sync has to compare both sides.
pub fn clear(state: &Path) -> Result<Status> {
    let mut unusable = Vec::new();
    let mut reconcile = false;
    for path in journal::find(state)? {
        let contents = journal::read(&path);
        reconcile |= contents.as_ref().map_or(true, |contents| {
            contents.phase.may_have_changed_files() && contents.phase != Phase::Finished
        });
        if contents.and_then(|contents| check_root(&contents)).is_err() {
            unusable.push(path);
        }
    }
    if reconcile {
        require_reconciliation(state, None, None)?;
    }
    for path in unusable {
        journal::set_aside(state, &path)?;
    }
    settle(state, reconcile)?;
    Status::read(state)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::journal::{create_for_test, DirMode, Journal};
    use crate::scan::DirEntryWithMeta as Entry;
    use crate::state::SnapshotSummary;
    use crate::sync::FileIdentity;
    use std::fs;
    use std::os::unix::fs::MetadataExt;

    const PAIR: &str = "0123456789abcdef0123456789abcdef";
    const STAGE: &str = ".duet-stage-1";

    struct Case {
        dir: tempfile::TempDir,
        root: PathBuf,
        state: PathBuf,
    }

    impl Case {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().canonicalize().unwrap().join("root");
            fs::create_dir(&root).unwrap();
            let state = dir.path().join("states/profile.snp");
            Self { dir, root, state }
        }

        fn interrupted(&self, phase: Phase) -> Journal {
            create_for_test(&self.state, &self.root, &[], "attempt", phase)
        }

        fn journal(&self) -> AttemptJournal {
            AttemptJournal::new(self.state.clone(), "attempt".to_string())
        }

        fn journals(&self) -> usize {
            journal::find(&self.state).unwrap().len()
        }

        fn header(&self) -> Option<SnapshotHeader> {
            state::load_summary(&self.state).unwrap()?.header
        }

        /// Create a private staging directory with one file, both of them recorded.
        fn stage(&self, journal: &mut Journal) -> PathBuf {
            let stage = self.root.join(STAGE);
            journal.record_stage_name(STAGE).unwrap();
            fs::create_dir(&stage).unwrap();
            set_mode(&stage, 0o700);
            journal.record_stage(identity(&stage)).unwrap();
            let file = stage.join("o-1");
            fs::write(&file, b"staged").unwrap();
            let DirectoryIdentity { dev, ino } = identity(&file);
            journal
                .record_stage_entry("o-1", FileIdentity { dev, ino })
                .unwrap();
            stage
        }
    }

    fn advance_to(journal: &mut Journal, phase: Phase) {
        for current in [
            Phase::Preparing,
            Phase::Prepared,
            Phase::Committing,
            Phase::Committed,
            Phase::StateSave,
        ] {
            if current < phase {
                journal.advance(current).unwrap();
            }
        }
    }

    fn set_mode(path: &Path, mode: u32) {
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    fn identity(path: &Path) -> DirectoryIdentity {
        let metadata = fs::symlink_metadata(path).unwrap();
        DirectoryIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }

    fn snapshot(generation: u64) -> Option<SnapshotSummary> {
        Some(SnapshotSummary {
            header: Some(SnapshotHeader {
                pair_id: PAIR.to_string(),
                generation,
                ..SnapshotHeader::default()
            }),
        })
    }

    fn side(generation: u64, phases: &[Phase]) -> StateSession {
        StateSession {
            canonical_root: PathBuf::from("/root"),
            snapshot: snapshot(generation),
            interrupted: phases
                .iter()
                .map(|phase| Interrupted {
                    phase: *phase,
                    root: PathBuf::from("/root"),
                    attempt_id: "attempt".to_string(),
                    target: PairGeneration {
                        pair_id: PAIR.to_string(),
                        generation: 3,
                    },
                    operations: 1,
                    done: 0,
                })
                .collect(),
        }
    }

    #[test]
    fn plans_only_trust_snapshots_that_cannot_have_missed_changes() {
        use Phase::*;
        let cases = [
            ((2, vec![]), (2, vec![]), Plan::Nothing),
            ((2, vec![Preparing]), (2, vec![]), Plan::CleanUp),
            ((2, vec![Prepared]), (2, vec![Preparing]), Plan::CleanUp),
            ((2, vec![Prepared, Prepared]), (2, vec![]), Plan::CleanUp),
            ((2, vec![Prepared]), (2, vec![Committing]), Plan::Reconcile),
            ((2, vec![Committing]), (2, vec![]), Plan::Reconcile),
            ((2, vec![Committed]), (2, vec![Committed]), Plan::Reconcile),
            ((2, vec![StateSave]), (2, vec![Committed]), Plan::Reconcile),
            // Only one side saved its snapshot.
            ((3, vec![StateSave]), (2, vec![StateSave]), Plan::Reconcile),
            ((3, vec![]), (2, vec![]), Plan::Reconcile),
            // Both did.
            (
                (3, vec![StateSave]),
                (3, vec![StateSave]),
                Plan::FinishCleanUp,
            ),
            ((3, vec![Finished]), (3, vec![]), Plan::FinishCleanUp),
            ((3, vec![]), (3, vec![StateSave]), Plan::FinishCleanUp),
            // A journal of another attempt did not lead to these snapshots.
            ((3, vec![StateSave]), (3, vec![Committing]), Plan::Reconcile),
            ((4, vec![StateSave]), (4, vec![]), Plan::Reconcile),
            ((3, vec![Finished]), (3, vec![Prepared]), Plan::Reconcile),
        ];
        for ((a, a_phases), (b, b_phases), expected) in cases {
            let (a, b) = (side(a, &a_phases), side(b, &b_phases));
            assert_eq!(plan(&a, &b).unwrap(), expected, "{:?} {:?}", a, b);
            assert_eq!(plan(&b, &a).unwrap(), expected, "{:?} {:?}", b, a);
        }

        for phases in [vec![], vec![Prepared], vec![StateSave]] {
            let mut flagged = side(3, &phases);
            let header = flagged.snapshot.as_mut().unwrap().header.as_mut().unwrap();
            header.reconcile_required = true;
            assert_eq!(plan(&flagged, &side(3, &[])).unwrap(), Plan::Reconcile);
            assert_eq!(plan(&side(3, &[]), &flagged).unwrap(), Plan::Reconcile);
        }

        let missing = StateSession {
            snapshot: None,
            ..side(0, &[])
        };
        assert_eq!(plan(&missing, &missing).unwrap(), Plan::Nothing);
        assert_eq!(plan(&missing, &side(1, &[])).unwrap(), Plan::Reconcile);
        let first = StateSession {
            snapshot: None,
            ..side(0, &[Prepared])
        };
        assert_eq!(plan(&first, &missing).unwrap(), Plan::CleanUp);

        // The profile must still lead to where the journal has its temporary files.
        let moved = StateSession {
            canonical_root: PathBuf::from("/elsewhere"),
            ..side(2, &[Prepared])
        };
        let error = plan(&side(2, &[]), &moved).unwrap_err().to_string();
        assert!(error.contains("as the remote sync root"), "{}", error);
    }

    #[test]
    fn settling_removes_everything_temporary() {
        for reconcile in [false, true] {
            let case = Case::new();
            let mut journal = case.interrupted(Phase::Preparing);
            fs::write(case.root.join("kept"), b"kept").unwrap();
            let stage = case.stage(&mut journal);
            // A file whose record did not make it.
            fs::write(stage.join("o-2"), b"partial").unwrap();
            let prune = Path::new(".duet-prune-1-0123456789abcdef");
            let pruned = case.root.join(prune);
            fs::create_dir_all(pruned.join("nested/deep")).unwrap();
            fs::write(pruned.join("nested/file"), b"ignored").unwrap();
            journal.record_prune(prune, identity(&pruned)).unwrap();
            drop(journal);

            settle(&case.state, reconcile).unwrap();

            let left: Vec<_> = fs::read_dir(&case.root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            assert_eq!(left, ["kept"]);
            assert_eq!(case.journals(), 0);
            let header = case.header();
            assert_eq!(header.is_some(), reconcile);
            if let Some(header) = header {
                assert!(header.reconcile_required);
                assert_eq!(header.pending_checkpoint.as_deref(), Some("attempt"));
                assert_eq!(header.canonical_root.as_deref(), Some(&*case.root));
            }
            settle(&case.state, false).unwrap();
        }
    }

    #[test]
    fn stages_that_were_not_recorded_completely_are_recognized() {
        // It was announced, but never created.
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Preparing);
        journal.record_stage_name(STAGE).unwrap();
        settle(&case.state, false).unwrap();
        assert_eq!(case.journals(), 0);

        // Or created, but not identified.
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Preparing);
        journal.record_stage_name(STAGE).unwrap();
        let stage = case.root.join(STAGE);
        fs::create_dir(&stage).unwrap();
        set_mode(&stage, 0o755);
        assert!(settle(&case.state, false).is_err());
        assert!(stage.exists());
        set_mode(&stage, 0o700);
        settle(&case.state, false).unwrap();
        assert!(!stage.exists());
    }

    #[test]
    fn everything_staged_is_recorded_once_it_is_prepared() {
        for phase in [Phase::Prepared, Phase::Committing, Phase::StateSave] {
            let case = Case::new();
            let mut journal = case.interrupted(Phase::Preparing);
            let stage = case.stage(&mut journal);
            fs::write(stage.join("o-2"), b"mine").unwrap();
            advance_to(&mut journal, phase);
            drop(journal);
            assert!(settle(&case.state, false).is_err());
            assert_eq!(fs::read(stage.join("o-2")).unwrap(), b"mine");
            assert!(stage.join("o-1").exists());
            fs::remove_file(stage.join("o-2")).unwrap();
            settle(&case.state, false).unwrap();
            assert!(!stage.exists());

            // The same for the directory itself.
            let case = Case::new();
            let mut journal = case.interrupted(phase);
            journal.record_stage_name(STAGE).unwrap();
            let stage = case.root.join(STAGE);
            fs::create_dir(&stage).unwrap();
            set_mode(&stage, 0o700);
            assert!(settle(&case.state, false).is_err());
            assert!(stage.exists());
        }
    }

    #[test]
    fn staging_directories_with_anything_else_are_left_alone() {
        type Tamper = fn(&Path);
        let tampers: [Tamper; 6] = [
            |stage| fs::write(stage.join("notes.txt"), b"mine").unwrap(),
            |stage| fs::create_dir(stage.join("o-a")).unwrap(),
            |stage| {
                let link = stage.join("o-a");
                std::os::unix::fs::symlink("/", link).unwrap();
            },
            |stage| {
                // The recorded name, but another file.
                let file = stage.join("o-1");
                fs::rename(&file, stage.parent().unwrap().join("moved")).unwrap();
                fs::write(&file, b"mine").unwrap();
            },
            |stage| {
                // Another name of something that is in use elsewhere.
                let kept = stage.parent().unwrap().join("kept");
                fs::write(&kept, b"mine").unwrap();
                fs::hard_link(kept, stage.join("o-a")).unwrap();
            },
            |stage| {
                fs::rename(stage, stage.with_file_name("moved")).unwrap();
                fs::create_dir(stage).unwrap();
                set_mode(stage, 0o700);
            },
        ];
        for tamper in tampers {
            let case = Case::new();
            let mut journal = case.interrupted(Phase::Preparing);
            let stage = case.stage(&mut journal);
            tamper(&stage);
            let names = |path: &Path| {
                let mut names: Vec<_> = fs::read_dir(path)
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                names.sort();
                names
            };
            let before = (names(&case.root), names(&stage));

            let error = format!("{:#}", settle(&case.state, false).unwrap_err());

            assert!(error.contains("Move it out of the sync root"), "{}", error);
            assert_eq!((names(&case.root), names(&stage)), before);
            // It goes back to where it was.
            assert!(journal::journal_path(&case.state).unwrap().exists());

            // Following that advice is enough.
            fs::rename(&stage, case.dir.path().join("elsewhere")).unwrap();
            settle(&case.state, false).unwrap();
            assert_eq!(case.journals(), 0);
        }
    }

    #[test]
    fn modes_are_restored_unless_someone_changed_them() {
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Committing);
        let paths: Vec<_> = ["outer", "outer/inner", "changed", "replaced", "gone", "set"]
            .iter()
            .map(|path| case.root.join(path))
            .collect();
        for path in &paths {
            fs::create_dir(path).unwrap();
            set_mode(path, 0o755);
            let relative = path.strip_prefix(&case.root).unwrap();
            let mode = DirMode {
                identity: identity(path),
                temporary: 0o755,
                // The outer one becomes inaccessible, too.
                intended: if relative == Path::new("outer") {
                    0o000
                } else {
                    0o555
                },
            };
            journal.record_dir_mode(relative, mode, true).unwrap();
        }
        // The sync had restored this one.
        journal
            .record_dir_mode_restored(Path::new("set"), identity(&paths[5]))
            .unwrap();
        drop(journal);
        set_mode(&paths[2], 0o711);
        fs::rename(&paths[3], case.root.join("moved")).unwrap();
        fs::create_dir(&paths[3]).unwrap();
        set_mode(&paths[3], 0o755);
        fs::remove_dir(&paths[4]).unwrap();

        settle(&case.state, true).unwrap();

        assert_eq!(mode(&paths[0]), 0o000);
        set_mode(&paths[0], 0o755);
        assert_eq!(mode(&paths[1]), 0o555);
        assert_eq!(mode(&paths[2]), 0o711);
        assert_eq!(mode(&paths[3]), 0o755);
        assert_eq!(mode(&paths[5]), 0o755);
        assert_eq!(case.journals(), 0);
    }

    fn clean_up_with_hook(case: &Case, hook: &dyn Fn(Step<'_>)) -> Result<()> {
        let contents = &journal::read(&journal::journal_path(&case.state).unwrap()).unwrap();
        let cleanup = Cleanup {
            root: open_recorded_root(contents)?,
            contents,
            journal: &case.journal(),
            hook: Some(hook),
        };
        cleanup.run()
    }

    #[test]
    fn staged_files_are_checked_again_right_before_removing_them() {
        for replaced in ["o-1", STAGE] {
            let case = Case::new();
            let mut journal = case.interrupted(Phase::Preparing);
            let stage = case.stage(&mut journal);
            advance_to(&mut journal, Phase::Prepared);
            drop(journal);
            let path = if replaced == STAGE {
                stage.clone()
            } else {
                stage.join(replaced)
            };
            let moved = case.dir.path().join("moved");

            let error = clean_up_with_hook(&case, &|step| match step {
                Step::Remove(name) if name.to_str() == Ok(replaced) => {
                    fs::rename(&path, &moved).unwrap();
                    if replaced == STAGE {
                        fs::create_dir(&path).unwrap();
                    } else {
                        fs::write(&path, b"mine").unwrap();
                    }
                }
                Step::Remove(_) => {}
                Step::SyncRoot => panic!("nothing was removed"),
            })
            .unwrap_err()
            .to_string();

            assert!(error.contains("does not remove it"), "{}", error);
            assert!(path.exists());
            assert!(moved.exists());
        }
    }

    #[test]
    fn the_root_is_synced_even_if_the_stage_is_already_gone() {
        for removed in [false, true] {
            let case = Case::new();
            let mut journal = case.interrupted(Phase::Preparing);
            let stage = case.stage(&mut journal);
            drop(journal);
            if removed {
                fs::remove_dir_all(&stage).unwrap();
            }
            let syncs = std::cell::Cell::new(0);
            clean_up_with_hook(&case, &|step| {
                if step == Step::SyncRoot {
                    assert!(!stage.exists());
                    syncs.set(syncs.get() + 1);
                }
            })
            .unwrap();
            assert_eq!(syncs.get(), 1);
        }
    }

    /// The cleanup has to make a read-only root writable again, which must not outlast a
    /// crash of the cleanup either.
    #[test]
    fn interrupted_cleanups_restore_the_modes_they_changed() {
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Preparing);
        case.stage(&mut journal);
        advance_to(&mut journal, Phase::Prepared);
        drop(journal);
        // The attempt died while it was writing a record.
        let path = journal::journal_path(&case.state).unwrap();
        let mut text = fs::read_to_string(&path).unwrap();
        text += "done: add-f";
        fs::write(&path, text).unwrap();
        set_mode(&case.root, 0o555);

        // Dying is stood in for by a copy of the journal from that moment.
        let mut quarantined = Quarantined::take(&case.state, &path).unwrap();
        let contents = quarantined.read().unwrap();
        let copy = std::cell::RefCell::new(None);
        quarantined
            .clean_up(&contents, |journal| {
                Cleanup {
                    root: open_recorded_root(&contents)?,
                    contents: &contents,
                    journal,
                    hook: Some(&|step| {
                        if step == Step::Remove(&std::ffi::CString::new(STAGE).unwrap()) {
                            assert_eq!(mode(&case.root), 0o755);
                            let journal = journal::find(&case.state).unwrap().remove(0);
                            *copy.borrow_mut() = Some(fs::read(journal).unwrap());
                        }
                    }),
                }
                .run()
            })
            .unwrap();
        assert_eq!(mode(&case.root), 0o555);
        // From here on, a writable root would be the choice of the user.
        assert!(quarantined.read().unwrap().dir_modes.is_empty());
        quarantined.remove().unwrap();

        fs::write(&path, copy.take().unwrap()).unwrap();
        set_mode(&path, 0o600);
        set_mode(&case.root, 0o755);
        settle(&case.state, false).unwrap();
        assert_eq!(mode(&case.root), 0o555);
        assert_eq!(case.journals(), 0);
    }

    /// Only what gives a directory its mode back may forget about that mode.
    #[test]
    fn syncing_a_directory_does_not_forget_its_temporary_mode() {
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Preparing);
        case.stage(&mut journal);
        let parent = case.root.join("dir");
        let pruned = parent.join(".duet-prune-1");
        fs::create_dir_all(&pruned).unwrap();
        // The attempt died while it was pruning in a read-only directory.
        set_mode(&parent, 0o755);
        let recorded = DirMode {
            identity: identity(&parent),
            temporary: 0o755,
            intended: 0o555,
        };
        journal
            .record_dir_mode(Path::new("dir"), recorded, true)
            .unwrap();
        journal
            .record_prune(Path::new("dir/.duet-prune-1"), identity(&pruned))
            .unwrap();
        drop(journal);
        let checked = std::cell::Cell::new(false);
        let path = journal::journal_path(&case.state).unwrap();

        clean_up_with_hook(&case, &|step| {
            if step == Step::Remove(&std::ffi::CString::new(STAGE).unwrap()) {
                assert!(!pruned.exists());
                assert_eq!(mode(&parent), 0o755);
                let modes = journal::read(&path).unwrap().dir_modes;
                assert_eq!(modes[Path::new("dir")], recorded);
                checked.set(true);
            }
        })
        .unwrap();

        assert!(checked.get());
        assert_eq!(mode(&parent), 0o555);
        assert!(journal::read(&path).unwrap().dir_modes.is_empty());
    }

    #[test]
    fn modes_that_could_not_be_changed_are_not_left_recorded() {
        let case = Case::new();
        let root = SyncRoot::open(Path::new("/")).unwrap();
        let directory = root.open_directory(Path::new("/")).unwrap();
        if fs::metadata("/").unwrap().uid() == unsafe { libc::geteuid() } {
            return; // Only somebody else's directory cannot be changed.
        }
        drop(case.interrupted(Phase::Committing));
        let journal = case.journal();

        let result = sync::WritableDirGuard::from_retained(root.path(), &directory, Some(&journal));

        assert!(result.is_err());
        let path = journal::journal_path(&case.state).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("\ndir-mode: "), "{}", text);
        assert!(journal::read(&path).unwrap().dir_modes.is_empty());
    }

    #[test]
    fn modes_changed_only_for_syncing_are_recorded() {
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Committing);
        let parent = case.root.join("dir");
        fs::create_dir(&parent).unwrap();
        // It was removed already, but maybe not durably.
        journal
            .record_prune(Path::new("dir/.duet-prune-1"), identity(&case.root))
            .unwrap();
        drop(journal);
        set_mode(&parent, 0o300);
        let path = journal::journal_path(&case.state).unwrap();

        clean_up_with_hook(&case, &|_| {}).unwrap();

        assert_eq!(mode(&parent), 0o300);
        let text = fs::read_to_string(&path).unwrap();
        let widened = text.find(" 700 300 \"dir\" ").expect("not recorded");
        let restored = text.find("\ndir-mode-restored: ").expect("not recorded");
        assert!(widened < restored, "{}", text);
        assert!(journal::read(&path).unwrap().dir_modes.is_empty());

        // It is recorded before it happens, so a crash in between can be recovered from.
        let journal = case.journal();
        journal
            .write(|_| Ok(fs::write(&path, b"damaged").unwrap()))
            .unwrap();
        let root = SyncRoot::open(&case.root).unwrap();
        let directory = root.open_directory(&parent).unwrap();
        let before = fs::metadata(&parent).unwrap();
        let result = sync::sync_retained_directory(
            &parent,
            &directory,
            None,
            Some((&journal, root.path())),
            "directory",
        );
        assert!(result.is_err());
        let after = fs::metadata(&parent).unwrap();
        assert_eq!(
            (before.ctime(), before.ctime_nsec()),
            (after.ctime(), after.ctime_nsec())
        );
    }

    #[test]
    fn modes_are_not_restored_after_the_sync_did_that_itself() {
        for (phase, expected) in [
            (Phase::Committing, 0o555),
            (Phase::Committed, 0o755),
            (Phase::StateSave, 0o755),
            (Phase::Finished, 0o755),
        ] {
            let case = Case::new();
            let mut journal = case.interrupted(Phase::Preparing);
            let path = case.root.join("dir");
            fs::create_dir(&path).unwrap();
            let recorded = DirMode {
                identity: identity(&path),
                temporary: 0o755,
                intended: 0o555,
            };
            journal
                .record_dir_mode(Path::new("dir"), recorded, true)
                .unwrap();
            advance_to(&mut journal, phase);
            drop(journal);
            // Later, the user made it writable.
            set_mode(&path, 0o755);

            settle(&case.state, false).unwrap();

            assert_eq!(mode(&path), expected, "{:?}", phase);
            assert_eq!(case.journals(), 0);
        }
    }

    /// Unlike the sync, recovery may have died before it could restore a mode.
    #[test]
    fn modes_that_recovery_changed_are_restored_in_every_phase() {
        for phase in [
            Phase::Preparing,
            Phase::Prepared,
            Phase::Committing,
            Phase::Committed,
            Phase::StateSave,
            Phase::Finished,
        ] {
            for chosen in [None, Some(0o755)] {
                let case = Case::new();
                let mut journal = case.interrupted(Phase::Preparing);
                // It is gone already, but maybe not durably.
                journal.record_stage_name(STAGE).unwrap();
                advance_to(&mut journal, phase);
                drop(journal);
                set_mode(&case.root, 0o300);
                clean_up_with_hook(&case, &|_| {}).unwrap();
                assert_eq!(mode(&case.root), 0o300);
                // Go back to when it had just made the root readable.
                let path = journal::journal_path(&case.state).unwrap();
                let text = fs::read_to_string(&path).unwrap();
                let end = text.find("\ndir-mode-restored: ").expect("not recorded") + 1;
                assert!(text[..end].contains("dir-mode: "));
                fs::write(&path, &text[..end]).unwrap();
                set_mode(&case.root, chosen.unwrap_or(0o700));

                settle(&case.state, false).unwrap();

                let expected = chosen.unwrap_or(0o300);
                assert_eq!(mode(&case.root), expected, "{:?}", phase);
                assert_eq!(case.journals(), 0);
            }
        }
    }

    #[test]
    fn inode_numbers_of_other_devices_mean_nothing() {
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Preparing);
        let stage = case.stage(&mut journal);
        let path = case.root.join("dir");
        fs::create_dir(&path).unwrap();
        set_mode(&path, 0o755);
        let recorded = DirMode {
            identity: identity(&path),
            temporary: 0o755,
            intended: 0o555,
        };
        journal
            .record_dir_mode(Path::new("dir"), recorded, true)
            .unwrap();
        let prune = Path::new(".duet-prune-1");
        fs::create_dir(case.root.join(prune)).unwrap();
        journal
            .record_prune(prune, identity(&case.root.join(prune)))
            .unwrap();
        let contents = || journal::read(&journal::journal_path(&case.state).unwrap()).unwrap();
        let assert_untouched = || {
            assert_eq!(mode(&path), 0o755);
            assert!(stage.join("o-1").exists());
        };

        // Another file system is mounted there, whose root has the same inode number.
        let mut other = contents();
        other.root_identity.dev += 1;
        assert!(check_root(&other).is_err());
        assert!(clean_up(&other, &case.journal()).is_err());
        assert_untouched();
        assert!(case.root.join(prune).exists());

        // The same below the root.
        let mut other = contents();
        other.prunes[0].1.dev += 1;
        other.stage.as_mut().unwrap().dev += 1;
        assert!(clean_up(&other, &case.journal()).is_err());
        assert_untouched();
        assert!(case.root.join(prune).exists());
        let mut other = contents();
        other.stage_entries.get_mut("o-1").unwrap().dev += 1;
        assert!(clean_up(&other, &case.journal()).is_err());
        assert_untouched();
        let mut other = contents();
        for mode in other.dir_modes.values_mut() {
            mode.identity.dev += 1;
        }
        clean_up(&other, &case.journal()).unwrap();
        assert_eq!(mode(&path), 0o755);
        clean_up(&contents(), &case.journal()).unwrap();
        assert_eq!(mode(&path), 0o555);
    }

    #[test]
    fn a_damaged_mode_is_not_restored() {
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Committing);
        let path = case.root.join("dir");
        fs::create_dir(&path).unwrap();
        set_mode(&path, 0o755);
        let recorded = DirMode {
            identity: identity(&path),
            temporary: 0o755,
            intended: 0o555,
        };
        journal
            .record_dir_mode(Path::new("dir"), recorded, true)
            .unwrap();
        drop(journal);
        let journal = journal::journal_path(&case.state).unwrap();
        let text = fs::read_to_string(&journal).unwrap();
        let damaged = text.replace(" 755 555 ", " 755 777 ");
        assert_ne!(damaged, text);
        fs::write(&journal, &damaged).unwrap();

        let error = format!("{:#}", settle(&case.state, true).unwrap_err());

        assert!(error.contains("has a damaged record"), "{}", error);
        assert_eq!(mode(&path), 0o755);
        assert_eq!(fs::read_to_string(&journal).unwrap(), damaged);
    }

    #[test]
    fn only_recorded_directories_are_pruned() {
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Committing);
        let path = |name: &str| case.root.join(name);
        for name in [
            ".duet-prune-replaced",
            ".duet-prune-file",
            ".duet-prune-other",
        ] {
            fs::create_dir(path(name)).unwrap();
            let recorded = identity(&path(name));
            if name != ".duet-prune-other" {
                journal.record_prune(Path::new(name), recorded).unwrap();
            }
        }
        // The rename itself may never have happened.
        journal
            .record_prune(Path::new("gone/.duet-prune-1"), identity(&case.root))
            .unwrap();
        drop(journal);
        fs::rename(path(".duet-prune-replaced"), path("moved")).unwrap();
        fs::create_dir(path(".duet-prune-replaced")).unwrap();
        fs::remove_dir(path(".duet-prune-file")).unwrap();
        fs::write(path(".duet-prune-file"), b"mine").unwrap();

        settle(&case.state, false).unwrap();

        for name in [
            ".duet-prune-replaced",
            ".duet-prune-file",
            ".duet-prune-other",
            "moved",
        ] {
            assert!(path(name).exists(), "{}", name);
        }
    }

    #[test]
    fn nothing_is_touched_while_the_root_is_missing_or_different() {
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Committing);
        case.stage(&mut journal);
        drop(journal);
        let moved = case.dir.path().join("moved");
        fs::rename(&case.root, &moved).unwrap();
        for replaced in [false, true] {
            if replaced {
                fs::create_dir(&case.root).unwrap();
            }
            for error in [
                inspect(&case.state).unwrap_err(),
                settle(&case.state, true).unwrap_err(),
            ] {
                let error = format!("{error:#}");
                assert!(error.contains("maybe because a file system"), "{}", error);
            }
            assert_eq!(case.journals(), 1);
            assert!(case.header().is_none());
            let status = Status::read(&case.state).unwrap();
            assert_eq!((status.interrupted.len(), status.unusable.len()), (0, 1));
        }

        // It continues once the root is back.
        fs::remove_dir(&case.root).unwrap();
        fs::rename(&moved, &case.root).unwrap();
        settle(&case.state, true).unwrap();
        assert!(!case.root.join(STAGE).exists());

        // The journal can also be given up.
        let case = Case::new();
        case.interrupted(Phase::Committing);
        fs::remove_dir(&case.root).unwrap();
        let status = clear(&case.state).unwrap();
        assert!(!status.has_journals());
        assert!(status.needs_reconciliation);
    }

    #[test]
    fn unusable_journals_stop_everything_until_they_are_cleared() {
        let case = Case::new();
        case.interrupted(Phase::Prepared);
        let path = journal::journal_path(&case.state).unwrap();
        let quarantined = case
            .state
            .with_file_name(".duet-q-profile.snp-0123456789abcdef");
        fs::rename(&path, &quarantined).unwrap();
        fs::write(&path, b"damaged").unwrap();
        set_mode(&path, 0o600);

        let error = format!("{:#}", inspect(&case.state).unwrap_err());
        assert!(
            error.contains(".profile.snp.duet-apply cannot be used"),
            "{}",
            error
        );
        assert!(settle(&case.state, true).is_err());
        assert_eq!(case.journals(), 2);
        assert_eq!(fs::read(&path).unwrap(), b"damaged");

        let status = clear(&case.state).unwrap();

        assert!(!status.has_journals());
        // Nobody knows what the damaged one was about.
        assert!(status.needs_reconciliation);
        assert_eq!(clear(&case.state).unwrap(), status);
    }

    #[test]
    fn aborting_needs_the_same_attempt_and_untouched_files() {
        let case = Case::new();
        let mut journal = case.interrupted(Phase::Prepared);
        assert!(abort(&case.state, "other").is_err());
        assert_eq!(case.journals(), 1);
        journal = {
            drop(journal);
            Journal::open(&case.state, "attempt").unwrap()
        };
        journal.advance(Phase::Prepared).unwrap();
        assert!(abort(&case.state, "attempt").is_err());
        assert!(journal::journal_path(&case.state).unwrap().exists());

        let case = Case::new();
        case.interrupted(Phase::Prepared);
        abort(&case.state, "attempt").unwrap();
        assert_eq!(case.journals(), 0);
        assert!(case.header().is_none());
    }

    #[test]
    fn flagging_a_snapshot_keeps_everything_else() {
        let case = Case::new();
        fs::create_dir(case.state.parent().unwrap()).unwrap();
        let entries = vec![Entry::test_file(PathBuf::from("kept"), 1)];
        let header = SnapshotHeader {
            pair_id: PAIR.to_string(),
            generation: 7,
            canonical_root: Some(PathBuf::from("/old")),
            saved_at: 1234,
            ..SnapshotHeader::default()
        };
        state::save_snapshot(&case.state, &entries, &header).unwrap();
        case.interrupted(Phase::Committing);

        settle(&case.state, true).unwrap();

        let saved = state::load_entries_with_format(&case.state).unwrap();
        assert_eq!(saved.entries, entries);
        let flagged = SnapshotHeader {
            reconcile_required: true,
            pending_checkpoint: Some("attempt".to_string()),
            ..header
        };
        assert_eq!(saved.header, Some(flagged));

        // Older snapshots have no header to flag.
        fs::write(&case.state, state::encode_v1(&entries)).unwrap();
        case.interrupted(Phase::Committing);
        settle(&case.state, true).unwrap();
        let saved = state::load_entries_with_format(&case.state).unwrap();
        assert_eq!(saved.entries.len(), 1);
        assert!(saved.header.unwrap().reconcile_required);
    }

    #[test]
    fn descriptions_say_what_happened_and_what_to_do() {
        let describe = |phase, operations, done| {
            let mut session = side(2, &[phase]);
            session.interrupted[0].operations = operations;
            session.interrupted[0].done = done;
            Status {
                interrupted: session.interrupted,
                ..Status::default()
            }
            .describe(
                "local",
                Some("duet peer"),
                Some("duet recover --clear peer"),
            )
        };
        assert_eq!(
            describe(Phase::Prepared, 5, 0),
            "A sync was interrupted on the local side.\n\
             It was still preparing, so no files were changed.\n\
             \n\
             Next: run this to recover automatically:\n  \
             duet peer"
        );
        assert_eq!(
            describe(Phase::Committing, 5, 2),
            "A sync was interrupted on the local side.\n\
             It was applying changes: at least 2 of 5 changes done.\n\
             \n\
             Next: run this to recover automatically:\n  \
             duet peer"
        );
        assert!(describe(Phase::Committed, 1, 1).contains("applied everything (1 change)"));
        assert!(describe(Phase::Finished, 0, 0).contains("saved both snapshots"));

        let nothing = Status::default();
        assert_eq!(
            nothing.describe(
                "remote",
                Some("duet peer"),
                Some("duet recover --clear --remote peer")
            ),
            "Nothing to recover on the remote side."
        );
        assert_eq!(nothing.describe_cleared(), "Cleared.");
        let flagged = Status {
            needs_reconciliation: true,
            ..nothing.clone()
        };
        let text = flagged.describe(
            "local",
            Some("duet peer"),
            Some("duet recover --clear peer"),
        );
        assert!(text.contains("compares both sides in full"), "{}", text);
        assert!(text.ends_with("Next:\n  duet peer"), "{}", text);
        let text_unknown = flagged.describe("local", None, None);
        assert!(
            text_unknown.ends_with("Next: run duet on this profile."),
            "{}",
            text_unknown
        );
        let unusable = Status {
            unusable: vec!["the journal is damaged".to_string()],
            ..nothing
        };
        let text = unusable.describe(
            "local",
            Some("duet peer"),
            Some("duet recover --clear peer"),
        );
        assert!(text.contains("but the journal is damaged."), "{}", text);
        assert!(text.contains("\n  duet recover --clear peer"), "{}", text);
    }
}
