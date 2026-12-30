//! What each side checks and holds before a sync may trust its saved snapshot:
//! an exclusive lock, the sync root it describes, and the peer it was saved with.

use std::fs::File;
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use color_eyre::eyre::{eyre, Result, WrapErr};
use serde::{Deserialize, Serialize};

use crate::actions::Action;
use crate::recovery::{self, Interrupted};
use crate::root::SyncRoot;
use crate::scan::{Change, DirEntryWithMeta};
use crate::state::{self, SnapshotHeader, SnapshotSummary};
use crate::{sync, utils};

/// Deleting fewer files than this is not treated as a bulk deletion, unless nothing
/// tracked would be left.
const BULK_DELETE_MIN_FILES: usize = 10;

/// Exclusive use of a state file, held until dropped or until the process exits.
///
/// The lock file is left behind: deleting it would let a waiting process and a new
/// one hold locks on different files.
#[derive(Debug)]
pub struct StateLock {
    path: PathBuf,
    /// `None` where the filesystem cannot lock files.
    file: Option<File>,
}

impl StateLock {
    /// Fail at once if another process, or another lock in this one, holds it. Warn
    /// where the filesystem cannot lock files; a server's warning reaches the client's
    /// terminal through its inherited stderr.
    pub fn acquire(state: &Path) -> Result<Self> {
        let lock = Self::acquire_with(state, |file| {
            utils::flock(file, libc::LOCK_EX | libc::LOCK_NB)
        })?;
        if let Some(warning) = lock.warning(state) {
            eprintln!("{warning}");
        }
        Ok(lock)
    }

    fn acquire_with(state: &Path, flock: impl Fn(&File) -> io::Result<()>) -> Result<Self> {
        let path = lock_path(state)?;
        if let Some(parent) = path.parent().filter(|path| !path.as_os_str().is_empty()) {
            sync::create_dir_all_durable(parent).wrap_err_with(|| {
                format!("unable to create state directory {}", parent.display())
            })?;
        }
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .mode(0o600)
            .open(&path)
            .wrap_err_with(|| format!("unable to open state lock {}", path.display()))?;
        let file = match flock(&file) {
            Ok(()) => Some(file),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                return Err(eyre!(
                    "another duet operation is already running for this state file: {}",
                    state.display()
                ));
            }
            Err(error) if utils::is_unsupported(&error) => None,
            Err(error) => {
                return Err(error)
                    .wrap_err_with(|| format!("unable to lock state file {}", state.display()));
            }
        };
        Ok(Self { path, file })
    }

    pub fn covers(&self, state: &Path) -> bool {
        lock_path(state).map_or(false, |path| path == self.path)
    }

    fn warning(&self, state: &Path) -> Option<String> {
        self.file.is_none().then(|| {
            format!(
                "Warning: the filesystem holding the state file {} does not support locks; do \
                 not run duet for this profile more than once at a time.",
                state.display()
            )
        })
    }
}

impl Drop for StateLock {
    fn drop(&mut self) {
        // Closing the file is not enough while a process that is just being started has a
        // copy of its descriptor.
        if let Some(file) = &self.file {
            let _ = utils::flock(file, libc::LOCK_UN);
        }
    }
}

fn lock_path(state: &Path) -> Result<PathBuf> {
    let name = state
        .file_name()
        .ok_or_else(|| eyre!("state path {} has no file name", state.display()))?;
    let mut lock = std::ffi::OsString::from(".");
    lock.push(name);
    lock.push(".duet-lock");
    Ok(state.with_file_name(lock))
}

/// Resolve symlinks in a sync root, so that the snapshot records which directory it
/// describes, and open it. Everything until the end of the sync uses this handle, even
/// if something else takes the place of the directory.
pub fn open_root(base: &Path) -> Result<SyncRoot> {
    let root = base
        .canonicalize()
        .wrap_err_with(|| format!("unable to resolve sync root {}", base.display()))?;
    if !root.is_dir() {
        return Err(eyre!("sync root {} is not a directory", root.display()));
    }
    if root.to_str().is_none() {
        // Snapshots cannot store it, which would only surface after applying.
        return Err(eyre!("sync root {} is not valid UTF-8", root.display()));
    }
    SyncRoot::open_resolved(&root, base)
}

