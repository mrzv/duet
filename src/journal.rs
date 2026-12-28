//! The journal that each side keeps next to its state file while it applies changes.
//!
//! It outlives a crash, and tells the next run whether the sync touched any files, what
//! temporary files it owns, and which directory modes it has to restore. It has one
//! record per line:
//!
//! 1. What the attempt is about, including everything it wants to change on this side,
//!    and a digest of all that.
//! 2. One slot of a fixed size for each phase that follows, filled in place.
//! 3. What the attempt did so far, appended as it goes.
//!
//! Each slot and each appended record has a digest that also covers the previous one, and
//! the first of either covers the digest of the first part. Recovery changes modes and
//! removes files because of these records, so it must not act on damaged ones. Names from the file system are JSON strings, so that none can look like a record.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use blake2_rfc::blake2b::Blake2b;
use color_eyre::eyre::{eyre, Report, Result, WrapErr};
use serde::{Deserialize, Serialize};

use crate::actions::Action;
use crate::root::{cvt, fstatat_nofollow, openat_file, SyncRoot};
use crate::scan::{Change, DirEntryWithMeta as Entry};
use crate::session::PairGeneration;
use crate::state::is_pair_id;
use crate::sync::{
    self, applied_change, duration_us, DirectoryIdentity, FileIdentity,
    StagedMarkerLifecycleProfile,
};
use crate::sync_error::display_path;

const MAGIC: &str = "duet-journal-v4\n";
const OLD_MAGIC_PREFIX: &str = "duet-apply-attempt-";
const SLOT_PREFIX: &str = "phase-slot: ";
const SLOT_DOMAIN: &[u8] = b"duet journal phase slot v4\0";
const HEADER_DOMAIN: &[u8] = b"duet journal header v4\0";
const RECORD_DOMAIN: &[u8] = b"duet journal record v4\0";
/// How much of its digest each appended record ends with, in hexadecimal digits.
const RECORD_TAG_DIGITS: usize = 32;
/// Longer than any path, even if each of its bytes needs an escape sequence.
const MAX_LINE_BYTES: usize = 64 * 1024;
const NAME_MAX: usize = 255;
const NONCE_DIGITS: usize = 16;
pub(crate) const STAGE_PREFIX: &str = ".duet-stage-";
pub(crate) const PRUNE_PREFIX: &str = ".duet-prune-";

/// How far one side got with applying the changes of a wave.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum Phase {
    /// Receiving files into a staging directory.
    Preparing,
    /// Everything is staged. No synchronized file has been touched.
    Prepared,
    Committing,
    /// All changes are durable, and nothing temporary is left.
    Committed,
    StateSave,
    /// Both sides have saved their snapshots.
    Finished,
}

/// The phases after the first, which have a slot each.
const SLOT_PHASES: [Phase; 5] = [
    Phase::Prepared,
    Phase::Committing,
    Phase::Committed,
    Phase::StateSave,
    Phase::Finished,
];

impl Phase {
    fn as_str(self) -> &'static str {
        match self {
            Self::Preparing => "preparing",
            Self::Prepared => "prepared",
            Self::Committing => "committing",
            Self::Committed => "committed",
            Self::StateSave => "state-save",
            Self::Finished => "finished",
        }
    }

    /// Whether synchronized files may have changed.
    pub fn may_have_changed_files(self) -> bool {
        self >= Self::Committing
    }
}

/// The mode that a directory has for a while, and the one to leave it with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DirMode {
    pub identity: DirectoryIdentity,
    pub temporary: u32,
    pub intended: u32,
}

impl DirMode {
    /// Whether a directory with this mode still has to get the intended one.
    pub fn is_temporary(&self, mode: u32) -> bool {
        // Setting a mode may clear this bit for some groups.
        self.temporary != self.intended
            && [self.temporary, self.temporary & !0o2000].contains(&(mode & 0o7777))
    }
}

/// Everything a journal says. This holds an entry for each temporary file and directory
/// mode, which recovery needs to look up, but only counts the changes.
#[derive(Debug)]
pub(crate) struct Contents {
    pub root: PathBuf,
    pub root_identity: DirectoryIdentity,
    pub attempt_id: String,
    pub pair_id: String,
    pub target_generation: u64,
    pub phase: Phase,
    /// The changes planned for this side, and how many are known to have been applied.
    pub operations: u64,
    pub done: u64,
    pub stage_name: Option<String>,
    /// Missing if the attempt stopped while it created the staging directory.
    pub stage: Option<DirectoryIdentity>,
    pub stage_entries: HashMap<String, FileIdentity>,
    /// The directories that may still have a temporary mode, relative to the root. Once the
    /// sync has committed, these are only the ones that recovery has changed since.
    pub dir_modes: BTreeMap<PathBuf, DirMode>,
    recovery_dir_modes: BTreeSet<PathBuf>,
    pub prunes: Vec<(PathBuf, DirectoryIdentity)>,
    slots: Slots,
    /// Of the last appended record, which covers everything other than the slots.
    records_digest: [u8; 32],
    /// Where the next record goes.
    length: u64,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Slots {
    offsets: [u64; SLOT_PHASES.len()],
    applied: usize,
    /// Of the last applied slot, or else of the header.
    digest: [u8; 32],
}

/// What a new journal records about its attempt.
pub(crate) struct NewJournal<'a> {
    pub side: &'a str,
    pub root: &'a SyncRoot,
    pub state: &'a Path,
    pub attempt_id: &'a str,
    /// What the snapshots will be saved as.
    pub pair: &'a PairGeneration,
    pub actions: &'a [Action],
}

impl NewJournal<'_> {
    /// Create the journal in the `Preparing` phase. It appears complete or not at all.
    pub fn create(&self) -> Result<()> {
        let path = journal_path(self.state)?;
        let parent = parent_of(&path);
        // Recovery must be able to move the journal aside.
        if quarantine_name(self.state, 0)?.len() > NAME_MAX {
            return Err(eyre!(
                "the name of the state file {} is too long",
                self.state.display()
            ));
        }
        sync::create_dir_all_durable(parent)?;
        if let Some(existing) = find(self.state)?.first() {
            return Err(eyre!(
                "an earlier sync was interrupted and has to be recovered first; it left {}",
                existing.display()
            ));
        }
        // Nothing refers to a draft, so one that a crash left behind has no meaning.
        let draft = path.with_file_name(format!("{}-new", name_of(&path)?));
        match fs::remove_file(&draft) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => {
                return Err(error)
                    .wrap_err_with(|| format!("unable to remove {}", draft.display()));
            }
            _ => {}
        }
        let result = (|| -> Result<()> {
            let mut file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
                .open(&draft)?;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
            let mut writer = BufWriter::new(&file);
            self.write(&mut writer)?;
            writer.flush()?;
            drop(writer);
            file.sync_all()?;
            scan_file(&mut file)?;
            fs::rename(&draft, &path)?;
            sync::sync_directory(parent)
        })();
        result.map_err(|error| {
            let _ = fs::remove_file(&draft);
            error.wrap_err(format!(
                "unable to create the recovery journal {}",
                path.display()
            ))
        })
    }

    fn write(&self, writer: &mut impl Write) -> Result<()> {
        let root = sync::directory_path_identity(self.root, self.root.path(), "sync root")?;
        let base_generation = self
            .pair
            .generation
            .checked_sub(1)
            .ok_or_else(|| eyre!("a sync cannot save generation 0"))?;
        let mut writer = HashingWriter {
            writer,
            hash: header_hash(),
        };
        let changes = || self.actions.iter().filter_map(applied_change);
        writer.write_all(MAGIC.as_bytes())?;
        writeln!(writer, "side: {}", quote(self.side)?)?;
        writeln!(
            writer,
            "root: {} {} {}",
            root.dev,
            root.ino,
            quote_path(self.root.path())?
        )?;
        writeln!(writer, "state: {}", quote_path(self.state)?)?;
        writeln!(writer, "attempt-id: {}", quote(self.attempt_id)?)?;
        writeln!(writer, "pair-id: {}", quote(&self.pair.pair_id)?)?;
        writeln!(writer, "base-generation: {}", base_generation)?;
        writeln!(writer, "target-generation: {}", self.pair.generation)?;
        writeln!(writer, "operation-count: {}", changes().count())?;
        for change in changes() {
            writeln!(writer, "operation: {}", describe_change(change)?)?;
        }
        let HashingWriter { writer, hash } = writer;
        writeln!(writer, "header-digest: {}", hex(&finalize(hash)))?;
        for (index, phase) in SLOT_PHASES.iter().enumerate() {
            writer.write_all(pending_slot(index, *phase).as_bytes())?;
        }
        Ok(())
    }
}

