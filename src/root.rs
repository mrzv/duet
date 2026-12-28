//! Access to the files below a synchronization root that cannot leave it.
//!
//! Resolving a path like `base/dir/file` by name follows a symlink at `dir`, whether it
//! has always been there or just replaced the directory that was scanned. Everything
//! here starts from a retained handle of the root instead, opens one component at a
//! time, and refuses symlinks. Only the path of the root itself may contain them.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::os::unix::io::{AsRawFd, FromRawFd, IntoRawFd, RawFd};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use color_eyre::eyre::{eyre, Result, WrapErr};

/// The name of a directory within itself.
pub const DOT: &CStr = match CStr::from_bytes_with_nul(b".\0") {
    Ok(name) => name,
    Err(_) => panic!("the name must be a C string"),
};

/// A retained synchronization root. Its methods take paths that start with the path of
/// the root, so that they can be shown in errors.
#[derive(Clone, Debug)]
pub struct SyncRoot(Arc<RetainedRoot>);

#[derive(Debug)]
struct RetainedRoot {
    path: PathBuf,
    /// The path that `path` was resolved from, which may lead through symlinks.
    configured: PathBuf,
    directory: fs::File,
}

/// What `fs::Metadata` provides, but for a name in an open directory. The standard library
/// can only inspect files that are open or whose whole path is resolved again.
#[derive(Clone, Copy)]
pub struct Stat(libc::stat);

// The width of most fields depends on the platform.
#[allow(clippy::unnecessary_cast)]
impl Stat {
    pub fn of(file: &fs::File) -> io::Result<Self> {
        let mut stat = std::mem::MaybeUninit::uninit();
        cvt(unsafe { libc::fstat(file.as_raw_fd(), stat.as_mut_ptr()) })?;
        Ok(Self(unsafe { stat.assume_init() }))
    }

    /// Inspect `name`, which is not followed if it is a symlink.
    pub fn at(directory: RawFd, name: &CStr) -> io::Result<Self> {
        Ok(Self(fstatat_nofollow(directory, name)?))
    }

    fn file_type(&self) -> libc::mode_t {
        self.0.st_mode & libc::S_IFMT
    }

    pub fn is_dir(&self) -> bool {
        self.file_type() == libc::S_IFDIR
    }

    pub fn is_file(&self) -> bool {
        self.file_type() == libc::S_IFREG
    }

    pub fn is_symlink(&self) -> bool {
        self.file_type() == libc::S_IFLNK
    }

    pub fn mode(&self) -> u32 {
        self.0.st_mode as u32
    }

    pub fn dev(&self) -> u64 {
        self.0.st_dev as u64
    }

    pub fn ino(&self) -> u64 {
        self.0.st_ino as u64
    }

    pub fn nlink(&self) -> u64 {
        self.0.st_nlink as u64
    }

    pub fn uid(&self) -> u32 {
        self.0.st_uid
    }

    pub fn gid(&self) -> u32 {
        self.0.st_gid
    }

    pub fn size(&self) -> u64 {
        self.0.st_size as u64
    }

    pub fn mtime(&self) -> i64 {
        self.0.st_mtime as i64
    }

    pub fn mtime_nsec(&self) -> i64 {
        self.0.st_mtime_nsec as i64
    }

    pub fn ctime(&self) -> i64 {
        self.0.st_ctime as i64
    }

    pub fn ctime_nsec(&self) -> i64 {
        self.0.st_ctime_nsec as i64
    }
}

/// Something in a directory, which it is not followed out of if it is a symlink.
pub struct Child {
    pub path: PathBuf,
    pub is_dir: bool,
}

impl SyncRoot {
    pub fn open(path: &Path) -> Result<Self> {
        Self::open_resolved(path, path)
    }

    /// Open the root at `path`, which `configured` was resolved to.
    pub fn open_resolved(path: &Path, configured: &Path) -> Result<Self> {
        let directory = fs::OpenOptions::new()
            .read(true)
            .custom_flags(directory_access_flag() | libc::O_DIRECTORY | libc::O_CLOEXEC)
            .open(path)
            .wrap_err_with(|| format!("unable to open sync root {}", path.display()))?;
        Ok(Self(Arc::new(RetainedRoot {
            path: path.to_path_buf(),
            configured: configured.to_path_buf(),
            directory,
        })))
    }

    pub fn path(&self) -> &Path {
        &self.0.path
    }