/// What one side found when it opened its state, before scanning anything.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateSession {
    pub canonical_root: PathBuf,
    /// `None` if no snapshot was ever saved.
    pub snapshot: Option<SnapshotSummary>,
    /// The syncs that did not get to their end.
    pub interrupted: Vec<Interrupted>,
}

impl StateSession {
    /// Check everything that must hold before `root` is scanned.
    pub fn open(state: &Path, root: &SyncRoot, mountpoints: &[PathBuf]) -> Result<Self> {
        check_mountpoints(root, mountpoints)?;
        Ok(Self {
            canonical_root: root.path().to_path_buf(),
            snapshot: state::load_summary(state)?,
            interrupted: recovery::inspect(state)?,
        })
    }

    pub fn header(&self) -> Option<&SnapshotHeader> {
        self.snapshot.as_ref()?.header.as_ref()
    }

    /// The root the snapshot was saved for, if it is a different one.
    fn previous_root(&self) -> Option<&Path> {
        self.header()?
            .canonical_root
            .as_deref()
            .filter(|root| *root != self.canonical_root)
    }

    pub fn root_changed(&self) -> bool {
        self.previous_root().is_some()
    }

    pub fn check_root(&self, side: &str, allow_change: bool) -> Result<()> {
        match self.previous_root() {
            Some(previous) if !allow_change => Err(crate::sync_error::advised_error(
                format!(
                    "the {side} sync root changed from {} to {}",
                    previous.display(),
                    self.canonical_root.display()
                ),
                crate::sync_error::Advice::hint(
                    "The saved snapshot describes the old root, so syncing now could delete or \
                     overwrite the wrong files. Check the profile and any symlinks or mounts, \
                     or pass --allow-root-change to use the snapshot with the new root.",
                ),
            )),
            _ => Ok(()),
        }
    }
}

fn check_mountpoints(root: &SyncRoot, mountpoints: &[PathBuf]) -> Result<()> {
    for mountpoint in mountpoints {
        sync::validate_scan_path(mountpoint)?;
        let path = root.path().join(mountpoint);
        if !root
            .relative_path_exists(mountpoint)
            .wrap_err_with(|| format!("unable to check mountpoint {}", path.display()))?
        {
            return Err(eyre!(
                "required mountpoint {} is missing; refusing to scan {}, because a filesystem \
                 may not be mounted",
                path.display(),
                root.path().display()
            ));
        }
    }
    Ok(())
}

/// Identifies the common baseline that a pair of snapshots describes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairGeneration {
    pub pair_id: String,
    pub generation: u64,
}

impl PairGeneration {
    /// Agree on the pair that both snapshots belong to, at the last generation of either.
    /// A snapshot without a pair id, from an older release or an interrupted first save,
    /// joins the other's pair.
    pub fn agree(local: &StateSession, remote: &StateSession) -> Result<Self> {
        match (Self::of(local.header()), Self::of(remote.header())) {
            (Some(local), Some(remote)) if local.pair_id != remote.pair_id => Err(eyre!(
                "the local and remote snapshots were not saved by the same pair of replicas. \
                 Restore the matching snapshot, or remove both to start over"
            )),
            (Some(local), Some(remote)) if local.generation < remote.generation => Ok(remote),
            (Some(pair), _) | (None, Some(pair)) => Ok(pair),
            (None, None) => Ok(Self {
                pair_id: utils::random_hex_id()?,
                generation: 0,
            }),
        }
    }

    /// Whether the snapshots do not describe the same sync, so that a difference between
    /// a side and its snapshot says nothing about which side changed.
    pub fn out_of_step(local: &StateSession, remote: &StateSession) -> bool {
        // Even a snapshot without entries records a sync that the other side forgot.
        local.snapshot.is_some() != remote.snapshot.is_some()
            || matches!(
                (Self::of(local.header()), Self::of(remote.header())),
                (Some(local), Some(remote)) if local.generation != remote.generation
            )
    }

