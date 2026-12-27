//! Checks of what the server reports. The client acts on these paths, so a server that
//! is broken or compromised must not get to choose them outside the requested scope.

use color_eyre::eyre::{eyre, Result};

use crate::scan::{Change, DirEntryWithMeta, ScanFilter};
use crate::state::{Changes, Entries};
use crate::sync;

pub(crate) fn validate_changes(filter: &ScanFilter, changes: &Changes) -> Result<()> {
    sync::validate_changes(changes)?;
    for change in changes {
        match change {
            Change::Added(entry) | Change::Modified(_, entry) => validate_found(filter, entry)?,
            Change::Removed(entry) => validate_scope(filter, entry)?,
        }
    }
    Ok(())
}

pub(crate) fn validate_entries(filter: &ScanFilter, entries: &Entries) -> Result<()> {
    sync::validate_manifest(entries)?;
    for entry in entries {
        validate_found(filter, entry)?;
    }
    Ok(())
}

fn validate_scope(filter: &ScanFilter, entry: &DirEntryWithMeta) -> Result<()> {
    if !filter.reports(entry.path()) {
        return Err(eyre!(
            "{} is outside the scope of this sync",
            crate::actions::show_path(entry.path())
        ));
    }
    Ok(())
}

fn validate_found(filter: &ScanFilter, entry: &DirEntryWithMeta) -> Result<()> {
    validate_scope(filter, entry)?;
    if entry.is_file() && entry.digest().is_none() {
        return Err(eyre!(
            "{} has no content digest",
            crate::actions::show_path(entry.path())
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::scan::location::Location;
    use crate::scan::ScanScope;

    fn filter() -> ScanFilter {
        ScanFilter::new(
            &ScanScope::new(PathBuf::new(), vec![PathBuf::from("allowed/skipped")]),
            &vec![
                Location::Exclude(PathBuf::from(".")),
                Location::Include(PathBuf::from("allowed")),
                Location::Exclude(PathBuf::from("allowed/private")),
                Location::Include(PathBuf::from("allowed/private/keep")),
            ],
            &vec!["*.tmp".to_string()],
        )
        .unwrap()
    }

    fn file(path: &str) -> DirEntryWithMeta {
        let mut entry = DirEntryWithMeta::test_file(PathBuf::from(path), 1);
        entry.set_digest(Some(sync::content_digest(b"contents")));
        entry
    }

    fn error(changes: Vec<Change>) -> String {
        validate_changes(&filter(), &changes)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn changes_within_the_scope_are_accepted() {
        validate_changes(
            &filter(),
            &vec![
                Change::Added(DirEntryWithMeta::test_dir(PathBuf::from("allowed"))),
                Change::Modified(file("allowed/a"), file("allowed/a")),
                Change::Added(file("allowed/private/keep")),
            ],
        )
        .unwrap();
        validate_entries(&filter(), &vec![file("allowed/a"), file("allowed/b")]).unwrap();
    }

    #[test]
    fn paths_outside_the_scope_are_rejected() {
        for path in [
            ".ssh/authorized_keys",
            "allowed-not",
            "allowed/skipped",
            "allowed/skipped/a",
            "allowed/private",
            "allowed/private/a",
            "allowed/a.tmp",
            "allowed/dir.tmp/a",
        ] {
            for change in [
                Change::Added(file(path)),
                Change::Modified(file(path), file(path)),
                Change::Removed(file(path)),
            ] {
                let error = error(vec![change]);
                assert!(error.contains("outside the scope"), "{}: {}", path, error);
            }
            assert!(
                validate_entries(&filter(), &vec![file(path)]).is_err(),
                "{}",
                path
            );
        }
    }

    #[test]
    fn unsafe_and_reserved_paths_are_rejected() {
        for path in [
            "../a",
            "/etc/passwd",
            "allowed/../../a",
            "allowed/./a",
            "",
            "allowed/.duet-stage-1/a",
        ] {
            assert!(
                validate_changes(&filter(), &vec![Change::Removed(file(path))]).is_err(),
                "{}",
                path
            );
        }
    }

    #[test]
    fn a_restricted_sync_rejects_the_rest_of_the_profile() {
        let filter = ScanFilter::new(
            &ScanScope::new(PathBuf::from("allowed/sub"), Vec::new()),
            &vec![Location::Include(PathBuf::new())],
            &Vec::new(),
        )
        .unwrap();
        validate_changes(&filter, &vec![Change::Added(file("allowed/sub/a"))]).unwrap();
        assert!(validate_changes(&filter, &vec![Change::Added(file("allowed/a"))]).is_err());
    }

    #[test]
    fn inconsistent_changes_are_rejected() {
        let renamed = Change::Modified(file("allowed/a"), file("allowed/b"));
        assert!(error(vec![renamed]).contains("also refers to"));

        let mut both =
            DirEntryWithMeta::test_symlink(PathBuf::from("allowed/link"), PathBuf::from("/etc"));
        both.test_set_is_dir();
        assert!(error(vec![Change::Added(both)]).contains("both a directory and a symlink"));

        let mut unhashed = file("allowed/a");
        unhashed.set_digest(None);
        assert!(error(vec![Change::Added(unhashed)]).contains("no content digest"));
    }

    #[test]
    fn unsorted_and_repeated_paths_are_rejected() {
        for paths in [["allowed/b", "allowed/a"], ["allowed/a", "allowed/a"]] {
            let entries: Vec<_> = paths.iter().map(|path| file(path)).collect();
            assert!(validate_entries(&filter(), &entries).is_err());
            let changes = entries.into_iter().map(Change::Added).collect();
            assert!(error(changes).contains("increasing path order"));
        }
    }
}