    /// Fail if the path of the root, or the one it was resolved from, now leads elsewhere.
    /// What this handle still reaches must then not be recorded as the state of that path.
    pub fn verify_in_place(&self) -> Result<()> {
        let opened = Stat::of(&self.0.directory)
            .wrap_err_with(|| format!("unable to inspect sync root {}", self.path().display()))?;
        for path in [&self.0.path, &self.0.configured] {
            let current = fs::metadata(path)
                .wrap_err_with(|| format!("unable to inspect sync root {}", path.display()))?;
            if (current.dev(), current.ino()) != (opened.dev(), opened.ino()) {
                return Err(eyre!(
                    "sync root {} was replaced during the sync",
                    path.display()
                ));
            }
        }
        Ok(())
    }

    pub fn device(&self) -> io::Result<u64> {
        Ok(self.0.directory.metadata()?.dev())
    }

    /// Open the directory that contains `path`, and return it with the last component.
    pub fn open_parent(&self, path: &Path) -> io::Result<(fs::File, CString)> {
        let (parents, name) = self.components(path)?;
        let name = name.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "the sync root itself is not inside of it",
            )
        })?;
        Ok((self.descend(&parents)?, name))
    }

    /// Open a directory in order to access what it contains. This does not need
    /// permission to list it.
    pub fn open_directory(&self, path: &Path) -> io::Result<fs::File> {
        match self.components(path)? {
            (parents, Some(name)) => open_directory_at(&self.descend(&parents)?, &name),
            // Reaching its "." would need permission to search it.
            (_, None) => self.0.directory.try_clone(),
        }
    }

    /// Open a directory in order to list it.
    pub fn open_listing(&self, path: &Path) -> io::Result<fs::File> {
        let directory = self.open_directory(path)?;
        openat_file(
            directory.as_raw_fd(),
            DOT,
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0,
        )
    }

    /// Open a regular file for reading. Never blocks, whatever is there instead of it.
    pub fn open_file(&self, path: &Path) -> io::Result<fs::File> {
        self.open_file_with(path, libc::O_RDONLY)
    }

    pub fn open_file_with(&self, path: &Path, access: libc::c_int) -> io::Result<fs::File> {
        let (parent, name) = self.open_parent(path)?;
        open_file_at(&parent, &name, access)
    }

    /// Inspect `path` without following it.
    pub fn stat(&self, path: &Path) -> io::Result<Stat> {
        match self.components(path)? {
            (parents, Some(name)) => Stat::at(self.descend(&parents)?.as_raw_fd(), &name),
            (_, None) => Stat::of(&self.0.directory),
        }
    }

    /// Whether a path relative to the root exists. This is the only method that follows
    /// symlinks, so it must not decide where to read or write.
    pub fn relative_path_exists(&self, relative: &Path) -> io::Result<bool> {
        let path = CString::new(Path::new(".").join(relative).as_os_str().as_bytes())?;
        match cvt(unsafe {
            libc::faccessat(self.0.directory.as_raw_fd(), path.as_ptr(), libc::F_OK, 0)
        }) {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    pub fn statvfs(&self) -> io::Result<libc::statvfs> {
        let mut stats = std::mem::MaybeUninit::uninit();
        // Not every platform supports this for handles that only give access.
        let directory = self.open_listing(self.path())?;
        cvt(unsafe { libc::fstatvfs(directory.as_raw_fd(), stats.as_mut_ptr()) })?;
        Ok(unsafe { stats.assume_init() })
    }

    pub fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        let (parent, name) = self.open_parent(path)?;
        readlinkat(parent.as_raw_fd(), &name)
    }

    pub fn children(&self, path: &Path) -> io::Result<Vec<Child>> {
        let directory = self.open_listing(path)?;
        let mut children = Vec::new();
        for name in directory_names(&directory)? {
            let stat = Stat::at(directory.as_raw_fd(), &CString::new(name.as_bytes())?)?;
            children.push(Child {
                path: path.join(name),
                is_dir: stat.is_dir(),
            });
        }
        Ok(children)
    }

    /// The names of the directories above `path` and of `path` itself, unless it is the
    /// root.
    fn components(&self, path: &Path) -> io::Result<(Vec<CString>, Option<CString>)> {
        let invalid = || {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "{} is not a path inside of the sync root {}",
                    path.display(),
                    self.path().display()
                ),
            )
        };
        let relative = path.strip_prefix(self.path()).map_err(|_| invalid())?;
        let mut names = relative
            .components()
            .map(|component| match component {
                Component::Normal(name) => Ok(CString::new(name.as_bytes())?),
                _ => Err(invalid()),
            })
            .collect::<io::Result<Vec<_>>>()?;
        let last = names.pop();
        Ok((names, last))
    }

    fn descend(&self, names: &[CString]) -> io::Result<fs::File> {
        let mut directory = self.0.directory.try_clone()?;
        let mut path = self.path().to_path_buf();
        for name in names {
            path.push(OsStr::from_bytes(name.as_bytes()));
            directory = open_directory_at(&directory, name).map_err(|error| {
                match error.raw_os_error() {
                    // Which one a symlink causes depends on the platform.
                    Some(libc::ENOTDIR | libc::ELOOP | libc::EMLINK) => io::Error::new(
                        io::ErrorKind::NotADirectory,
                        format!("{} is a symlink or not a directory", path.display()),
                    ),
                    _ => error,
                }
            })?;
        }
        Ok(directory)
    }
}

