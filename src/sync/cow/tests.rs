use std::io::{Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};

use crate::sync::apply::{apply_diff_bytes, apply_diff_copy, StreamedOutputVerifier};
use crate::sync::capacity::staging_filesystem_info_with_clone_probe;
use crate::sync::testing::{stage_directories, test_file_entry, test_staging};
use crate::sync::verify::content_digest;

use super::*;

fn run_test_streamed_delta(
    old: &[u8],
    expected: &[u8],
    clone_backed: bool,
    apply: impl FnOnce(&mut fs::File, &mut fs::File, &mut StreamedOutputVerifier, &mut u64, bool),
) -> (Vec<u8>, Vec<u8>) {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("file.txt");
    fs::write(&target, old).unwrap();
    let mut source = fs::File::open(&target).unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let mut output = TempOutput::new(target.clone(), staging.shared()).unwrap();
    if clone_backed {
        output.file.as_mut().unwrap().write_all(old).unwrap();
    }
    let mut entry = test_file_entry("file.txt", expected);
    entry.set_digest(Some(content_digest(expected)));
    let mut verifier = StreamedOutputVerifier::new();
    let mut output_position = 0;

    apply(
        &mut source,
        output.file.as_mut().unwrap(),
        &mut verifier,
        &mut output_position,
        clone_backed,
    );
    output
        .file
        .as_ref()
        .unwrap()
        .set_len(output_position)
        .unwrap();
    verifier.verify(&entry).unwrap();

    (
        fs::read(output.temp_path()).unwrap(),
        fs::read(target).unwrap(),
    )
}

#[test]
fn clone_backed_localized_replacement_remains_private() {
    let old = b"abcDEFghi";
    let expected = b"abcxyzghi";
    let (staged, target) = run_test_streamed_delta(
        old,
        expected,
        true,
        |source, output, verifier, position, clone_backed| {
            apply_diff_copy(source, output, verifier, position, clone_backed, 0, 3).unwrap();
            apply_diff_bytes(output, verifier, position, b"xyz").unwrap();
            apply_diff_copy(source, output, verifier, position, clone_backed, 6, 3).unwrap();
        },
    );

    assert_eq!(staged, expected);
    assert_eq!(target, old);
}

#[test]
fn clone_backed_delta_materializes_moved_copy_ranges() {
    let (staged, target) = run_test_streamed_delta(
        b"abcdef",
        b"defabc",
        true,
        |source, output, verifier, position, clone_backed| {
            apply_diff_copy(source, output, verifier, position, clone_backed, 3, 3).unwrap();
            apply_diff_copy(source, output, verifier, position, clone_backed, 0, 3).unwrap();
        },
    );

    assert_eq!(staged, b"defabc");
    assert_eq!(target, b"abcdef");
}

#[test]
fn clone_backed_delta_grows_with_literal_bytes() {
    let (staged, target) = run_test_streamed_delta(
        b"abc",
        b"abcdef",
        true,
        |source, output, verifier, position, clone_backed| {
            apply_diff_copy(source, output, verifier, position, clone_backed, 0, 3).unwrap();
            apply_diff_bytes(output, verifier, position, b"def").unwrap();
        },
    );

    assert_eq!(staged, b"abcdef");
    assert_eq!(target, b"abc");
}

#[test]
fn clone_backed_delta_truncates_after_shrink() {
    let (staged, target) = run_test_streamed_delta(
        b"abcdef",
        b"abc",
        true,
        |source, output, verifier, position, clone_backed| {
            apply_diff_copy(source, output, verifier, position, clone_backed, 0, 3).unwrap();
        },
    );

    assert_eq!(staged, b"abc");
    assert_eq!(target, b"abcdef");
}

#[test]
fn unsupported_clone_uses_byte_identical_materialized_delta() {
    assert!(clone_error_is_unsupported(&io::Error::from_raw_os_error(
        libc::EXDEV
    )));
    assert!(clone_error_is_unsupported(&io::Error::from_raw_os_error(
        libc::EOPNOTSUPP
    )));
    assert!(!clone_error_is_unsupported(&io::Error::from_raw_os_error(
        libc::EACCES
    )));
    assert!(!clone_error_is_unsupported(&io::Error::from_raw_os_error(
        libc::EIO
    )));
    #[cfg(target_os = "linux")]
    assert!(clone_error_is_unsupported(&io::Error::from_raw_os_error(
        libc::EBADF
    )));

    let (staged, target) = run_test_streamed_delta(
        b"abcdef",
        b"abXYZf",
        false,
        |source, output, verifier, position, clone_backed| {
            apply_diff_copy(source, output, verifier, position, clone_backed, 0, 2).unwrap();
            apply_diff_bytes(output, verifier, position, b"XYZ").unwrap();
            apply_diff_copy(source, output, verifier, position, clone_backed, 5, 1).unwrap();
        },
    );

    assert_eq!(staged, b"abXYZf");
    assert_eq!(target, b"abcdef");
}

