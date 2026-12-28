use std::fs;

use crate::sync::plan::StagingReserve;
use crate::sync::testing::{filesystem_info, test_root};

use super::*;

#[test]
fn staging_write_capacity_rounds_and_preserves_exact_boundary() {
    let policy = StagingPolicy {
        limit_bytes: None,
        reserve: StagingReserve::Bytes(4_096),
    };
    let exact = staging_write_capacity(policy, filesystem_info(40_000, 12_288), 4_096);
    assert_eq!(exact.reserve_bytes, 4_096);
    assert_eq!(exact.required_bytes, 8_192);
    assert_eq!(exact.available_above_reserve, exact.required_bytes);

    let rounded = staging_write_capacity(policy, filesystem_info(40_000, 12_289), 4_097);
    assert_eq!(rounded.required_bytes, 12_288);
    assert_eq!(rounded.available_above_reserve, 8_193);
}

#[test]
fn staging_write_capacity_handles_reserve_exhaustion_and_overflow() {
    let exhausted = staging_write_capacity(
        StagingPolicy {
            limit_bytes: None,
            reserve: StagingReserve::Bytes(10_000),
        },
        filesystem_info(20_000, 9_999),
        0,
    );
    assert_eq!(exhausted.available_above_reserve, 0);
    assert_eq!(exhausted.required_bytes, 4_096);

    let overflow = staging_write_capacity(
        StagingPolicy {
            limit_bytes: None,
            reserve: StagingReserve::Bytes(0),
        },
        filesystem_info(u64::MAX, u64::MAX),
        u64::MAX,
    );
    assert_eq!(overflow.required_bytes, u64::MAX);
}

#[test]
fn staging_monitor_reserves_metadata_headroom_and_bounds_credit() {
    let monitor = StagingSpaceMonitor {
        root: test_root(),
        policy: StagingPolicy {
            limit_bytes: None,
            reserve: StagingReserve::Bytes(4_096),
        },
        state: Arc::new(Mutex::new(StagingSpaceMonitorState::default())),
    };
    let path = Path::new("output");
    let mut state = StagingSpaceMonitorState::default();

    monitor
        .refresh_with_filesystem_locked(path, 0, filesystem_info(100_000, 12_288), &mut state)
        .unwrap();
    assert_eq!(state.block_size, 4_096);
    assert_eq!(state.remaining_credit, 0);

    let error = monitor
        .refresh_with_filesystem_locked(path, 0, filesystem_info(100_000, 8_191), &mut state)
        .unwrap_err();
    assert!(error.to_string().contains("aborted before commit"));

    monitor
        .refresh_with_filesystem_locked(
            path,
            1,
            filesystem_info(200_000_000, 100_000_000),
            &mut state,
        )
        .unwrap();
    assert_eq!(
        state.remaining_credit,
        STAGING_CAPACITY_WINDOW_BYTES - 4_096
    );
}

#[test]
fn staging_filesystem_count_conversion_falls_back_and_saturates() {
    let info = staging_filesystem_info_from_counts(
        u64::MAX,
        u64::MAX,
        100,
        17,
        0,
        4096,
        Path::new("base"),
    )
    .unwrap();
    assert_eq!(info.block_size, 4096);
    assert_eq!(info.total_bytes, u64::MAX);
    assert_eq!(info.available_bytes, u64::MAX);
    assert_eq!(info.available_inodes, 17);
}

#[test]
fn staging_filesystem_count_conversion_marks_inode_less_filesystems_unknown() {
    let info =
        staging_filesystem_info_from_counts(100, 50, 0, 0, 4096, 4096, Path::new("base")).unwrap();

    assert_eq!(info.available_inodes, u64::MAX);
}

#[test]
fn reports_staging_filesystem_capacity() {
    let dir = tempfile::tempdir().unwrap();
    let info = staging_filesystem_info(&SyncRoot::open(dir.path()).unwrap()).unwrap();

    assert!(info.block_size > 0);
    assert!(info.total_bytes > 0);
    assert!(info.available_bytes <= info.total_bytes);
    assert!(!info.cow_clone_supported);
}

#[test]
fn reports_staging_capacity_through_symlink_base() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target");
    let link = dir.path().join("link");
    fs::create_dir(&target).unwrap();
    std::os::unix::fs::symlink(&target, &link).unwrap();

    let target_info = staging_filesystem_info(&SyncRoot::open(&target).unwrap()).unwrap();
    let link_info = staging_filesystem_info(&SyncRoot::open(&link).unwrap()).unwrap();
    assert_eq!(link_info.block_size, target_info.block_size);
    assert_eq!(link_info.total_bytes, target_info.total_bytes);
}