    fn of(header: Option<&SnapshotHeader>) -> Option<Self> {
        header
            .filter(|header| !header.pair_id.is_empty())
            .map(|header| Self {
                pair_id: header.pair_id.clone(),
                generation: header.generation,
            })
    }

    /// The generation of a snapshot saved after committing changes.
    pub fn next(&self) -> Result<Self> {
        let generation = self.generation.checked_add(1).ok_or_else(|| {
            eyre!("the snapshots are at the last possible generation. Remove both to start over")
        })?;
        Ok(Self {
            pair_id: self.pair_id.clone(),
            generation,
        })
    }

    /// The generation of a snapshot saved without any changes. Only a pair that was
    /// never saved gets a new one.
    pub fn unchanged(&self) -> Self {
        Self {
            pair_id: self.pair_id.clone(),
            generation: self.generation.max(1),
        }
    }

    /// Whether a side's snapshot already records this pair.
    pub fn is_recorded_by(&self, side: &StateSession) -> bool {
        Self::of(side.header()).as_ref() == Some(self)
    }

    /// The header of a snapshot that both sides save with this generation. They agree
    /// again from then on, whatever happened before.
    pub fn header(&self, root: &Path, saved_at: i64) -> SnapshotHeader {
        SnapshotHeader {
            pair_id: self.pair_id.clone(),
            generation: self.generation,
            canonical_root: Some(root.to_path_buf()),
            saved_at,
            pending_checkpoint: None,
            reconcile_required: false,
        }
    }
}

/// How many entries of some kind there are, and how many of them are not directories.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EntryCounts {
    pub entries: usize,
    pub files: usize,
}

impl EntryCounts {
    pub fn of<'a>(entries: impl IntoIterator<Item = &'a DirEntryWithMeta>) -> Self {
        entries
            .into_iter()
            .fold(Self::default(), |counts, entry| Self {
                entries: counts.entries + 1,
                files: counts.files + usize::from(!entry.is_dir()),
            })
    }

    fn without(self, other: Self) -> Self {
        Self {
            entries: self.entries.saturating_sub(other.entries),
            files: self.files.saturating_sub(other.files),
        }
    }
}

/// How much of what one side still has a plan would delete there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PlannedDeletions {
    deleted: EntryCounts,
    present: EntryCounts,
}