#[test]
fn platform_clone_creates_private_normalized_output_when_supported() {
    let dir = tempfile::tempdir().unwrap();
    let source_path = dir.path().join("source");
    fs::write(&source_path, b"clone contents").unwrap();
    let source = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(&source_path)
        .unwrap();

    #[cfg(target_os = "macos")]
    {
        let name = std::ffi::CString::new("user.duet-clone-test").unwrap();
        let value = b"source-only";
        assert_eq!(
            unsafe {
                libc::fsetxattr(
                    source.as_raw_fd(),
                    name.as_ptr(),
                    value.as_ptr().cast(),
                    value.len(),
                    0,
                    0,
                )
            },
            0
        );
    }
    fs::set_permissions(&source_path, fs::Permissions::from_mode(0o444)).unwrap();

    let staging = test_staging(dir.path()).unwrap();
    let (path, name, mut file) = match staging.shared.clone_output(&source).unwrap() {
        CloneOutput::Unsupported => return,
        CloneOutput::Cloned(path, name, file) => (path, name, file),
    };

    assert_eq!(fs::read(&path).unwrap(), b"clone contents");
    assert_eq!(file.metadata().unwrap().mode() & 0o7777, 0o600);
    assert_eq!(file.metadata().unwrap().uid(), unsafe { libc::geteuid() });
    #[cfg(target_os = "macos")]
    {
        let names = macos_xattr_names(&file, &path).unwrap().collect::<Vec<_>>();
        assert!(!names
            .iter()
            .any(|name| name.as_slice() == b"user.duet-clone-test"));
        assert!(macos_acl_is_empty(&file, &path).unwrap());
    }

    file.seek(SeekFrom::Start(6)).unwrap();
    file.write_all(b"COW").unwrap();
    file.set_len(9).unwrap();
    file.flush().unwrap();
    assert_eq!(fs::read(&path).unwrap(), b"clone COW");
    assert_eq!(fs::read(&source_path).unwrap(), b"clone contents");
    assert_eq!(fs::metadata(&source_path).unwrap().mode() & 0o7777, 0o444);

    drop(file);
    unlinkat(staging.shared.directory.as_raw_fd(), &name, 0).unwrap();
}

#[test]
fn cow_clone_probe_cleans_private_staging() {
    let dir = tempfile::tempdir().unwrap();
    let base = dir.path();

    let _ = staging_filesystem_info_with_clone_probe(&SyncRoot::open(base).unwrap()).unwrap();

    assert!(stage_directories(base).is_empty());
    assert!(!base.join(".duet-cow-probe-source").exists());
    assert!(!base.join(".duet-cow-probe-clone").exists());
}

#[test]
fn darwin_acl_results_are_not_inverted() {
    let error = |code| io::Error::from_raw_os_error(code);
    assert!(!darwin_acl_is_empty(0, error(0)).unwrap());
    // errno is only meaningful after a failure.
    assert!(!darwin_acl_is_empty(0, error(libc::EINVAL)).unwrap());
    assert!(darwin_acl_is_empty(-1, error(libc::EINVAL)).unwrap());
    assert_eq!(
        darwin_acl_is_empty(-1, error(libc::ENOMEM))
            .unwrap_err()
            .raw_os_error(),
        Some(libc::ENOMEM)
    );
}

#[test]
fn provenance_is_the_only_clone_attribute_that_may_remain() {
    assert!(!is_removable_clone_xattr(b"com.apple.provenance"));
    for name in [&b"com.apple.quarantine"[..], b"com.apple.provenance2", b""] {
        assert!(is_removable_clone_xattr(name));
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[test]
fn unusable_clones_fall_back_to_copies_only_once_removed() {
    let dir = tempfile::tempdir().unwrap();
    let staging = test_staging(dir.path()).unwrap();
    let shared = staging.shared();
    let (path, name, _file) = shared.create_output().unwrap();

    let outcome = shared.discard_unusable_clone(&name, &path, eyre!("normalization failed"));
    assert!(matches!(outcome, Ok(CloneOutput::Unsupported)));
    assert!(!path.exists());

    let error = shared
        .discard_unusable_clone(&name, &path, eyre!("normalization failed"))
        .err()
        .unwrap();
    let error = format!("{error:#}");
    assert!(error.contains("normalization failed"), "{}", error);
    assert!(error.contains("additionally failed to remove"), "{}", error);
    staging.finish().unwrap();
}
