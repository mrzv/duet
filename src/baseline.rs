//! The common baseline that a pair of snapshots is supposed to describe, how a scan uses
//! it, and how both sides find out whether they really agree on it.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use blake2_rfc::blake2b::Blake2b;
use serde::{Deserialize, Serialize};

use crate::scan::{ContentDigest, DirEntryWithMeta, ScanFilter};
use crate::sync::synced_mode;

/// Identifies what a snapshot records about some paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BaselineDigest {
    /// Covers the content digests of files.
    contents: [u8; 32],
    /// Covers their Adler-32 checksums instead, the only ones in V1 snapshots.
    checksums: [u8; 32],
    /// Whether every file has a content digest. Those from a V1 snapshot have none until a
    /// sync includes them, even if the snapshot has another format by now.
    is_complete: bool,
}

impl BaselineDigest {
    /// Whether both snapshots record the same. `None` if some files lack a content digest,
    /// but everything else is the same, so that only `contents_agree` can tell.
    pub fn agrees_with(&self, other: &Self) -> Option<bool> {
        if self.is_complete && other.is_complete {
            Some(self.contents == other.contents)
        } else if self.checksums != other.checksums {
            Some(false)
        } else {
            None
        }
    }
}

/// The content digests of the files that `filter` reports, in the order of the entries. A
/// file that had none in the snapshot has the one of its current contents if a scan found
/// that these match the recorded checksum.
pub fn contents(entries: &[DirEntryWithMeta], filter: &ScanFilter) -> Vec<Option<ContentDigest>> {
    entries
        .iter()
        .filter(|entry| entry.is_file() && filter.reports(entry.path()))
        .map(DirEntryWithMeta::digest)
        .collect()
}

/// Compare the contents of the same files. That one snapshot has yet to learn a digest is
/// not a disagreement.
pub fn contents_agree(local: &[Option<ContentDigest>], remote: &[Option<ContentDigest>]) -> bool {
    local.len() == remote.len()
        && local.iter().zip(remote).all(|pair| match pair {
            (Some(local), Some(remote)) => local == remote,
            _ => true,
        })
}

/// What a scan takes from the snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BaselineUse {
    /// Report what changed since then.
    Compare,
    /// Only what lies outside the scope of the scan. Read everything in it.
    OutsideScope,
    /// Nothing, as if there were none.
    Ignore,
}

/// Digest what both sides record alike. The other fields of an entry describe the file on
/// one host: inodes, precise timestamps, sizes and timestamps of directories, and modes of
/// symlinks. The entries have to be in path order.
pub fn digest<'a>(entries: impl IntoIterator<Item = &'a DirEntryWithMeta>) -> BaselineDigest {
    let (mut contents, mut checksums) = (Blake2b::new(32), Blake2b::new(32));
    let mut is_complete = true;
    let mut record = Vec::new();
    for entry in entries {
        record.clear();
        encode(entry, &mut record);
        contents.update(&record);
        checksums.update(&record);
        if entry.is_file() {
            match entry.digest() {
                Some(digest) => contents.update(&digest.0),
                None => is_complete = false,
            }
            checksums.update(&entry.checksum().to_le_bytes());
        }
    }
    let finish = |hash: Blake2b| {
        let mut digest = [0; 32];
        digest.copy_from_slice(hash.finalize().as_bytes());
        digest
    };
    BaselineDigest {
        contents: finish(contents),
        checksums: finish(checksums),
        is_complete,
    }
}

