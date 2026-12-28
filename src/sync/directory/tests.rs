#[cfg(any(target_os = "linux", target_os = "android"))]
use crate::sync::testing::mode;

use super::*;

#[cfg(any(target_os = "linux", target_os = "android"))]
#[test]
fn mode_independent_directory_handle_tracks_inode_across_replacement() {
    let dir = tempfile::tempdir().unwrap();
    let parent_path = dir.path().join("parent");
    let moved_path = dir.path().join("moved-parent");
    fs::create_dir(&parent_path).unwrap();
    fs::set_permissions(&parent_path, fs::Permissions::from_mode(0o000)).unwrap();
    let containing = open_directory_for_access(dir.path()).unwrap();
    let name = path_component_cstring(parent_path.file_name().unwrap(), "test parent").unwrap();
    let retained = open_permission_independent_directory_at(&containing, &name).unwrap();
    let expected = directory_identity(&retained, &parent_path, "test parent").unwrap();
    fs::rename(&parent_path, &moved_path).unwrap();
    fs::create_dir(&parent_path).unwrap();
    fs::set_permissions(&parent_path, fs::Permissions::from_mode(0o555)).unwrap();

    set_retained_mode(&retained, 0o700, &moved_path).unwrap();

    assert_eq!(mode(&moved_path), 0o700);
    assert_eq!(mode(&parent_path), 0o555);
    assert_eq!(
        directory_identity(&retained, &moved_path, "test parent").unwrap(),
        expected
    );
    set_retained_mode(&retained, 0o000, &moved_path).unwrap();
    assert_eq!(mode(&moved_path), 0o000);
    assert_eq!(mode(&parent_path), 0o555);
    fs::set_permissions(&moved_path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn descriptor_component_helper_rejects_non_components() {
    use std::ffi::OsStr;

    assert!(path_component_cstring(OsStr::new("output"), "test").is_ok());
    assert!(path_component_cstring(OsStr::new("../output"), "test").is_err());
    assert!(path_component_cstring(OsStr::new("."), "test").is_err());
    assert!(path_component_cstring(OsStr::from_bytes(b"bad\0name"), "test").is_err());
}

#[test]
fn directory_listings_can_be_repeated() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["a", "b"] {
        fs::write(dir.path().join(name), b"").unwrap();
    }
    let directory = fs::File::open(dir.path()).unwrap();
    // Repeated listings share one offset, and must not see an empty directory.
    for _ in 0..2 {
        let mut names = crate::root::directory_names(&directory).unwrap();
        names.sort();
        assert_eq!(names, ["a", "b"]);
    }
}