struct HashingWriter<W> {
    writer: W,
    hash: Blake2b,
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.writer.write(bytes)?;
        self.hash.update(&bytes[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

/// An open journal of a running attempt.
pub(crate) struct Journal {
    path: PathBuf,
    attempt_id: String,
    file: fs::File,
    identity: FileIdentity,
    length: u64,
    records_digest: [u8; 32],
    /// Whether it was opened after the sync had committed, which only recovery does to
    /// change modes.
    committed: bool,
    /// The directories that may still have a temporary mode.
    dir_modes: BTreeMap<PathBuf, DirMode>,
    done: u64,
}

impl Journal {
    pub fn open(state: &Path, attempt_id: &str) -> Result<Self> {
        Self::open_at(journal_path(state)?, attempt_id)
    }

    fn open_at(path: PathBuf, attempt_id: &str) -> Result<Self> {
        let mut file = open_journal(&path, true)?;
        let contents = scan_file(&mut file).map_err(|error| damaged(&path, error))?;
        if contents.attempt_id != attempt_id {
            return Err(eyre!(
                "the recovery journal {} belongs to another sync",
                path.display()
            ));
        }
        let metadata = file.metadata()?;
        if contents.length != metadata.len() {
            // Another record would continue the incomplete one.
            return Err(damaged(&path, eyre!("its last record is incomplete")));
        }
        let journal = Self {
            path,
            attempt_id: attempt_id.to_string(),
            file,
            identity: FileIdentity {
                dev: metadata.dev(),
                ino: metadata.ino(),
            },
            length: metadata.len(),
            records_digest: contents.records_digest,
            committed: contents.phase >= Phase::Committed,
            dir_modes: contents.dir_modes,
            done: contents.done,
        };
        journal.verify()?;
        Ok(journal)
    }

    /// Fail unless the path still names this very file, and only this handle wrote to it.
    fn verify(&self) -> Result<()> {
        let retained = self.file.metadata()?;
        let current = fs::symlink_metadata(&self.path)
            .wrap_err_with(|| format!("unable to inspect {}", self.path.display()))?;
        for metadata in [&retained, &current] {
            if !metadata.is_file()
                || (metadata.dev(), metadata.ino()) != (self.identity.dev, self.identity.ino)
                || metadata.len() != self.length
                || metadata.mode() & 0o7777 != 0o600
            {
                return Err(self.changed());
            }
        }
        Ok(())
    }

    fn append(&mut self, record: &str) -> Result<()> {
        let digest = record_digest(self.records_digest, record);
        let line = tagged_record(record, &digest);
        if line.len() > MAX_LINE_BYTES || record.contains(['\n', '\r', '\0']) {
            return Err(eyre!("invalid record for the recovery journal"));
        }
        self.verify()?;
        if let Err(error) = write_all_at(&self.file, line.as_bytes(), self.length) {
            // Readers tolerate an incomplete last line, but later records need this.
            let _ = self.file.set_len(self.length);
            return Err(error)
                .wrap_err_with(|| format!("unable to write to {}", self.path.display()));
        }
        self.length += line.len() as u64;
        self.records_digest = digest;
        Ok(())
    }

    pub fn sync(&mut self) -> Result<()> {
        self.verify()?;
        self.file
            .sync_all()
            .wrap_err_with(|| format!("unable to sync {}", self.path.display()))?;
        self.verify()
    }

    /// Announce a staging directory, so that recovery can find it whenever it appears.
    pub fn record_stage_name(&mut self, name: &str) -> Result<()> {
        self.append(&format!("stage-name: {}", quote(name)?))?;
        self.sync()
    }

    pub fn record_stage(&mut self, stage: DirectoryIdentity) -> Result<()> {
        self.append(&format!("stage: {} {}", stage.dev, stage.ino))?;
        self.sync()
    }

    pub fn record_stage_entry(&mut self, name: &str, entry: FileIdentity) -> Result<()> {
        self.append(&format!(
            "stage-entry: {} {} {}",
            entry.dev,
            entry.ino,
            quote(name)?
        ))
    }

    /// Record a directory mode before setting it, or after creating the directory.
    pub fn record_dir_mode(&mut self, path: &Path, mode: DirMode, durable: bool) -> Result<()> {
        if self.dir_modes.get(path) == Some(&mode) {
            return Ok(());
        }
        // The sync itself changes no more modes once it has committed.
        let key = if self.committed {
            "recovery-dir-mode"
        } else {
            "dir-mode"
        };
        self.append(&format!(
            "{key}: {} {} {:o} {:o} {}",
            mode.identity.dev,
            mode.identity.ino,
            mode.temporary,
            mode.intended,
            quote_path(path)?
        ))?;
        self.dir_modes.insert(path.to_path_buf(), mode);
        if durable {
            self.sync()?;
        }
        Ok(())
    }

    /// A directory has its intended mode, so that recovery has to leave it alone: if it has
    /// the temporary mode later on, that is someone else's choice. Record this right after
    /// setting the mode, and sync the directory before anything syncs the journal, so that
    /// this cannot outlast a crash that the mode does not.
    pub fn record_dir_mode_restored(
        &mut self,
        path: &Path,
        identity: DirectoryIdentity,
    ) -> Result<()> {
        if self.dir_modes.get(path).map(|mode| mode.identity) != Some(identity) {
            return Ok(());
        }
        self.append(&format!(
            "dir-mode-restored: {} {} {}",
            identity.dev,
            identity.ino,
            quote_path(path)?
        ))?;
        self.dir_modes.remove(path);
        Ok(())
    }

    /// Record a directory that is about to be renamed to `path` and then removed.
    pub fn record_prune(&mut self, path: &Path, identity: DirectoryIdentity) -> Result<()> {
        self.append(&format!(
            "prune: {} {} {}",
            identity.dev,
            identity.ino,
            quote_path(path)?
        ))?;
        self.sync()
    }

    /// Returns how many changes are done.
    pub fn record_done(&mut self, change: &Change) -> Result<u64> {
        self.append(&format!("done: {}", describe_change(change)?))?;
        self.done += 1;
        Ok(self.done)
    }

    /// Enter the phase after `current`.
    pub fn advance(&mut self, current: Phase) -> Result<()> {
        self.advance_with_hook(current, || Ok(()))
    }

    fn advance_with_hook(
        &mut self,
        current: Phase,
        after_sync: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        self.verify()?;
        let before = scan_file(&mut self.file).map_err(|error| damaged(&self.path, error))?;
        let slot = before.slots.applied;
        if before.records_digest != self.records_digest {
            return Err(self.changed());
        }
        if before.attempt_id != self.attempt_id || before.phase != current {
            return Err(eyre!(
                "the recovery journal {} is in an unexpected phase: {} instead of {}",
                self.path.display(),
                before.phase.as_str(),
                current.as_str()
            ));
        }
        let next = *SLOT_PHASES
            .get(slot)
            .ok_or_else(|| eyre!("no phase follows {}", current.as_str()))?;
        let line = applied_slot(slot, before.slots.digest, &self.attempt_id, next);
        self.verify()?;
        write_all_at(&self.file, line.as_bytes(), before.slots.offsets[slot])
            .and_then(|()| self.file.sync_all())
            .wrap_err_with(|| format!("unable to update {}", self.path.display()))?;
        after_sync()?;
        let after = scan_file(&mut self.file).map_err(|error| damaged(&self.path, error))?;
        if after.phase != next || after.records_digest != before.records_digest {
            return Err(self.changed());
        }
        self.verify()
    }

    fn changed(&self) -> Report {
        eyre!(
            "the recovery journal {} was changed or replaced during the sync",
            self.path.display()
        )
    }
}

/// The journal of a running attempt, shared by everything that has to record in it. It is
/// opened when first needed, and stays open from then on.
#[derive(Clone)]
pub(crate) struct AttemptJournal {
    state: PathBuf,
    attempt_id: String,
    journal: Arc<Mutex<Option<Journal>>>,
}

impl AttemptJournal {
    pub fn new(state: PathBuf, attempt_id: String) -> Self {
        Self {
            state,
            attempt_id,
            journal: Arc::new(Mutex::new(None)),
        }
    }

    fn opened(journal: Journal) -> Self {
        Self {
            state: journal.path.clone(),
            attempt_id: journal.attempt_id.clone(),
            journal: Arc::new(Mutex::new(Some(journal))),
        }
    }

    #[cfg(test)]
    pub fn state(&self) -> &Path {
        &self.state
    }

    pub fn write<T>(&self, write: impl FnOnce(&mut Journal) -> Result<T>) -> Result<T> {
        let mut journal = self
            .journal
            .lock()
            .map_err(|_| eyre!("an earlier write to the recovery journal panicked"))?;
        let journal = match &mut *journal {
            Some(journal) => journal,
            closed => closed.insert(Journal::open(&self.state, &self.attempt_id)?),
        };
        write(journal)
    }
}

/// Note that the snapshot is about to be saved.
pub(crate) fn start_state_save(
    state: &Path,
    attempt_id: &str,
) -> Result<StagedMarkerLifecycleProfile> {
    let started = Instant::now();
    Journal::open(state, attempt_id)?.advance(Phase::Committed)?;
    Ok(StagedMarkerLifecycleProfile {
        committed_to_state_save_us: duration_us(started.elapsed()),
        ..StagedMarkerLifecycleProfile::default()
    })
}

pub(crate) fn journal_path(state: &Path) -> Result<PathBuf> {
    Ok(state.with_file_name(format!(".{}.duet-apply", name_of(state)?)))
}

fn name_of(path: &Path) -> Result<String> {
    Ok(path
        .file_name()
        .ok_or_else(|| eyre!("{} has no file name", path.display()))?
        .to_string_lossy()
        .into_owned())
}

fn parent_of(path: &Path) -> &Path {
    sync::output_parent(path)
}

fn quarantine_name(state: &Path, nonce: u64) -> Result<String> {
    Ok(format!(".duet-q-{}-{:016x}", name_of(state)?, nonce))
}

/// Find the journals of a state file: the usual one, and any that was about to be removed.
pub(crate) fn find(state: &Path) -> Result<Vec<PathBuf>> {
    let path = journal_path(state)?;
    let parent = parent_of(&path);
    let search = || -> Result<Vec<PathBuf>> {
        let prefix = format!(".duet-q-{}-", name_of(state)?);
        let mut found = Vec::new();
        for entry in fs::read_dir(parent)? {
            let name = entry?.file_name();
            let name = name.to_string_lossy();
            // Other states may have names that start with this one.
            let quarantined = name.strip_prefix(&prefix).map_or(false, |nonce| {
                nonce.len() == NONCE_DIGITS
                    && nonce
                        .bytes()
                        .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            });
            if quarantined {
                found.push(parent.join(name.as_ref()));
            }
        }
        found.sort();
        match fs::symlink_metadata(&path) {
            Ok(_) => found.insert(0, path.clone()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        Ok(found)
    };
    if !parent.try_exists()? {
        return Ok(Vec::new());
    }
    search().wrap_err_with(|| {
        format!(
            "unable to look for recovery journals in {}",
            parent.display()
        )
    })
}

/// Read and check a whole journal.
pub(crate) fn read(path: &Path) -> Result<Contents> {
    let mut file = open_journal(path, false)?;
    let contents = scan_file(&mut file).map_err(|error| damaged(path, error))?;
    let (opened, current) = (file.metadata()?, fs::symlink_metadata(path)?);
    if (opened.dev(), opened.ino()) != (current.dev(), current.ino()) {
        return Err(eyre!("{} was replaced while reading it", path.display()));
    }
    Ok(contents)
}

fn open_journal(path: &Path, write: bool) -> Result<fs::File> {
    // A named pipe would otherwise wait for its other end.
    let file = fs::OpenOptions::new()
        .read(true)
        .write(write)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .wrap_err_with(|| format!("unable to open the recovery journal {}", path.display()))?;
    check_file_type(&file.metadata()?).map_err(|error| damaged(path, error))?;
    Ok(file)
}

fn check_file_type(metadata: &fs::Metadata) -> Result<()> {
    if !metadata.is_file() {
        return Err(eyre!("it is not a regular file"));
    }
    if metadata.mode() & 0o7777 != 0o600 {
        return Err(eyre!("its mode is not 0600"));
    }
    Ok(())
}

fn damaged(path: &Path, error: Report) -> Report {
    eyre!(
        "the recovery journal {} cannot be used: {:#}",
        display_path(path),
        error
    )
}

/// A journal that was moved out of the way in order to remove it, so that nothing can put
/// another file in its place between checking and removing it.
pub(crate) struct Quarantined {
    path: PathBuf,
    parent_path: PathBuf,
    parent: fs::File,
    /// Where to put it back. `None` if a crash had left it like this.
    source: Option<CString>,
    name: CString,
    file: fs::File,
    identity: FileIdentity,
    length: u64,
}

impl Quarantined {
    pub fn take(state: &Path, path: &Path) -> Result<Self> {
        Self::take_with_hook(state, path, None, |_| Ok(()))
    }

    fn take_with_hook(
        state: &Path,
        path: &Path,
        expected: Option<FileIdentity>,
        after_rename: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Self> {
        let parent_path = parent_of(path).to_path_buf();
        let parent = sync::open_directory_for_access(&parent_path)?;
        sync::verify_path_identity(&parent_path, &parent, "state directory")?;
        let name = component(path.file_name().unwrap_or_default())?;
        let file = openat_file(
            parent.as_raw_fd(),
            &name,
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
            0,
        )
        .wrap_err_with(|| format!("unable to open the recovery journal {}", path.display()))?;
        let metadata = file.metadata()?;
        check_file_type(&metadata).map_err(|error| damaged(path, error))?;
        let mut journal = Self {
            path: path.to_path_buf(),
            parent_path,
            parent,
            source: None,
            name,
            file,
            identity: FileIdentity {
                dev: metadata.dev(),
                ino: metadata.ino(),
            },
            length: metadata.len(),
        };
        if expected.map_or(false, |expected| expected != journal.identity) {
            return Err(journal.replaced());
        }
        journal.verify()?;
        if path == journal_path(state)? {
            let name = unused_name(&journal.parent, || {
                quarantine_name(state, sync::temp_nonce())
            })?;
            rename(journal.parent.as_raw_fd(), &journal.name, &name)?;
            journal.source = Some(std::mem::replace(&mut journal.name, name));
            let renamed = journal
                .parent_path
                .join(OsStr::from_bytes(journal.name.as_bytes()));
            if let Err(error) = after_rename(&renamed).and_then(|()| journal.verify()) {
                return Err(journal.put_back(error));
            }
        }
        Ok(journal)
    }

    fn replaced(&self) -> Report {
        eyre!(
            "the recovery journal {} was changed or replaced",
            self.path.display()
        )
    }

    fn verify(&self) -> Result<()> {
        let retained = self.file.metadata()?;
        let current = fstatat_nofollow(self.parent.as_raw_fd(), &self.name)?;
        #[allow(clippy::unnecessary_cast)]
        let current = (
            current.st_mode as u32,
            current.st_dev as u64,
            current.st_ino as u64,
            current.st_size as u64,
        );
        let expected = (
            libc::S_IFREG as u32 | 0o600,
            self.identity.dev,
            self.identity.ino,
            self.length,
        );
        let retained = (
            retained.mode(),
            retained.dev(),
            retained.ino(),
            retained.len(),
        );
        if retained != expected || current != expected {
            return Err(self.replaced());
        }
        match &self.source {
            Some(source) if exists(&self.parent, source)? => Err(self.replaced()),
            _ => Ok(()),
        }
    }

    pub fn read(&mut self) -> Result<Contents> {
        self.verify()?;
        let contents = scan_file(&mut self.file).map_err(|error| damaged(&self.path, error))?;
        self.verify()?;
        Ok(contents)
    }

    /// Clean up what the journal lists. The cleanup may have to record what it does, in
    /// case that it does not get to its end either.
    pub fn clean_up(
        &mut self,
        contents: &Contents,
        clean_up: impl FnOnce(&AttemptJournal) -> Result<()>,
    ) -> Result<()> {
        self.verify()?;
        let path = self
            .parent_path
            .join(OsStr::from_bytes(self.name.as_bytes()));
        if contents.length != self.length {
            // Another record would continue the incomplete last one.
            open_journal(&path, true)?.set_len(contents.length)?;
            self.length = contents.length;
        }
        let journal = Journal::open_at(path, &contents.attempt_id)?;
        if journal.identity != self.identity {
            return Err(self.replaced());
        }
        let journal = AttemptJournal::opened(journal);
        let result = clean_up(&journal);
        let records_digest = journal.write(|journal| {
            self.length = journal.length;
            Ok(journal.records_digest)
        })?;
        result?;
        let after = self.read()?;
        if after.records_digest != records_digest || after.slots != contents.slots {
            return Err(self.replaced());
        }
        Ok(())
    }

    /// Give up on removing the journal because of `error`, which this returns.
    pub fn put_back(self, error: Report) -> Report {
        self.put_back_with(error, sync_parent)
    }

    fn put_back_with(self, error: Report, sync: impl FnOnce(&Self) -> Result<()>) -> Report {
        let restore = || -> Result<()> {
            let Some(source) = &self.source else {
                return Ok(());
            };
            // Whatever is there now, it must not replace something else.
            if exists(&self.parent, source)? {
                return Err(self.replaced());
            }
            rename(self.parent.as_raw_fd(), &self.name, source)?;
            sync(&self)
        };
        match restore() {
            Ok(()) => error,
            Err(restore) => eyre!(
                "{:#}; unable to put the recovery journal back: {:#}",
                error,
                restore
            ),
        }
    }

    pub fn remove(self) -> Result<()> {
        self.remove_timed().map(|_| ())
    }

    /// Returns how long it took to remove the journal, and to make that durable.
    fn remove_timed(self) -> Result<(Duration, Duration)> {
        let started = Instant::now();
        if let Err(error) = self.unlink() {
            return Err(self.put_back(error));
        }
        let unlinked = started.elapsed();
        sync_parent(&self)?;
        Ok((unlinked, started.elapsed() - unlinked))
    }

    fn unlink(&self) -> Result<()> {
        self.verify()?;
        sync::unlinkat(self.parent.as_raw_fd(), &self.name, 0)
            .wrap_err_with(|| format!("unable to remove {}", self.path.display()))
    }
}

fn sync_parent(journal: &Quarantined) -> Result<()> {
    sync::sync_retained_directory(
        &journal.parent_path,
        &journal.parent,
        None,
        None,
        "state directory",
    )
}

/// Remove the journal once both sides have saved their snapshots.
pub(crate) fn finish(state: &Path, attempt_id: &str) -> Result<StagedMarkerLifecycleProfile> {
    let started = Instant::now();
    let mut journal = Journal::open(state, attempt_id)?;
    journal.advance(Phase::StateSave)?;
    let advanced = started.elapsed();
    let mut quarantined =
        Quarantined::take_with_hook(state, &journal.path, Some(journal.identity), |_| Ok(()))?;
    if let Err(error) = quarantined.read() {
        return Err(quarantined.put_back(error));
    }
    let (unlinked, synced) = quarantined.remove_timed()?;
    Ok(StagedMarkerLifecycleProfile {
        state_save_to_finished_us: duration_us(advanced),
        marker_unlink_us: duration_us(unlinked),
        marker_parent_sync_us: duration_us(synced),
        ..StagedMarkerLifecycleProfile::default()
    })
}

/// Move a journal that cannot be used to where `find` ignores it. Returns its new path.
pub(crate) fn set_aside(state: &Path, path: &Path) -> Result<PathBuf> {
    let parent_path = parent_of(path);
    let parent = sync::open_directory_for_access(parent_path)?;
    let name = unused_name(&parent, || {
        Ok(format!(
            ".duet-damaged-{:016x}-{}",
            sync::temp_nonce(),
            name_of(state)?.chars().take(40).collect::<String>()
        ))
    })?;
    rename(
        parent.as_raw_fd(),
        &component(path.file_name().unwrap_or_default())?,
        &name,
    )
    .wrap_err_with(|| format!("unable to move {} aside", path.display()))?;
    sync::sync_retained_directory(parent_path, &parent, None, None, "state directory")?;
    Ok(parent_path.join(OsStr::from_bytes(name.as_bytes())))
}

fn component(name: &OsStr) -> Result<CString> {
    sync::path_component_cstring(name, "recovery journal name")
}

fn exists(parent: &fs::File, name: &CString) -> io::Result<bool> {
    match fstatat_nofollow(parent.as_raw_fd(), name) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

fn unused_name(parent: &fs::File, choose: impl Fn() -> Result<String>) -> Result<CString> {
    for _ in 0..64 {
        let name = CString::new(choose()?)?;
        if !exists(parent, &name)? {
            return Ok(name);
        }
    }
    Err(eyre!("unable to choose a name for the recovery journal"))
}

fn rename(directory: RawFd, from: &CString, to: &CString) -> io::Result<()> {
    cvt(unsafe { libc::renameat(directory, from.as_ptr(), directory, to.as_ptr()) })
}

fn write_all_at(file: &fs::File, mut bytes: &[u8], mut offset: u64) -> io::Result<()> {
    while !bytes.is_empty() {
        let written = file.write_at(bytes, offset)?;
        if written == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[written..];
        offset += written as u64;
    }
    Ok(())
}

fn quote(text: &str) -> Result<String> {
    Ok(serde_json::to_string(text)?)
}

fn quote_path(path: &Path) -> Result<String> {
    quote(
        path.to_str()
            .ok_or_else(|| eyre!("{} is not valid UTF-8", path.display()))?,
    )
}

fn describe_change(change: &Change) -> Result<String> {
    Ok(format!(
        "{} {}",
        operation(change),
        quote_path(change.path())?
    ))
}

fn operation(change: &Change) -> &'static str {
    let of = |entry: &Entry, dir, symlink, file| {
        if entry.is_dir() {
            dir
        } else if entry.is_symlink() {
            symlink
        } else {
            file
        }
    };
    match change {
        Change::Added(entry) => of(entry, "add-dir", "add-symlink", "add-file"),
        Change::Removed(entry) => of(entry, "remove-dir", "remove-symlink", "remove-file"),
        Change::Modified(old, new) if old.is_file() && new.is_file() => {
            if old.same_contents(new) {
                "modify-metadata"
            } else {
                "modify-file"
            }
        }
        Change::Modified(old, new) if old.is_dir() && new.is_dir() => "modify-metadata",
        Change::Modified(old, new) if old.is_symlink() && new.is_symlink() => "modify-symlink",
        Change::Modified(_, _) => "replace",
    }
}

fn slot_digest(index: usize, previous: [u8; 32], attempt_id: &str, phase: Phase) -> [u8; 32] {
    let mut hash = Blake2b::new(32);
    hash.update(SLOT_DOMAIN);
    hash.update(&(index as u64).to_be_bytes());
    hash.update(&previous);
    hash.update(attempt_id.as_bytes());
    hash.update(phase.as_str().as_bytes());
    finalize(hash)
}

fn header_hash() -> Blake2b {
    let mut hash = Blake2b::new(32);
    hash.update(HEADER_DOMAIN);
    hash
}

fn record_digest(previous: [u8; 32], record: &str) -> [u8; 32] {
    let mut hash = Blake2b::new(32);
    hash.update(RECORD_DOMAIN);
    hash.update(&previous);
    hash.update(record.as_bytes());
    finalize(hash)
}

fn tagged_record(record: &str, digest: &[u8; 32]) -> String {
    format!("{record} {}\n", &hex(digest)[..RECORD_TAG_DIGITS])
}

fn hex(digest: &[u8; 32]) -> String {
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn finalize(hash: Blake2b) -> [u8; 32] {
    let mut digest = [0; 32];
    digest.copy_from_slice(hash.finalize().as_bytes());
    digest
}

/// Has the length of the applied slot that replaces it.
fn pending_slot(index: usize, phase: Phase) -> String {
    slot(index, "pending", [0; 32], phase)
}

fn applied_slot(index: usize, previous: [u8; 32], attempt_id: &str, phase: Phase) -> String {
    let digest = slot_digest(index, previous, attempt_id, phase);
    slot(index, "applied", digest, phase)
}

fn slot(index: usize, status: &str, digest: [u8; 32], phase: Phase) -> String {
    format!(
        "{SLOT_PREFIX}{index} {status} {} {}\n",
        hex(&digest),
        phase.as_str()
    )
}

/// Check everything in an open journal, without holding all of it in memory.
fn scan_file(file: &mut fs::File) -> Result<Contents> {
    #[cfg(test)]
    tests::SCANS.with(|scans| scans.set(scans.get() + 1));
    let length = file.metadata()?.len();
    file.seek(SeekFrom::Start(0))?;
    let contents = scan(BufReader::new(Read::by_ref(file).take(length)))?;
    if file.metadata()?.len() != length {
        return Err(eyre!("it changed while reading it"));
    }
    Ok(contents)
}

/// Leave a journal in the given phase.
#[cfg(test)]
pub(crate) fn create_for_test(
    state: &Path,
    root: &Path,
    actions: &[Action],
    attempt_id: &str,
    phase: Phase,
) -> Journal {
    NewJournal {
        side: "local",
        root: &SyncRoot::open(root).unwrap(),
        state,
        attempt_id,
        pair: &PairGeneration {
            pair_id: "0123456789abcdef0123456789abcdef".to_string(),
            generation: 1,
        },
        actions,
    }
    .create()
    .unwrap();
    let mut journal = Journal::open(state, attempt_id).unwrap();
    let mut current = Phase::Preparing;
    for next in SLOT_PHASES.iter().filter(|next| **next <= phase) {
        journal.advance(current).unwrap();
        current = *next;
    }
    journal
}

#[cfg(test)]
pub(crate) fn parse(contents: &str) -> Result<Contents> {
    scan(contents.as_bytes())
}

struct Records<R> {
    reader: R,
    line: Vec<u8>,
    offset: u64,
    /// Of what came before the slots.
    header: Option<Blake2b>,
}

impl<R: BufRead> Records<R> {
    /// Read a line with its line break. `None` at the end of the file, or if the last
    /// line is incomplete: whoever wrote that did not get to rely on it.
    fn next(&mut self) -> Result<Option<&str>> {
        self.line.clear();
        // This also bounds the memory for a file without line breaks.
        self.reader
            .by_ref()
            .take(MAX_LINE_BYTES as u64 + 2)
            .read_until(b'\n', &mut self.line)?;
        if self.line.len() > MAX_LINE_BYTES + 1 {
            return Err(eyre!("it has a line that is too long"));
        }
        if self.line.last() != Some(&b'\n') {
            return Ok(None);
        }
        self.offset += self.line.len() as u64;
        if let Some(header) = &mut self.header {
            header.update(&self.line);
        }
        Ok(Some(
            std::str::from_utf8(&self.line).wrap_err("it contains something other than text")?,
        ))
    }

    /// Read the record that has to come next.
    fn value(&mut self, key: &str) -> Result<&str> {
        self.next()?
            .and_then(|line| line.strip_prefix(key)?.strip_prefix(": "))
            .map(|value| value.trim_end_matches('\n'))
            .ok_or_else(|| eyre!("its {key} record is missing or invalid"))
    }

    fn text(&mut self, key: &str) -> Result<String> {
        unquote(self.value(key)?)
    }

    fn number(&mut self, key: &str) -> Result<u64> {
        parse_number(self.value(key)?)
    }

    /// Finish the header with the digest of everything so far.
    fn header_digest(&mut self) -> Result<[u8; 32]> {
        let digest = finalize(self.header.take().unwrap_or_else(header_hash));
        if self.value("header-digest")? == hex(&digest) {
            Ok(digest)
        } else {
            Err(eyre!("what it says about the sync is damaged"))
        }
    }
}

fn unquote(value: &str) -> Result<String> {
    serde_json::from_str(value).map_err(|_| eyre!("it has an invalid name"))
}

fn parse_number(value: &str) -> Result<u64> {
    value.parse().map_err(|_| eyre!("it has an invalid number"))
}

/// Split `<dev> <ino> <rest>`.
fn parse_identity(value: &str) -> Result<(DirectoryIdentity, &str)> {
    let mut parts = value.splitn(3, ' ');
    let mut number = || parse_number(parts.next().unwrap_or_default());
    let identity = DirectoryIdentity {
        dev: number()?,
        ino: number()?,
    };
    Ok((identity, parts.next().unwrap_or_default()))
}

/// Parse a quoted path below the root. The path of the root itself is empty.
fn parse_relative_path(value: &str) -> Result<PathBuf> {
    let path = PathBuf::from(unquote(value)?);
    if path
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        Ok(path)
    } else {
        Err(eyre!("it has a path outside of the sync root"))
    }
}

fn parse_change(value: &str) -> Result<()> {
    let (_, path) = value
        .split_once(' ')
        .ok_or_else(|| eyre!("it has an invalid change"))?;
    parse_relative_path(path).map(|_| ())
}

fn parse_mode(value: Option<&str>) -> Result<u32> {
    value
        .and_then(|value| u32::from_str_radix(value, 8).ok())
        .filter(|mode| *mode <= 0o7777)
        .ok_or_else(|| eyre!("it has an invalid mode"))
}

fn scan(reader: impl BufRead) -> Result<Contents> {
    let mut records = Records {
        reader,
        line: Vec::new(),
        offset: 0,
        header: Some(header_hash()),
    };
    match records.next()? {
        Some(MAGIC) => {}
        Some(line) if line.starts_with(OLD_MAGIC_PREFIX) || line.starts_with("duet-journal-") => {
            return Err(eyre!("another version of Duet wrote it"));
        }
        _ => return Err(eyre!("it is damaged")),
    }
    let side = records.text("side")?;
    let (root_identity, root) = parse_identity(records.value("root")?)?;
    let root = PathBuf::from(unquote(root)?);
    records.text("state")?;
    let attempt_id = records.text("attempt-id")?;
    let pair_id = records.text("pair-id")?;
    let base_generation = records.number("base-generation")?;
    let target_generation = records.number("target-generation")?;
    let operations = records.number("operation-count")?;
    for _ in 0..operations {
        parse_change(records.value("operation")?)?;
    }
    let header_digest = records.header_digest()?;
    if !["local", "remote"].contains(&side.as_str())
        || attempt_id.is_empty()
        || !is_pair_id(&pair_id)
        || base_generation.checked_add(1) != Some(target_generation)
    {
        return Err(eyre!("what it says about the sync is inconsistent"));
    }

    let mut slots = Slots {
        digest: header_digest,
        ..Slots::default()
    };
    let mut phase = Phase::Preparing;
    for (index, next) in SLOT_PHASES.iter().copied().enumerate() {
        slots.offsets[index] = records.offset;
        let applied = applied_slot(index, slots.digest, &attempt_id, next);
        let line = records.next()?;
        if line == Some(&applied) && slots.applied == index {
            slots.digest = slot_digest(index, slots.digest, &attempt_id, next);
            slots.applied += 1;
            phase = next;
        } else if line != Some(&pending_slot(index, next)) {
            return Err(eyre!("its record of the current phase is damaged"));
        }
    }

    let mut contents = Contents {
        root,
        root_identity,
        attempt_id,
        pair_id,
        target_generation,
        phase,
        operations,
        done: 0,
        stage_name: None,
        stage: None,
        stage_entries: HashMap::new(),
        dir_modes: BTreeMap::new(),
        recovery_dir_modes: BTreeSet::new(),
        prunes: Vec::new(),
        slots,
        records_digest: header_digest,
        length: 0,
    };
    while let Some(line) = records.next()? {
        let (record, _) = line.rsplit_once(' ').unwrap_or_default();
        let digest = record_digest(contents.records_digest, record);
        if line != tagged_record(record, &digest) {
            return Err(eyre!("it has a damaged record"));
        }
        contents.add(record)?;
        contents.records_digest = digest;
    }
    contents.length = records.offset;
    if phase >= Phase::Committed {
        // The sync has restored its own, and any other mode is someone else's choice.
        let of_recovery = &contents.recovery_dir_modes;
        contents
            .dir_modes
            .retain(|path, _| of_recovery.contains(path));
    }
    Ok(contents)
}

impl Contents {
    /// Take in a record of what the attempt did.
    fn add(&mut self, line: &str) -> Result<()> {
        let (key, value) = line
            .split_once(": ")
            .ok_or_else(|| eyre!("it has an invalid record"))?;
        match key {
            "stage-name" if self.stage_name.is_none() => {
                let name = unquote(value)?;
                if !name.starts_with(STAGE_PREFIX) || name.contains('/') {
                    return Err(eyre!("it names an invalid staging directory"));
                }
                self.stage_name = Some(name);
            }
            "stage" if self.stage.is_none() && self.stage_name.is_some() => {
                self.stage = Some(parse_identity(value)?.0);
            }
            "stage-entry" if self.stage.is_some() => {
                let (identity, name) = parse_identity(value)?;
                let identity = FileIdentity {
                    dev: identity.dev,
                    ino: identity.ino,
                };
                if self
                    .stage_entries
                    .insert(unquote(name)?, identity)
                    .is_some()
                {
                    return Err(eyre!("it lists a staged file twice"));
                }
            }
            "dir-mode" | "recovery-dir-mode" => {
                let (identity, rest) = parse_identity(value)?;
                let mut parts = rest.splitn(3, ' ');
                let mode = DirMode {
                    identity,
                    temporary: parse_mode(parts.next())?,
                    intended: parse_mode(parts.next())?,
                };
                let path = parse_relative_path(parts.next().unwrap_or_default())?;
                if key == "dir-mode" {
                    self.recovery_dir_modes.remove(&path);
                } else if self.phase >= Phase::Committed {
                    self.recovery_dir_modes.insert(path.clone());
                } else {
                    return Err(eyre!("it has an unexpected record"));
                }
                self.dir_modes.insert(path, mode);
            }
            "dir-mode-restored" => {
                let (identity, path) = parse_identity(value)?;
                let path = parse_relative_path(path)?;
                let restored = self.dir_modes.remove(&path);
                if restored.map(|mode| mode.identity) != Some(identity) {
                    return Err(eyre!("it has an unexpected record"));
                }
            }
            "prune" => {
                let (identity, path) = parse_identity(value)?;
                let path = parse_relative_path(path)?;
                let name = path.file_name().and_then(OsStr::to_str).unwrap_or_default();
                if !name.starts_with(PRUNE_PREFIX) {
                    return Err(eyre!("it names an invalid directory to remove"));
                }
                self.prunes.push((path, identity));
            }
            "done" => {
                parse_change(value)?;
                self.done += 1;
            }
            _ => return Err(eyre!("it has an unexpected record")),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ATTEMPT: &str = "attempt";

    thread_local! {
        /// How often this thread has read a whole journal.
        pub(super) static SCANS: std::cell::Cell<usize> = std::cell::Cell::new(0);
    }

    struct Case {
        dir: tempfile::TempDir,
        root: PathBuf,
        state: PathBuf,
        path: PathBuf,
    }

    impl Case {
        fn new() -> Self {
            Self::with_root("root")
        }

        fn with_root(name: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path().join(name);
            let state = dir.path().join("states/profile.snp");
            fs::create_dir(&root).unwrap();
            let path = journal_path(&state).unwrap();
            Self {
                dir,
                root,
                state,
                path,
            }
        }

        fn create(&self, actions: &[Action], phase: Phase) -> Journal {
            create_for_test(&self.state, &self.root, actions, ATTEMPT, phase)
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<_> = fs::read_dir(self.state.parent().unwrap())
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect();
            names.sort();
            names
        }
    }

    fn added(path: &str) -> Change {
        Change::Added(Entry::test_file(PathBuf::from(path), 1))
    }

    /// Append records as an attempt would.
    fn with_records(journal: &str, records: &str) -> String {
        let mut digest = parse(journal).unwrap().records_digest;
        let mut text = journal.to_string();
        for record in records.split_terminator('\n') {
            digest = record_digest(digest, record);
            text += &tagged_record(record, &digest);
        }
        text
    }

    /// Change what a journal in its first phase says about the attempt.
    fn with_header(journal: &str, from: &str, to: &str) -> String {
        let (header, rest) = journal.split_once("header-digest: ").unwrap();
        assert!(header.contains(from), "{}", from);
        let header = header.replace(from, to);
        let mut hash = header_hash();
        hash.update(header.as_bytes());
        format!(
            "{header}header-digest: {}{}",
            hex(&finalize(hash)),
            &rest[64..]
        )
    }

    fn directory(ino: u64) -> DirectoryIdentity {
        DirectoryIdentity { dev: 1, ino }
    }

    #[test]
    fn names_cannot_look_like_records() {
        let names = [
            "a b\tc",
            "line\nbreak",
            "carriage\rreturn\r\n",
            "x\ndone: add-file \"y\"\nphase-slot: 0 applied",
            "\\n \"quoted\" \\",
            "\u{1b}[2J\u{7f}\u{85}\u{2028}é",
        ];
        for name in names {
            let case = Case::with_root(name);
            let actions = [Action::Local(added(name))];
            let mut journal = case.create(&actions, Phase::Preparing);
            journal.record_stage_name(".duet-stage-1").unwrap();
            journal.record_stage(directory(2)).unwrap();
            let entry = FileIdentity { dev: 1, ino: 3 };
            journal.record_stage_entry(name, entry).unwrap();
            journal.advance(Phase::Preparing).unwrap();
            journal.advance(Phase::Prepared).unwrap();
            let mode = DirMode {
                identity: directory(4),
                temporary: 0o755,
                intended: 0o555,
            };
            journal
                .record_dir_mode(Path::new(name), mode, true)
                .unwrap();
            let prune = Path::new(name).join(".duet-prune-1");
            journal.record_prune(&prune, directory(5)).unwrap();
            assert_eq!(journal.record_done(&added(name)).unwrap(), 1);

            let contents = read(&case.path).unwrap();
            assert_eq!(contents.root, case.root);
            assert_eq!(contents.phase, Phase::Committing);
            assert_eq!((contents.operations, contents.done), (1, 1));
            assert_eq!(contents.stage_name.as_deref(), Some(".duet-stage-1"));
            assert_eq!(contents.stage, Some(directory(2)));
            assert_eq!(contents.stage_entries[name], entry);
            assert_eq!(contents.dir_modes[Path::new(name)], mode);
            assert_eq!(contents.prunes, [(prune, directory(5))]);
            // Eleven records about the attempt, five slots, and what was appended.
            let text = fs::read_to_string(&case.path).unwrap();
            assert_eq!(text.lines().count(), 11 + 5 + 6);
        }
    }

    #[test]
    fn phases_only_advance_in_order_and_in_place() {
        let case = Case::new();
        let mut journal = case.create(&[], Phase::Preparing);
        let length = fs::metadata(&case.path).unwrap().len();
        let mut current = Phase::Preparing;
        for next in SLOT_PHASES {
            for wrong in SLOT_PHASES.iter().filter(|phase| **phase != current) {
                assert!(journal.advance(*wrong).is_err());
            }
            assert_eq!(read(&case.path).unwrap().phase, current);
            journal.advance(current).unwrap();
            assert_eq!(read(&case.path).unwrap().phase, next);
            current = next;
        }
        assert!(journal.advance(Phase::Finished).is_err());
        assert_eq!(fs::metadata(&case.path).unwrap().len(), length);
        assert!(Journal::open(&case.state, "other").is_err());
    }

    #[test]
    fn only_phase_changes_read_the_whole_journal() {
        let case = Case::new();
        let mut journal = case.create(&[], Phase::Preparing);
        SCANS.with(|scans| scans.set(0));
        for ino in 0..10 {
            let mode = DirMode {
                identity: directory(ino),
                temporary: 0o755,
                intended: 0o555,
            };
            let path = PathBuf::from(format!("dir-{ino}"));
            journal.record_dir_mode(&path, mode, true).unwrap();
            journal.sync().unwrap();
        }
        assert_eq!(SCANS.with(|scans| scans.get()), 0);

        journal.advance(Phase::Preparing).unwrap();

        assert_eq!(SCANS.with(|scans| scans.get()), 2);
        assert_eq!(read(&case.path).unwrap().dir_modes.len(), 10);
    }

    #[test]
    fn damaged_slots_are_refused() {
        let case = Case::new();
        case.create(&[], Phase::Committing);
        let text = fs::read_to_string(&case.path).unwrap();
        parse(&text).unwrap();
        let slots: Vec<_> = text
            .lines()
            .filter(|line| line.starts_with(SLOT_PREFIX))
            .map(|line| format!("{line}\n"))
            .collect();
        let pending = |index| pending_slot(index, SLOT_PHASES[index]);
        let torn = format!("{}{}", &slots[1][..40], &pending(1)[40..]);
        let flipped = slots[1].replace(
            &slots[1][23..24],
            if &slots[1][23..24] == "0" { "1" } else { "0" },
        );
        let unchained = applied_slot(1, [0; 32], ATTEMPT, SLOT_PHASES[1]);
        let skipping = applied_slot(3, [0; 32], ATTEMPT, SLOT_PHASES[3]);
        for (index, replacement) in [
            (1, torn),
            (1, flipped),
            (1, unchained),
            (0, pending(0)),
            (3, skipping),
            (2, slots[1].clone()),
            (4, String::new()),
        ] {
            assert_ne!(slots[index], replacement);
            let damaged = text.replace(&slots[index], &replacement);
            let error = parse(&damaged).unwrap_err().to_string();
            assert!(error.contains("current phase is damaged"), "{}", error);
        }
        // The slots belong to one attempt.
        let other = text.replace("attempt-id: \"attempt\"", "attempt-id: \"another\"");
        assert!(parse(&other).is_err());
    }

    #[test]
    fn a_crash_while_appending_leaves_a_usable_journal() {
        let case = Case::new();
        let mut journal = case.create(&[], Phase::Prepared);
        let start = fs::read_to_string(&case.path).unwrap().len();
        journal.record_stage_name(".duet-stage-1").unwrap();
        journal.record_stage(directory(2)).unwrap();
        journal.record_done(&added("a\nb")).unwrap();
        let text = fs::read_to_string(&case.path).unwrap();

        for end in 0..=text.len() {
            assert_eq!(parse(&text[..end]).is_ok(), end >= start, "{end}");
        }
        assert_eq!(parse(&text[..text.len() - 1]).unwrap().done, 0);
        assert_eq!(parse(&text).unwrap().done, 1);

        // Another record would continue the incomplete one.
        fs::write(&case.path, &text[..text.len() - 1]).unwrap();
        read(&case.path).unwrap();
        assert!(Journal::open(&case.state, ATTEMPT).is_err());
    }

    #[test]
    fn writes_need_the_same_private_file() {
        type Tamper = fn(&Case);
        let tampers: [Tamper; 6] = [
            |case| {
                fs::set_permissions(&case.path, fs::Permissions::from_mode(0o640)).unwrap();
            },
            |case| {
                // The copy is identical apart from its inode.
                let copy = case.path.with_extension("copy");
                fs::copy(&case.path, &copy).unwrap();
                fs::rename(copy, &case.path).unwrap();
            },
            |case| {
                let moved = case.path.with_extension("moved");
                fs::rename(&case.path, &moved).unwrap();
                std::os::unix::fs::symlink(moved, &case.path).unwrap();
            },
            |case| {
                let mut file = fs::OpenOptions::new()
                    .append(true)
                    .open(&case.path)
                    .unwrap();
                file.write_all(b"done: add-file \"x\"\n").unwrap();
            },
            |case| {
                fs::OpenOptions::new()
                    .write(true)
                    .open(&case.path)
                    .unwrap()
                    .set_len(100)
                    .unwrap();
            },
            |case| fs::remove_file(&case.path).unwrap(),
        ];
        type Use = fn(&mut Journal) -> Result<()>;
        let uses: [Use; 3] = [
            |journal| journal.record_done(&added("a")).map(|_| ()),
            |journal| journal.sync(),
            |journal| journal.advance(Phase::Prepared),
        ];
        for tamper in tampers {
            for apply in uses {
                let case = Case::new();
                let mut journal = case.create(&[], Phase::Prepared);
                tamper(&case);
                let before = fs::read(&case.path).ok();

                assert!(apply(&mut journal).is_err());

                assert_eq!(fs::read(&case.path).ok(), before);
            }

            // The same while the journal enters its next phase.
            let case = Case::new();
            let mut journal = case.create(&[], Phase::Prepared);
            let result = journal.advance_with_hook(Phase::Prepared, || {
                tamper(&case);
                Ok(())
            });
            assert!(result.is_err());
        }
    }

    #[test]
    fn journals_are_not_opened_through_links_or_with_other_modes() {
        let case = Case::new();
        case.create(&[], Phase::Prepared);
        fs::set_permissions(&case.path, fs::Permissions::from_mode(0o644)).unwrap();
        let assert_refused = || {
            assert!(read(&case.path).is_err());
            assert!(Journal::open(&case.state, ATTEMPT).is_err());
            assert!(Quarantined::take(&case.state, &case.path).is_err());
            assert_eq!(find(&case.state).unwrap(), [case.path.clone()]);
        };
        assert_refused();

        fs::set_permissions(&case.path, fs::Permissions::from_mode(0o600)).unwrap();
        let moved = case.dir.path().join("moved");
        fs::rename(&case.path, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &case.path).unwrap();
        assert_refused();

        // This must not wait for someone to write to the pipe.
        fs::remove_file(&case.path).unwrap();
        let path = CString::new(case.path.as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
        assert_refused();
    }

    #[test]
    fn invalid_records_are_refused() {
        let case = Case::new();
        case.create(&[], Phase::Preparing);
        let text = fs::read_to_string(&case.path).unwrap();
        let stage = "stage-name: \".duet-stage-1\"\nstage: 1 2\n";
        let entry = "stage-entry: 1 3 \"a\"\n";
        parse(&with_records(&text, &format!("{stage}{entry}"))).unwrap();
        for records in [
            "nonsense\n",
            "\n",
            "unknown: 1\n",
            "done: add-file unquoted\n",
            "done: add-file \"../outside\"\n",
            "done: add-file \"/outside\"\n",
            "stage: 1 2\n",
            entry,
            "stage-name: \"documents\"\n",
            "stage-name: \".duet-stage-1/../../documents\"\n",
            &format!("{stage}{stage}"),
            &format!("{stage}{entry}{entry}"),
            "dir-mode: 1 2 755 \"a\"\n",
            "dir-mode: 1 2 99 555 \"a\"\n",
            "dir-mode: 1 2 755 555 \"../a\"\n",
            "dir-mode-restored: 1 2 \"a\"\n",
            "dir-mode: 1 2 755 555 \"a\"\ndir-mode-restored: 1 3 \"a\"\n",
            "recovery-dir-mode: 1 2 755 555 \"a\"\n",
            "prune: 1 2 \"a/documents\"\n",
            "prune: 1 2 \"../.duet-prune-1\"\n",
            "prune: 1 x \".duet-prune-1\"\n",
        ] {
            let error = parse(&with_records(&text, records)).unwrap_err();
            assert_ne!(error.to_string(), "it has a damaged record", "{}", records);
        }
        assert!(scan([text.as_bytes(), b"done: \xff\n"].concat().as_slice()).is_err());

        let long = |length| "x".repeat(length);
        for line in [long(MAX_LINE_BYTES + 2), long(MAX_LINE_BYTES + 1) + "\n"] {
            let error = parse(&format!("{text}{line}")).unwrap_err().to_string();
            assert!(error.contains("too long"), "{}", error);
        }

        for magic in ["duet-apply-attempt-v1\n", "duet-journal-v5\n"] {
            let error = parse(magic).unwrap_err().to_string();
            assert!(error.contains("another version of Duet"), "{}", error);
        }
        assert!(parse("").is_err());
        assert!(parse("something else\n").is_err());
    }

    #[test]
    fn inconsistent_attempts_are_refused() {
        let case = Case::new();
        case.create(&[], Phase::Preparing);
        let text = fs::read_to_string(&case.path).unwrap();
        let target = "target-generation: 1";
        assert_eq!(with_header(&text, target, target), text);
        let parse_with = |from, to| parse(&with_header(&text, from, to));
        parse_with("side: \"local\"", "side: \"remote\"").unwrap();
        for (from, to) in [
            (target, "target-generation: 0"),
            (target, "target-generation: 2"),
            ("base-generation: 0", "base-generation: 1"),
            (
                "base-generation: 0",
                "base-generation: 18446744073709551615",
            ),
            ("side: \"local\"", "side: \"other\""),
            ("attempt-id: \"attempt\"", "attempt-id: \"\""),
            ("pair-id: \"0", "pair-id: \"x"),
        ] {
            let error = parse_with(from, to).unwrap_err().to_string();
            assert!(error.contains("is inconsistent"), "{}: {}", to, error);
        }

        let unsaved = NewJournal {
            side: "local",
            root: &SyncRoot::open(&case.root).unwrap(),
            state: &case.dir.path().join("other"),
            attempt_id: ATTEMPT,
            pair: &PairGeneration {
                pair_id: "0123456789abcdef0123456789abcdef".to_string(),
                generation: 0,
            },
            actions: &[],
        };
        assert!(unsaved.create().is_err());
    }

    #[test]
    fn no_damaged_byte_goes_unnoticed() {
        let case = Case::new();
        let mut journal = case.create(&[Action::Local(added("a"))], Phase::Committing);
        let mode = DirMode {
            identity: directory(2),
            temporary: 0o755,
            intended: 0o555,
        };
        journal
            .record_dir_mode(Path::new("dir"), mode, true)
            .unwrap();
        journal
            .record_prune(Path::new(".duet-prune-1"), directory(3))
            .unwrap();
        journal.record_done(&added("a")).unwrap();
        let text = fs::read_to_string(&case.path).unwrap();
        parse(&text).unwrap();

        // Without its line break, the last record would count as incomplete.
        for index in 0..text.len() - 1 {
            let mut damaged = text.clone().into_bytes();
            damaged[index] ^= 1;
            assert!(scan(&damaged[..]).is_err(), "{}", &text[..index + 1]);
        }
        // Neither does a record that is missing, repeated, or somewhere else.
        let lines: Vec<_> = text.split_inclusive('\n').collect();
        for index in 0..lines.len() - 1 {
            let mut missing = lines.clone();
            missing.remove(index);
            let mut repeated = lines.clone();
            repeated.insert(index, lines[index]);
            let mut swapped = lines.clone();
            swapped.swap(index, index + 1);
            for damaged in [missing, repeated, swapped] {
                assert!(parse(&damaged.concat()).is_err(), "{}", lines[index]);
            }
        }

        let restores_another = text.replace(" 755 555 ", " 755 777 ");
        let error = parse(&restores_another).unwrap_err().to_string();
        assert_eq!(error, "it has a damaged record");
    }

    #[test]
    fn journals_that_are_being_removed_can_be_found_and_put_back() {
        let case = Case::new();
        case.create(&[], Phase::Prepared);
        let quarantined = Quarantined::take(&case.state, &case.path).unwrap();
        // A crash here leaves this name behind.
        let [name] = &case.names()[..] else {
            panic!("unexpected files {:?}", case.names());
        };
        assert!(name.starts_with(".duet-q-profile.snp-"), "{}", name);
        let left = case.state.with_file_name(name);
        assert_eq!(find(&case.state).unwrap(), [left.clone()]);
        assert_eq!(read(&left).unwrap().attempt_id, ATTEMPT);
        // States with similar names have nothing to do with it.
        for other in ["profile", "profile.snp-0", "rofile.snp", "profile.snp2"] {
            let other = case.state.with_file_name(other);
            assert_eq!(find(&other).unwrap(), Vec::<PathBuf>::new());
        }

        let error = quarantined.put_back(eyre!("reason"));
        assert_eq!(error.to_string(), "reason");
        assert_eq!(find(&case.state).unwrap(), [case.path.clone()]);

        // A new attempt cannot hide it.
        fs::rename(&case.path, &left).unwrap();
        let new = NewJournal {
            side: "local",
            root: &SyncRoot::open(&case.root).unwrap(),
            state: &case.state,
            attempt_id: "next",
            pair: &PairGeneration {
                pair_id: "0123456789abcdef0123456789abcdef".to_string(),
                generation: 2,
            },
            actions: &[],
        };
        let error = new.create().unwrap_err().to_string();
        assert!(error.contains("has to be recovered first"), "{}", error);

        let mut quarantined = Quarantined::take(&case.state, &left).unwrap();
        assert_eq!(quarantined.read().unwrap().phase, Phase::Prepared);
        quarantined.remove().unwrap();
        assert_eq!(case.names(), Vec::<String>::new());
        new.create().unwrap();
    }

    #[test]
    fn removal_never_touches_a_replacement() {
        // Something else appears under the usual name.
        let case = Case::new();
        case.create(&[], Phase::Prepared);
        let quarantined = Quarantined::take(&case.state, &case.path).unwrap();
        fs::write(&case.path, b"replacement").unwrap();
        let error = quarantined.remove().unwrap_err().to_string();
        assert!(error.contains("unable to put"), "{}", error);
        assert_eq!(fs::read(&case.path).unwrap(), b"replacement");
        assert_eq!(find(&case.state).unwrap().len(), 2);

        // The journal itself is replaced once it was moved.
        let case = Case::new();
        case.create(&[], Phase::Prepared);
        let moved = case.dir.path().join("moved");
        let result = Quarantined::take_with_hook(&case.state, &case.path, None, |path| {
            fs::rename(path, &moved)?;
            fs::write(path, b"replacement")?;
            Ok(())
        });
        assert!(result.is_err());
        assert_eq!(fs::read(&case.path).unwrap(), b"replacement");
        assert_eq!(read(&moved).unwrap().attempt_id, ATTEMPT);

        // Someone knows which journal it has to be.
        let case = Case::new();
        case.create(&[], Phase::Prepared);
        let other = FileIdentity { dev: 0, ino: 0 };
        let result = Quarantined::take_with_hook(&case.state, &case.path, Some(other), |_| Ok(()));
        assert!(result.is_err());
        assert_eq!(read(&case.path).unwrap().attempt_id, ATTEMPT);
    }

    #[test]
    fn failing_to_make_a_restored_journal_durable_is_reported() {
        let case = Case::new();
        case.create(&[], Phase::Prepared);
        let quarantined = Quarantined::take(&case.state, &case.path).unwrap();

        let error = quarantined
            .put_back_with(eyre!("reason"), |_| Err(eyre!("cannot sync")))
            .to_string();

        assert!(error.contains("reason"), "{}", error);
        assert!(error.contains("cannot sync"), "{}", error);
        assert_eq!(find(&case.state).unwrap(), [case.path.clone()]);
    }

    #[test]
    fn finishing_removes_the_journal_of_this_attempt_only() {
        let case = Case::new();
        case.create(&[], Phase::Committed);
        assert!(finish(&case.state, ATTEMPT).is_err());
        assert!(start_state_save(&case.state, "other").is_err());
        start_state_save(&case.state, ATTEMPT).unwrap();
        assert!(finish(&case.state, "other").is_err());
        assert_eq!(read(&case.path).unwrap().phase, Phase::StateSave);

        finish(&case.state, ATTEMPT).unwrap();

        assert_eq!(case.names(), Vec::<String>::new());
    }

    #[test]
    fn a_draft_of_an_earlier_attempt_is_replaced() {
        let case = Case::new();
        fs::create_dir(case.state.parent().unwrap()).unwrap();
        let draft = case.state.with_file_name(".profile.snp.duet-apply-new");
        fs::write(draft, b"half a journal").unwrap();
        assert_eq!(find(&case.state).unwrap(), Vec::<PathBuf>::new());

        case.create(&[], Phase::Preparing);

        assert_eq!(case.names(), [".profile.snp.duet-apply"]);
    }

    #[test]
    fn names_of_state_files_leave_room_for_moving_the_journal() {
        for (length, fits) in [(230, true), (231, false)] {
            let mut case = Case::new();
            case.state = case.state.with_file_name("s".repeat(length));
            let created = NewJournal {
                side: "local",
                root: &SyncRoot::open(&case.root).unwrap(),
                state: &case.state,
                attempt_id: ATTEMPT,
                pair: &PairGeneration {
                    pair_id: "0123456789abcdef0123456789abcdef".to_string(),
                    generation: 1,
                },
                actions: &[],
            }
            .create();
            assert_eq!(created.is_ok(), fits, "{:?}", created);
            if fits {
                let path = journal_path(&case.state).unwrap();
                let journal = Quarantined::take(&case.state, &path).unwrap();
                journal.remove().unwrap();
            }
        }
    }

    #[test]
    fn journals_that_were_set_aside_are_kept_but_ignored() {
        let case = Case::new();
        fs::create_dir(case.state.parent().unwrap()).unwrap();
        fs::write(&case.path, b"damaged").unwrap();

        let aside = set_aside(&case.state, &case.path).unwrap();

        assert_eq!(fs::read(&aside).unwrap(), b"damaged");
        assert_eq!(find(&case.state).unwrap(), Vec::<PathBuf>::new());
    }

    #[test]
    fn restored_modes_are_forgotten() {
        let case = Case::new();
        let mut journal = case.create(&[], Phase::Committing);
        let path = Path::new("dir");
        let recorded = || read(&case.path).unwrap().dir_modes.get(path).copied();
        let mode = DirMode {
            identity: directory(2),
            temporary: 0o755,
            intended: 0o555,
        };
        for _ in 0..2 {
            journal.record_dir_mode(path, mode, true).unwrap();
            assert_eq!(recorded(), Some(mode));
            // Another directory at the same path says nothing about this one.
            journal
                .record_dir_mode_restored(path, directory(3))
                .unwrap();
            assert_eq!(recorded(), Some(mode));
            // It is still known after opening the journal again.
            drop(journal);
            journal = Journal::open(&case.state, ATTEMPT).unwrap();
            journal
                .record_dir_mode_restored(path, directory(2))
                .unwrap();
            assert_eq!(recorded(), None);
        }
        let length = fs::metadata(&case.path).unwrap().len();
        journal
            .record_dir_mode_restored(path, directory(2))
            .unwrap();
        assert_eq!(fs::metadata(&case.path).unwrap().len(), length);
    }
}
