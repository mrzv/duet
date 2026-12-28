use crate::sync::testing::{preflight_apply, test_applier, test_file_entry};
use crate::sync::verify::content_digest;

use super::*;

#[test]
fn actions_on_internal_artifacts_are_rejected() {
    for path in [".duet-stage-1-2-3", "dir/.duet-prune-1-2-cache/file"] {
        let entry = test_file_entry(path, b"data");
        for change in [
            Change::Added(entry.clone()),
            Change::Removed(entry.clone()),
            Change::Modified(entry.clone(), entry.clone()),
        ] {
            let error = validate_actions(&[Action::Local(change)]).unwrap_err();
            assert!(error.to_string().contains("reserved for Duet"), "{}", error);
        }
        // Snapshots saved before the rule existed must still load.
        validate_entries("state file", &[entry]).unwrap();
    }
    let user_file = test_file_entry("dir/.duet-notes", b"data");
    validate_actions(&[Action::Local(Change::Added(user_file))]).unwrap();
}

#[test]
fn staged_structure_rejects_order_duplicates_and_compound_path_mismatches() {
    let malformed_actions = [
        vec![
            Action::Remote(Change::Removed(test_file_entry("b", b"b"))),
            Action::Remote(Change::Removed(test_file_entry("a", b"a"))),
        ],
        vec![
            Action::Remote(Change::Removed(test_file_entry("a", b"a"))),
            Action::Local(Change::Removed(test_file_entry("a", b"a"))),
        ],
        vec![Action::Conflict(
            Change::Removed(test_file_entry("a", b"a")),
            Change::Removed(test_file_entry("b", b"b")),
        )],
        vec![Action::Remote(Change::Modified(
            test_file_entry("a", b"old"),
            test_file_entry("b", b"new"),
        ))],
        vec![Action::Local(Change::Removed(test_file_entry("./a", b"a")))],
        vec![Action::Local(Change::Removed(test_file_entry(
            "dir/./a", b"a",
        )))],
        vec![Action::Local(Change::Removed(test_file_entry(
            "dir//a", b"a",
        )))],
    ];
    for actions in malformed_actions {
        let result =
            validate_actions(&actions).and_then(|()| validate_staged_structure(&actions, &[]));
        assert!(result.is_err(), "{:?}", actions);
    }

    let dir = tempfile::tempdir().unwrap();
    let duplicate_old = vec![test_file_entry("a", b"a"), test_file_entry("a", b"a")];
    let error = test_applier(dir.path().to_path_buf(), Vec::new(), duplicate_old, None)
        .prepare()
        .err()
        .unwrap();
    assert!(
        error.to_string().contains("strictly increasing path order"),
        "{}",
        error
    );

    let aliased_old = vec![test_file_entry("./a", b"a")];
    let error = test_applier(dir.path().to_path_buf(), Vec::new(), aliased_old, None)
        .prepare()
        .err()
        .unwrap();
    assert!(
        format!("{error:#}").contains("canonical components"),
        "{:#}",
        error
    );
}

#[test]
fn strong_actions_reject_regular_files_without_digests() {
    let mut entry = test_file_entry("file.txt", b"contents");
    entry.set_digest(None);
    let actions = vec![Action::Local(Change::Added(entry.clone()))];
    assert!(validate_strong_actions(&actions).is_err());

    entry.set_digest(Some(content_digest(b"contents")));
    let actions = vec![Action::Local(Change::Added(entry))];
    validate_strong_actions(&actions).unwrap();
}

#[test]
fn safe_join_rejects_paths_that_escape_base() {
    let base = Path::new("/tmp/base");

    assert!(safe_join(base, Path::new("file.txt")).is_ok());
    assert!(safe_join(base, Path::new("dir/file.txt")).is_ok());
    assert!(safe_join(base, Path::new("../file.txt")).is_err());
    assert!(safe_join(base, Path::new("dir/../file.txt")).is_err());
    assert!(safe_join(base, Path::new("/tmp/file.txt")).is_err());
}

#[test]
fn preflight_rejects_action_paths_that_escape_base() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path().to_path_buf();
    let actions = vec![Action::Local(Change::Added(Entry::test_file(
        PathBuf::from("../escape.txt"),
        0,
    )))];

    let error = preflight_apply(&base, &actions).unwrap_err().to_string();

    assert!(error.contains("invalid action entry path"), "{}", error);
}