impl PlannedDeletions {
    /// `tracked` counts the baseline entries in scope, `changes` are the side's own
    /// changes since then, and `actions` are seen from that side.
    pub fn count<'a>(
        tracked: EntryCounts,
        changes: &[Change],
        actions: impl Iterator<Item = &'a Action>,
    ) -> Self {
        fn removed(change: &Change) -> Option<&DirEntryWithMeta> {
            match change {
                Change::Removed(entry) => Some(entry),
                _ => None,
            }
        }
        Self {
            deleted: EntryCounts::of(actions.filter_map(|action| match action {
                Action::Local(change) | Action::ResolvedLocal(_, change) => removed(change),
                _ => None,
            })),
            present: tracked.without(EntryCounts::of(changes.iter().filter_map(removed))),
        }
    }

    /// Explain why this looks like a lost filesystem rather than a routine cleanup.
    pub fn bulk_deletion(&self, side: &str) -> Option<String> {
        let Self { deleted, present } = *self;
        if deleted.entries > 0 && deleted.entries >= present.entries {
            Some(format!(
                "this sync would delete everything it tracks on the {side} side ({} files, {} \
                 directories)",
                deleted.files,
                deleted.entries - deleted.files
            ))
        } else if deleted.files >= BULK_DELETE_MIN_FILES
            && deleted.files >= present.files.saturating_sub(deleted.files)
        {
            Some(format!(
                "this sync would delete {} of {} tracked files on the {side} side",
                deleted.files, present.files
            ))
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn state_lock_is_exclusive_private_and_released_on_drop() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("remotes/peer");

        let lock = StateLock::acquire(&state).unwrap();
        assert_eq!(lock.warning(&state), None);
        assert!(lock.covers(&state));
        assert!(!lock.covers(&dir.path().join("remotes/other")));
        let path = dir.path().join("remotes/.peer.duet-lock");
        let mode = path.metadata().unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);

        let error = StateLock::acquire(&state).unwrap_err().to_string();
        assert!(
            error.contains("another duet operation is already running for this state file"),
            "{}",
            error
        );
        StateLock::acquire(&dir.path().join("remotes/other")).unwrap();

        drop(lock);
        assert!(path.exists());
        StateLock::acquire(&state).unwrap();
    }

    #[test]
    fn only_missing_lock_support_is_tolerated() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join("state");
        let acquire =
            |code| StateLock::acquire_with(&state, |_| Err(io::Error::from_raw_os_error(code)));

        for code in [libc::ENOSYS, libc::EOPNOTSUPP] {
            let warning = acquire(code).unwrap().warning(&state).unwrap();
            assert!(warning.contains("does not support locks"), "{}", warning);
        }
        for code in [libc::ENOLCK, libc::EIO] {
            assert!(acquire(code).is_err());
        }
    }

    fn session(header: Option<(&str, u64)>) -> StateSession {
        StateSession {
            canonical_root: PathBuf::from("/root"),
            snapshot: Some(SnapshotSummary {
                header: header.map(|(pair_id, generation)| SnapshotHeader {
                    pair_id: pair_id.to_string(),
                    generation,
                    ..SnapshotHeader::default()
                }),
            }),
            interrupted: Vec::new(),
        }
    }

    fn missing() -> StateSession {
        StateSession {
            snapshot: None,
            ..session(None)
        }
    }

    #[test]
    fn snapshots_agree_on_a_pair_only_if_they_may_share_a_baseline() {
        let agree = |a: &StateSession, b: &StateSession| {
            let forward = PairGeneration::agree(a, b);
            let backward = PairGeneration::agree(b, a);
            assert_eq!(forward.is_ok(), backward.is_ok());
            forward
        };
        let saved = session(Some(("a", 3)));

        let pair = agree(&saved, &saved).unwrap();
        assert_eq!((pair.pair_id.as_str(), pair.generation), ("a", 3));
        assert_eq!(pair.next().unwrap().generation, 4);
        let last = session(Some(("a", u64::MAX)));
        assert!(agree(&last, &last).unwrap().next().is_err());
        assert_eq!(pair.unchanged(), pair);
        assert!(pair.is_recorded_by(&saved));

        // Snapshots from before headers, and ones that never took part in a sync.
        for unpaired in [session(None), session(Some(("", 0)))] {
            assert_eq!(agree(&saved, &unpaired).unwrap(), pair);
            assert!(!pair.is_recorded_by(&unpaired));
            assert_eq!(agree(&unpaired, &unpaired).unwrap().generation, 0);
        }

        let new = agree(&missing(), &missing()).unwrap();
        assert_eq!((new.pair_id.len(), new.generation), (32, 0));
        assert_eq!(new.next().unwrap().generation, 1);
        assert_eq!(new.unchanged().generation, 1);

        assert!(agree(&saved, &session(Some(("b", 3)))).is_err());
        // Recovery continues after the last generation of either side.
        assert_eq!(agree(&saved, &session(Some(("a", 2)))).unwrap(), pair);
        assert_eq!(agree(&saved, &missing()).unwrap(), pair);
        assert_eq!(agree(&session(None), &missing()).unwrap().generation, 0);
    }

    #[test]
    fn snapshots_are_out_of_step_unless_they_describe_the_same_sync() {
        let saved = session(Some(("a", 3)));
        for (other, expected) in [
            (session(Some(("a", 3))), false),
            (session(Some(("a", 2))), true),
            (missing(), true),
            // One of the sides was saved by a release without generations.
            (session(None), false),
        ] {
            assert_eq!(PairGeneration::out_of_step(&saved, &other), expected);
            assert_eq!(PairGeneration::out_of_step(&other, &saved), expected);
        }
        assert!(!PairGeneration::out_of_step(&missing(), &missing()));
        assert!(PairGeneration::out_of_step(&session(None), &missing()));
    }

    #[test]
    fn saving_a_generation_settles_the_snapshot() {
        let pair = PairGeneration {
            pair_id: "a".to_string(),
            generation: 3,
        };
        let header = pair.header(Path::new("/root"), 5);
        assert!(!header.needs_reconciliation());
        assert_eq!((header.generation, header.saved_at), (3, 5));
    }

    #[test]
    fn bulk_deletion_needs_every_entry_or_half_of_many_files() {
        // Pairs of files and directories.
        for (deleted, present, bulk) in [
            ((0, 0), (0, 0), false),
            ((0, 0), (5, 0), false),
            ((1, 0), (1, 0), true),
            ((9, 0), (10, 0), false),
            ((10, 0), (20, 0), true),
            ((10, 0), (21, 0), false),
            ((500, 0), (1000, 0), true),
            // Directories matter only when nothing would be left.
            ((0, 2), (0, 2), true),
            ((0, 20), (0, 21), false),
            ((0, 20), (1, 20), false),
            ((1, 0), (1, 1), false),
            ((10, 0), (20, 100), true),
            ((9, 100), (18, 100), false),
        ] {
            let counts = |(files, directories)| EntryCounts {
                entries: files + directories,
                files,
            };
            let deletions = PlannedDeletions {
                deleted: counts(deleted),
                present: counts(present),
            };
            assert_eq!(
                deletions.bulk_deletion("local").is_some(),
                bulk,
                "{:?}",
                deletions
            );
        }
    }

    #[test]
    fn deletions_count_entries_still_present_on_that_side() {
        let file = |name: &str| DirEntryWithMeta::test_file(PathBuf::from(name), 1);
        let removed = |name: &str| Change::Removed(file(name));
        let actions = [
            Action::Local(removed("a")),
            Action::Local(Change::Removed(DirEntryWithMeta::test_dir(PathBuf::from(
                "dir",
            )))),
            Action::Local(Change::Added(file("new"))),
            Action::Remote(removed("b")),
            Action::Identical(removed("c"), removed("c")),
        ];
        // Three files and two directories were tracked; this side already lost "b" and
        // "c" itself.
        let changes = [removed("b"), removed("c")];
        let tracked = EntryCounts {
            entries: 5,
            files: 3,
        };

        let deletions = PlannedDeletions::count(tracked, &changes, actions.iter());

        assert_eq!(
            deletions,
            PlannedDeletions {
                deleted: EntryCounts {
                    entries: 2,
                    files: 1
                },
                present: EntryCounts {
                    entries: 3,
                    files: 1
                },
            }
        );
    }

    #[test]
    fn roots_notice_changes_of_the_configured_and_the_resolved_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().canonicalize().unwrap().join(name);
        let link = |target: &str| {
            let _ = std::fs::remove_file(path("link"));
            std::os::unix::fs::symlink(path(target), path("link")).unwrap();
        };
        for name in ["first", "second"] {
            std::fs::create_dir(path(name)).unwrap();
        }
        link("first");
        let root = open_root(&path("link")).unwrap();
        assert_eq!(root.path(), path("first"));
        root.verify_in_place().unwrap();
        let assert_replaced = |name: &str| {
            let error = root.verify_in_place().unwrap_err().to_string();
            let expected = format!("{} was replaced during the sync", path(name).display());
            assert!(error.contains(&expected), "{}", error);
        };

        link("second");
        assert_replaced("link");
        link("first");
        root.verify_in_place().unwrap();

        // The link follows the directory, but the recorded path no longer names it.
        std::fs::rename(path("first"), path("moved")).unwrap();
        std::fs::create_dir(path("first")).unwrap();
        link("moved");
        assert_replaced("first");
    }
}
