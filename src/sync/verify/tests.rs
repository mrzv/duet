use crate::sync::testing::{test_file_entry, test_root};

use super::*;

thread_local! {
    /// How often this thread has hashed something that a sync changes.
    pub(in crate::sync) static TARGET_HASHES: std::cell::Cell<usize> = std::cell::Cell::new(0);
}

#[test]
fn strong_verification_rejects_adler_collision() {
    let dir = tempfile::tempdir().unwrap();
    let expected = [10, 10, 10, 10];
    let collision = [11, 9, 9, 11];
    assert_eq!(
        adler32::adler32(&expected[..]).unwrap(),
        adler32::adler32(&collision[..]).unwrap()
    );
    std::fs::write(dir.path().join("file"), collision).unwrap();
    let mut entry = test_file_entry("file", &expected);
    entry.set_digest(Some(content_digest(&expected)));

    let error = verify_file_matches_entry(&test_root(), &dir.path().join("file"), &entry, "target")
        .unwrap_err();

    assert!(
        error.to_string().contains("strong digest mismatch"),
        "{}",
        error
    );
}

#[test]
fn only_settled_files_show_all_writes() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("file"), b"contents").unwrap();
    let mut fingerprint =
        FileFingerprint::from_metadata(&fs::metadata(dir.path().join("file")).unwrap());
    fingerprint.ctime_sec = 100;
    fingerprint.ctime_nsec = 500;
    let at = |nanos| SystemTime::UNIX_EPOCH + Duration::from_nanos(nanos);

    assert!(fingerprint.shows_writes_since(at(101_000_000_500)));
    assert!(!fingerprint.shows_writes_since(at(101_000_000_499)));
    assert!(!fingerprint.shows_writes_since(at(99_000_000_000)));
    fingerprint.ctime_nsec = 0;
    assert!(!fingerprint.shows_writes_since(at(200_000_000_000)));
}

#[test]
fn file_verification_rejects_symlink_to_matching_contents() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("target.txt"), b"contents").unwrap();
    std::os::unix::fs::symlink("target.txt", dir.path().join("link.txt")).unwrap();
    let entry = test_file_entry("link.txt", b"contents");

    let error = verify_file_matches_entry(
        &test_root(),
        &dir.path().join("link.txt"),
        &entry,
        "verification target",
    )
    .unwrap_err();

    assert!(error.to_string().contains("failed to open file"));
}