/// Open the regular file `name` without following it, and without waiting for the other
/// end if it is a named pipe.
pub fn open_file_at(parent: &fs::File, name: &CStr, access: libc::c_int) -> io::Result<fs::File> {
    let file = openat_file(
        parent.as_raw_fd(),
        name,
        access | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        0,
    )?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a regular file", name.to_string_lossy()),
        ));
    }
    Ok(file)
}

pub fn open_directory_at(parent: &fs::File, name: &CStr) -> io::Result<fs::File> {
    openat_file(
        parent.as_raw_fd(),
        name,
        directory_access_flag() | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        0,
    )
}

pub fn openat_file(
    directory: RawFd,
    name: &CStr,
    flags: libc::c_int,
    mode: libc::mode_t,
) -> io::Result<fs::File> {
    let fd = unsafe { libc::openat(directory, name.as_ptr(), flags, mode as libc::c_uint) };
    if fd == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(unsafe { fs::File::from_raw_fd(fd) })
    }
}

pub fn fstatat_nofollow(directory: RawFd, name: &CStr) -> io::Result<libc::stat> {
    let mut stat = std::mem::MaybeUninit::uninit();
    cvt(unsafe {
        libc::fstatat(
            directory,
            name.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    })?;
    Ok(unsafe { stat.assume_init() })
}

pub fn readlinkat(directory: RawFd, name: &CStr) -> io::Result<PathBuf> {
    let mut target = vec![0u8; 256];
    loop {
        let length = unsafe {
            libc::readlinkat(
                directory,
                name.as_ptr(),
                target.as_mut_ptr() as *mut libc::c_char,
                target.len(),
            )
        };
        if length == -1 {
            return Err(io::Error::last_os_error());
        }
        // A target that fills the buffer may have been cut off.
        if (length as usize) < target.len() {
            target.truncate(length as usize);
            return Ok(PathBuf::from(OsString::from_vec(target)));
        }
        target.resize(target.len() * 2, 0);
    }
}

pub fn cvt(result: libc::c_int) -> io::Result<()> {
    if result == -1 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
pub fn directory_access_flag() -> libc::c_int {
    libc::O_PATH
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "solaris",
    target_os = "illumos"
))]
pub fn directory_access_flag() -> libc::c_int {
    libc::O_SEARCH
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "android",
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "solaris",
    target_os = "illumos"
)))]
pub fn directory_access_flag() -> libc::c_int {
    // Other Unix targets retain the portable O_RDONLY behavior; mode-0300
    // directories are not guaranteed to be supported there.
    libc::O_RDONLY
}

/// The names in a directory, except for "." and "..".
pub fn directory_names(directory: &fs::File) -> io::Result<Vec<OsString>> {
    let mut stream = DirectoryStream::new(directory)?;
    let mut names = Vec::new();
    while let Some(name) = stream.next_name()? {
        if name != b"." && name != b".." {
            names.push(OsString::from_vec(name));
        }
    }
    Ok(names)
}

struct DirectoryStream(*mut libc::DIR);

impl DirectoryStream {
    fn new(directory: &fs::File) -> io::Result<Self> {
        let duplicated = directory.try_clone()?;
        let stream = unsafe { libc::fdopendir(duplicated.as_raw_fd()) };
        if stream.is_null() {
            return Err(io::Error::last_os_error());
        }
        // The stream closes the descriptor from now on.
        let _ = duplicated.into_raw_fd();
        // The duplicate shares its offset with a handle that may have been read.
        unsafe { libc::rewinddir(stream) };
        Ok(Self(stream))
    }