/// Encode everything but the contents of files. Every field has a fixed size or starts with
/// its length, so no two lists of entries lead to the same bytes.
fn encode(entry: &DirEntryWithMeta, record: &mut Vec<u8>) {
    let put_name = |record: &mut Vec<u8>, name: &OsStr| {
        record.extend((name.len() as u64).to_le_bytes());
        record.extend(name.as_bytes());
    };
    put_name(record, entry.path().as_os_str());
    if let Some(target) = entry.target() {
        record.push(b'l');
        record.extend(entry.mtime().to_le_bytes());
        put_name(record, target.as_os_str());
    } else if entry.is_dir() {
        record.push(b'd');
        record.extend(synced_mode(entry.mode()).to_le_bytes());
    } else {
        record.push(b'f');
        record.extend(synced_mode(entry.mode()).to_le_bytes());
        record.extend(entry.mtime().to_le_bytes());
        record.extend(entry.size().to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    /// An entry with every field given, to vary them one by one.
    #[derive(Clone)]
    struct Fields {
        path: &'static str,
        size: u64,
        mtime: i64,
        mtime_nsec: i64,
        ctime: i64,
        ctime_nsec: i64,
        ino: u64,
        mode: u32,
        target: Option<&'static str>,
        is_dir: bool,
        checksum: u32,
        digest: Option<ContentDigest>,
    }

    impl Fields {
        fn new(path: &'static str, mode: u32) -> Self {
            Self {
                path,
                size: 3,
                mtime: 1_000,
                mtime_nsec: 5,
                ctime: 2_000,
                ctime_nsec: 6,
                ino: 7,
                mode,
                target: None,
                is_dir: false,
                checksum: 8,
                digest: None,
            }
        }

        fn file() -> Self {
            Self {
                digest: Some(ContentDigest([9; 32])),
                ..Self::new("entry", 0o100644)
            }
        }

        fn directory() -> Self {
            Self {
                is_dir: true,
                ..Self::new("entry", 0o40755)
            }
        }

        fn symlink() -> Self {
            Self {
                target: Some("target"),
                ..Self::new("entry", 0o120777)
            }
        }

        fn with(&self, change: impl FnOnce(&mut Self)) -> Self {
            let mut changed = self.clone();
            change(&mut changed);
            changed
        }

        /// Fields are private to the scanner, but snapshots contain all of them.
        fn entry(&self) -> DirEntryWithMeta {
            let config = bincode::config::legacy();
            let bytes = bincode::serde::encode_to_vec(
                (
                    self.path,
                    self.size,
                    self.mtime,
                    self.mtime_nsec,
                    self.ctime,
                    self.ctime_nsec,
                    self.ino,
                    self.mode,
                    self.target,
                    self.is_dir,
                    self.checksum,
                    self.digest,
                ),
                config,
            )
            .unwrap();
            bincode::serde::decode_from_slice(&bytes, config).unwrap().0
        }

        fn digest(&self) -> BaselineDigest {
            digest([&self.entry()])
        }
    }

    #[test]
    fn host_local_fields_do_not_matter() {
        for entry in [Fields::file(), Fields::directory(), Fields::symlink()] {
            let mut same = vec![
                entry.with(|e| e.ino = 100),
                entry.with(|e| e.mtime_nsec = 100),
                entry.with(|e| e.ctime = 100),
                entry.with(|e| e.ctime_nsec = 100),
            ];
            if entry.is_dir {
                same.push(entry.with(|e| e.mtime = 100));
                same.push(entry.with(|e| e.size = 100));
            }
            if entry.target.is_some() {
                // Linux and macOS disagree on both.
                same.push(entry.with(|e| e.mode = 0o120755));
                same.push(entry.with(|e| e.size = 100));
            }
            for (index, other) in same.iter().enumerate() {
                let kind = entry.mode >> 12;
                assert_eq!(other.digest(), entry.digest(), "{} {}", kind, index);
            }
        }
        // The content digest settles it.
        let other = Fields::file().with(|e| e.checksum = 100);
        assert_eq!(
            other.digest().agrees_with(&Fields::file().digest()),
            Some(true)
        );
        // An identity that a snapshot no longer trusts still describes the same version.
        let mut forgotten = Fields::file().entry();
        forgotten.forget_precise_identity();
        assert_eq!(digest([&forgotten]), Fields::file().digest());
    }

    #[test]
    fn every_synchronized_field_matters() {
        let (file, directory, symlink) = (Fields::file(), Fields::directory(), Fields::symlink());
        let variants = [
            file.clone(),
            file.with(|e| e.path = "other"),
            file.with(|e| e.mode = 0o100600),
            file.with(|e| e.mode = 0o104644),
            file.with(|e| e.mtime += 1),
            file.with(|e| e.size += 1),
            file.with(|e| e.digest = Some(ContentDigest([10; 32]))),
            directory.clone(),
            directory.with(|e| e.mode = 0o40700),
            directory.with(|e| e.path = "other"),
            symlink.clone(),
            symlink.with(|e| e.mtime += 1),
            symlink.with(|e| e.target = Some("target/")),
            symlink.with(|e| e.target = Some("other")),
        ];
        let digests: Vec<_> = variants.iter().map(Fields::digest).collect();
        for (i, a) in digests.iter().enumerate() {
            for (j, b) in digests.iter().enumerate() {
                assert_eq!(a.agrees_with(b), Some(i == j), "{} {}", i, j);
            }
        }
    }

    #[test]
    fn checksums_decide_while_digests_are_missing() {
        let list = |files: &[Fields]| {
            let entries: Vec<_> = files.iter().map(Fields::entry).collect();
            digest(&entries)
        };
        let strong = Fields::file();
        let legacy = strong.with(|e| e.digest = None);
        let other = strong.with(|e| e.path = "other");
        // Whether anything but the content digests may still differ.
        let agree = |a: &[Fields], b: &[Fields]| {
            assert_eq!(list(a).agrees_with(&list(b)), list(b).agrees_with(&list(a)));
            list(a).agrees_with(&list(b)) != Some(false)
        };

        for file in [&legacy, &strong] {
            let old = [legacy.clone(), other.clone()];
            assert!(agree(&old, &[file.clone(), other.clone()]));
            // One such file does not hide anything about it or others.
            for changed in [
                file.with(|e| e.checksum = 100),
                file.with(|e| e.mode = 0o100600),
                file.with(|e| e.mtime += 1),
                file.with(|e| e.size += 1),
            ] {
                assert!(!agree(&old, &[changed, other.clone()]));
            }
            assert!(!agree(&old, &[file.clone()]));
            assert!(!agree(&old, &[other.clone()]));
            assert!(!agree(
                &old,
                &[file.clone(), other.with(|e| e.checksum = 100)]
            ));
            let link = Fields::symlink().with(|e| e.path = "other");
            assert!(!agree(&old, &[file.clone(), link]));
        }
        let undecided = list(&[legacy.clone(), other.clone()]);
        let recorded = list(&[strong.clone(), other.clone()]);
        assert_eq!(undecided.agrees_with(&recorded), None);
        assert_eq!(undecided.agrees_with(&undecided), None);
        // Entries that never have a digest do not count.
        let directory = Fields::directory();
        assert!(list(&[directory, Fields::symlink()]).is_complete);
    }

    #[test]
    fn files_with_digests_are_compared_one_by_one() {
        let digest = |byte: u8| Some(ContentDigest([byte; 32]));
        for (local, remote, agree) in [
            (vec![], vec![], true),
            (vec![digest(1), None], vec![digest(1), None], true),
            (vec![digest(1), None], vec![None, digest(2)], true),
            (vec![None, digest(1)], vec![digest(3), digest(1)], true),
            (vec![None, digest(1)], vec![None, digest(2)], false),
            (vec![None, digest(1)], vec![digest(3), digest(2)], false),
            // The server claimed to have the same files.
            (vec![None], vec![None, None], false),
        ] {
            assert_eq!(contents_agree(&local, &remote), agree);
            assert_eq!(contents_agree(&remote, &local), agree);
        }
    }

    #[test]
    fn contents_are_listed_for_the_same_entries_as_the_digest() {
        use crate::scan::location::Location;
        let named = |fields: Fields, path: &'static str| fields.with(|e| e.path = path).entry();
        let entries = [
            named(Fields::file(), "other"),
            named(Fields::directory(), "scope"),
            named(Fields::file(), "scope/.duet-stage-1"),
            named(Fields::file().with(|e| e.digest = None), "scope/a"),
            named(Fields::file(), "scope/a.tmp"),
            named(Fields::file(), "scope/b"),
            named(Fields::symlink(), "scope/link"),
            named(Fields::file(), "scope/skip"),
        ];
        let filter = ScanFilter::new(
            &crate::scan::ScanScope::new(PathBuf::from("scope"), vec![PathBuf::from("scope/skip")]),
            &vec![Location::Include(PathBuf::new())],
            &vec!["*.tmp".to_string()],
        )
        .unwrap();
        let expected = [None, Some(ContentDigest([9; 32]))];
        assert_eq!(contents(&entries, &filter), expected);
    }

    #[test]
    fn missing_entries_and_moved_boundaries_matter() {
        let symlink = |path: &str, target: &str| {
            DirEntryWithMeta::test_symlink(PathBuf::from(path), PathBuf::from(target))
        };
        let (a, b) = (symlink("a", "x"), symlink("b", "x"));
        let lists = [vec![], vec![&a], vec![&b], vec![&a, &b]];
        let digests: std::collections::HashSet<_> = lists.iter().cloned().map(digest).collect();
        assert_eq!(digests.len(), lists.len());

        assert_ne!(digest([&symlink("ab", "c")]), digest([&symlink("a", "bc")]));
    }
}