    fn next_name(&mut self) -> io::Result<Option<Vec<u8>>> {
        let entry = checked_readdir(|| unsafe { libc::readdir(self.0) })?;
        Ok(entry.map(|entry| {
            unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) }
                .to_bytes()
                .to_vec()
        }))
    }
}

impl Drop for DirectoryStream {
    fn drop(&mut self) {
        unsafe { libc::closedir(self.0) };
    }
}

/// `readdir` returns NULL both at the end and on failure, and only sets `errno`
/// for the latter.
fn checked_readdir(
    readdir: impl FnOnce() -> *mut libc::dirent,
) -> io::Result<Option<*mut libc::dirent>> {
    unsafe { *errno_location() = 0 };
    let entry = readdir();
    if !entry.is_null() {
        return Ok(Some(entry));
    }
    let error = io::Error::last_os_error();
    match error.raw_os_error() {
        Some(0) | None => Ok(None),
        Some(_) => Err(error),
    }
}

fn errno_location() -> *mut libc::c_int {
    #[cfg(any(target_os = "android", target_os = "netbsd", target_os = "openbsd"))]
    use libc::__errno as location;
    #[cfg(not(any(
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "android",
        target_os = "netbsd",
        target_os = "openbsd"
    )))]
    use libc::__errno_location as location;
    #[cfg(any(target_vendor = "apple", target_os = "freebsd"))]
    use libc::__error as location;
    unsafe { location() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    fn example() -> (tempfile::TempDir, SyncRoot, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let (base, outside) = (dir.path().join("base"), dir.path().join("outside"));
        fs::create_dir_all(base.join("dir/sub")).unwrap();
        fs::create_dir_all(outside.join("sub")).unwrap();
        fs::write(base.join("dir/sub/file"), b"inside").unwrap();
        fs::write(outside.join("sub/file"), b"outside").unwrap();
        let root = SyncRoot::open(&base).unwrap();
        (dir, root, base)
    }

    #[test]
    fn paths_below_the_root_are_reachable() {
        let (_dir, root, base) = example();
        let file = base.join("dir/sub/file");

        assert_eq!(
            io::read_to_string(root.open_file(&file).unwrap()).unwrap(),
            "inside"
        );
        let stat = root.stat(&file).unwrap();
        let expected = fs::metadata(&file).unwrap();
        assert!(stat.is_file() && !stat.is_dir() && !stat.is_symlink());
        assert_eq!(
            (stat.dev(), stat.ino(), stat.nlink(), stat.mode()),
            (
                expected.dev(),
                expected.ino(),
                expected.nlink(),
                expected.mode()
            )
        );
        assert_eq!(
            (stat.uid(), stat.mtime()),
            (expected.uid(), expected.mtime())
        );
        assert_eq!(root.device().unwrap(), fs::metadata(&base).unwrap().dev());
        for directory in ["", "dir", "dir/sub"] {
            let path = base.join(directory);
            let inode = fs::metadata(&path).unwrap().ino();
            let opened = [
                Stat::of(&root.open_directory(&path).unwrap()).unwrap(),
                Stat::of(&root.open_listing(&path).unwrap()).unwrap(),
                root.stat(&path).unwrap(),
            ];
            assert!(opened
                .iter()
                .all(|stat| stat.is_dir() && stat.ino() == inode));
        }
        let error = root.open_file(&base.join("dir/none/file")).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn nothing_is_reachable_through_a_symlink() {
        let (dir, root, base) = example();
        symlink(dir.path().join("outside"), base.join("away")).unwrap();
        // Not even if it leads back into the root.
        symlink("dir", base.join("inner")).unwrap();
        symlink("dir/sub/file", base.join("alias")).unwrap();

        for link in ["away", "inner"] {
            let file = base.join(link).join("sub/file");
            for error in [
                root.open_file(&file).unwrap_err(),
                root.open_parent(&file).unwrap_err(),
                root.stat(&file).map(|_| ()).unwrap_err(),
                root.read_link(&file).unwrap_err(),
                root.open_directory(&base.join(link).join("sub"))
                    .unwrap_err(),
                root.children(&base.join(link).join("sub"))
                    .map(|_| ())
                    .unwrap_err(),
            ] {
                assert!(error.to_string().contains("is a symlink"), "{}", error);
            }
            assert!(root.open_directory(&base.join(link)).is_err());
            assert!(root.children(&base.join(link)).is_err());
        }
        assert!(root.open_file(&base.join("alias")).is_err());

        // The links themselves can be inspected.
        let link = base.join("alias");
        assert!(root.stat(&link).unwrap().is_symlink());
        assert_eq!(root.read_link(&link).unwrap(), Path::new("dir/sub/file"));
    }

    #[test]
    fn the_root_is_retained_and_may_be_a_symlink_itself() {
        let (dir, _, base) = example();
        let link = dir.path().join("link");
        symlink(&base, &link).unwrap();
        let root = SyncRoot::open(&link).unwrap();
        root.verify_in_place().unwrap();
        fs::remove_file(&link).unwrap();
        symlink(dir.path().join("outside"), &link).unwrap();

        let file = root.open_file(&link.join("dir/sub/file")).unwrap();
        assert_eq!(io::read_to_string(file).unwrap(), "inside");
        assert!(root.open_file(&link.join("sub/file")).is_err());
        assert!(root.stat(&link.join("dir")).unwrap().is_dir());
        assert!(root.stat(&link.join("sub")).is_err());
        assert_eq!(
            root.stat(&link).unwrap().ino(),
            fs::metadata(&base).unwrap().ino()
        );
        assert!(root.verify_in_place().is_err());
        assert!(root.relative_path_exists(Path::new("dir/sub")).unwrap());
        assert!(!root.relative_path_exists(Path::new("sub")).unwrap());
    }

    #[test]
    fn paths_that_are_not_below_the_root_are_refused() {
        let (dir, root, base) = example();
        for path in [
            dir.path().join("outside/sub/file"),
            base.join("../outside/sub/file"),
            base.join("dir/../../outside/sub/file"),
            PathBuf::from("dir/sub/file"),
            base.clone(),
        ] {
            let error = root.open_file(&path).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{:?}", path);
        }
    }

    #[test]
    fn only_regular_files_are_opened() {
        let (_dir, root, base) = example();
        let fifo = CString::new(base.join("fifo").as_os_str().as_bytes()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
        // Opening a named pipe would normally wait for a writer.
        for path in ["fifo", "dir"] {
            let error = root.open_file(&base.join(path)).unwrap_err();
            assert!(
                error.to_string().contains("not a regular file"),
                "{}",
                error
            );
        }
    }

    #[test]
    fn unlistable_directories_can_be_passed_through() {
        let (_dir, root, base) = example();
        let set_mode =
            |mode| fs::set_permissions(base.join("dir"), fs::Permissions::from_mode(mode)).unwrap();
        set_mode(0o300);
        let opened = root.open_file(&base.join("dir/sub/file"));
        set_mode(0o700);
        opened.unwrap();
    }

    #[test]
    fn children_are_not_followed() {
        let (dir, root, base) = example();
        symlink(dir.path(), base.join("dir/link")).unwrap();
        fs::write(base.join("dir/file"), b"").unwrap();

        let mut children = root
            .children(&base.join("dir"))
            .unwrap()
            .into_iter()
            .map(|child| (child.path, child.is_dir))
            .collect::<Vec<_>>();
        children.sort();

        let expected = [("dir/file", false), ("dir/link", false), ("dir/sub", true)];
        let expected = expected.map(|(path, is_dir)| (base.join(path), is_dir));
        assert_eq!(children, expected);
    }

    #[test]
    fn long_symlink_targets_are_complete() {
        let (_dir, root, base) = example();
        for length in [1, 255, 256, 257, 1000] {
            let link = base.join(format!("link-{}", length));
            let target = PathBuf::from("x".repeat(length));
            symlink(&target, &link).unwrap();
            assert_eq!(root.read_link(&link).unwrap(), target);
        }
    }

    #[test]
    fn listing_errors_are_not_mistaken_for_the_end() {
        let null = std::ptr::null_mut::<libc::dirent>();
        let failing = checked_readdir(|| {
            unsafe { *errno_location() = libc::EIO };
            null
        });
        assert_eq!(failing.unwrap_err().raw_os_error(), Some(libc::EIO));
        // An older error is not a failure of this call.
        unsafe { *errno_location() = libc::EIO };
        assert!(checked_readdir(|| null).unwrap().is_none());
    }
}
