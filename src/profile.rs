use std::fs::File;
use std::io::{self, prelude::*, BufReader};
use std::path::{Component, Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use shellexpand;

use crate::scan::location::{Location, Locations};
use crate::sync::StagingReserve;
use crate::utils;

pub type Ignore = Vec<String>;
pub type Prune = Vec<String>;

#[derive(Debug)]
pub struct Profile {
    pub local: String,
    pub remote: String,
    pub locations: Locations,
    pub ignore: Ignore,
    pub prune: Prune,
    /// Paths that must exist inside both sync roots before they are scanned.
    pub mountpoints: Vec<PathBuf>,
    pub staging_reserve: Option<StagingReserve>,
}

impl Profile {
    pub fn scan_ignore(&self) -> Ignore {
        let mut ignore = self.ignore.clone();
        ignore.extend(self.prune.iter().cloned());
        ignore
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProfileSource {
    Named(String),
    File(PathBuf),
}

#[derive(Debug)]
pub struct ProfileConfig {
    pub display_name: String,
    pub identity: String,
    pub profile: Profile,
    pub local_state: PathBuf,
    pub remote_state_dir: PathBuf,
    pub server_log: PathBuf,
}

fn config_dir() -> Result<PathBuf, io::Error> {
    let expanded = shellexpand::full("~/.config/duet/").map_err(|e| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("unable to expand ~/.config/duet/: {}", e),
        )
    })?;
    Ok(PathBuf::from(expanded.into_owned()))
}

pub fn location(name: &str) -> Result<PathBuf, io::Error> {
    validate_profile_name(name)?;
    let mut base = config_dir()?;
    base.push(name.to_owned() + ".prf");
    Ok(base)
}

fn validate_profile_name(name: &str) -> Result<(), io::Error> {
    if name.contains('\\') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid profile name: {}", name),
        ));
    }

    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) if name != "." && name != ".." => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid profile name: {}", name),
        )),
    }
}

pub fn local_state(name: &str) -> Result<PathBuf, io::Error> {
    let mut profile_location = location(name)?;
    profile_location.set_extension("snp");
    Ok(profile_location)
}

pub fn remote_state_dir() -> Result<PathBuf, io::Error> {
    let mut base = config_dir()?;
    base.push("remotes");
    Ok(base)
}

pub fn client_id() -> Result<String, io::Error> {
    client_id_in(&config_dir()?)
}

fn client_id_in(dir: &Path) -> Result<String, io::Error> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join("client-id");
    match read_client_id(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            create_client_id(dir, &path, flock_exclusive, |from, to| {
                std::fs::hard_link(from, to)
            })
        }
        result => result,
    }
}

fn read_client_id(path: &Path) -> Result<String, io::Error> {
    let existing = std::fs::read_to_string(path)?;
    let existing = existing.trim();
    validate_remote_state_id(existing)?;
    Ok(existing.to_string())
}

/// Publish a complete client id without ever exposing a partially written file.
/// When several processes race, all of them return the id that was published.
///
/// Every writer checks for an existing id and publishes its own under one lock,
/// because the rename needed without hard links would replace a concurrent id.
fn create_client_id(
    dir: &Path,
    path: &Path,
    flock: impl Fn(&File) -> io::Result<()>,
    link: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> Result<String, io::Error> {
    let lock = lock_client_id(dir, flock)?;
    match read_client_id(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        result => return result,
    }
    let id = generate_client_id()?;
    // Name the temporary after independent random bytes, so racing threads and
    // processes never share it.
    let temp_path = dir.join(format!(".client-id-{}.tmp", generate_client_id()?));
    let published = write_new_file(&temp_path, &format!("{id}\n")).and_then(|()| {
        match link(&temp_path, path) {
            Err(e)
                if lock.is_some()
                    && (utils::is_unsupported(&e)
                        || e.kind() == io::ErrorKind::PermissionDenied) =>
            {
                // Some filesystems have no hard links.
                std::fs::rename(&temp_path, path)
            }
            result => result,
        }
    });
    let _ = std::fs::remove_file(&temp_path);
    match published {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    read_client_id(path)
}

/// Take the lock that serializes client id creation until the file is closed.
/// Returns `None` where the filesystem has no `flock`; publishing is then limited
/// to hard links, which never replace an existing id. Any other failure, such as
/// running out of locks, is an error: other writers may well hold the lock.
///
/// The lock file is left behind: deleting it would let a waiting process and a new
/// one hold locks on different files.
fn lock_client_id(dir: &Path, flock: impl Fn(&File) -> io::Result<()>) -> io::Result<Option<File>> {
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .open(dir.join(".client-id.lock"))?;
    loop {
        match flock(&lock) {
            Ok(()) => return Ok(Some(lock)),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if utils::is_unsupported(&e) => return Ok(None),
            Err(e) => return Err(e),
        }
    }
}

fn flock_exclusive(file: &File) -> io::Result<()> {
    utils::flock(file, libc::LOCK_EX)
}

fn write_new_file(path: &Path, contents: &str) -> Result<(), io::Error> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(contents.as_bytes())?;
    file.sync_all()
}

fn generate_client_id() -> Result<String, io::Error> {
    let mut bytes = [0u8; 16];
    match File::open("/dev/urandom").and_then(|mut f| f.read_exact(&mut bytes)) {
        Ok(()) => {}
        Err(_) => {
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            bytes[..8].copy_from_slice(&(nanos as u64).to_le_bytes());
            bytes[8..12].copy_from_slice(&std::process::id().to_le_bytes());
        }
    }
    Ok(utils::hex(&bytes))
}

pub fn remote_state_in(dir: &Path, id: &str) -> PathBuf {
    dir.join(id)
}

pub fn validate_remote_state_id(id: &str) -> Result<(), io::Error> {
    if id.is_empty()
        || id == "."
        || id == ".."
        || id.contains('/')
        || id.contains('\\')
        || !id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.')
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid remote state id: {}", id),
        ));
    }
    Ok(())
}

pub fn load(source: &ProfileSource) -> Result<ProfileConfig, io::Error> {
    match source {
        ProfileSource::Named(name) => Ok(ProfileConfig {
            display_name: name.clone(),
            identity: name.clone(),
            profile: parse(name)?,
            local_state: local_state(name)?,
            remote_state_dir: remote_state_dir()?,
            server_log: default_server_log()?,
        }),
        ProfileSource::File(path) => {
            let path = std::fs::canonicalize(path)?;
            let display_name = path.display().to_string();
            let mut local_state = path.clone();
            local_state.set_extension("snp");
            let mut remote_state_dir = path.clone();
            remote_state_dir.set_extension("remotes");
            let mut server_log = path.clone();
            server_log.set_extension("remote.log");

            Ok(ProfileConfig {
                display_name,
                identity: path.display().to_string(),
                profile: parse_file(&path)?,
                local_state,
                remote_state_dir,
                server_log,
            })
        }
    }
}

fn default_server_log() -> Result<PathBuf, io::Error> {
    let mut base = config_dir()?;
    base.push("remote.log");
    Ok(base)
}

pub fn parse(name: &str) -> Result<Profile, io::Error> {
    let profile_location = location(name)?;
    log::debug!("Loading {:?}", profile_location);

    parse_file(&profile_location)
}

pub fn parse_file(profile_location: &Path) -> Result<Profile, io::Error> {
    log::debug!("Loading {:?}", profile_location);

    let f = File::open(profile_location)?;
    let reader = BufReader::new(f);

    let mut p = Profile {
        local: String::new(),
        remote: String::new(),
        locations: vec![Location::Exclude(PathBuf::from("."))], // implicitly exclude .
        ignore: Vec::new(),
        prune: Vec::new(),
        mountpoints: Vec::new(),
        staging_reserve: None,
    };

    let mut locations = 0;
    let mut section = ProfileSection::Locations;
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // `#` may start a glob (e.g. `#*#`), so glob sections have no comments.
        let in_globs = matches!(section, ProfileSection::Ignore | ProfileSection::Prune);
        if trimmed.starts_with('#') && !in_globs {
            continue;
        }

        if locations == 0 {
            p.local = line.to_string();
            locations += 1;
            continue;
        } else if locations == 1 {
            p.remote = line;
            locations += 1;
            continue;
        }

        if trimmed == "[ignore]" {
            section = ProfileSection::Ignore;
            continue;
        }
        if trimmed == "[prune]" {
            section = ProfileSection::Prune;
            continue;
        }
        if trimmed == "[mountpoint]" {
            section = ProfileSection::Mountpoint;
            continue;
        }
        if trimmed == "[staging]" {
            section = ProfileSection::Staging;
            continue;
        }

        match section {
            ProfileSection::Locations => {
                if let Some(path) = trimmed.strip_prefix('+') {
                    p.locations
                        .push(Location::Include(relative_path(path, "location rule")?));
                } else if let Some(path) = trimmed.strip_prefix('-') {
                    p.locations
                        .push(Location::Exclude(relative_path(path, "location rule")?));
                } else {
                    return parse_error(&line);
                }
            }
            ProfileSection::Ignore => p.ignore.push(line),
            ProfileSection::Prune => p.prune.push(line),
            ProfileSection::Mountpoint => p.mountpoints.push(relative_path(trimmed, "mountpoint")?),
            ProfileSection::Staging => {
                let Some((key, value)) = trimmed.split_once('=') else {
                    return parse_error(&line);
                };
                if key.trim() != "reserve" || value.trim().is_empty() {
                    return parse_error(&line);
                }
                if p.staging_reserve.is_some() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "duplicate staging reserve setting",
                    ));
                }
                p.staging_reserve = Some(value.trim().parse().map_err(|error: String| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("invalid staging reserve: {error}"),
                    )
                })?);
            }
        }
    }

    Ok(p)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProfileSection {
    Locations,
    Ignore,
    Prune,
    Mountpoint,
    Staging,
}

fn relative_path(path: &str, kind: &str) -> Result<PathBuf, io::Error> {
    let path = PathBuf::from(path.trim());
    crate::sync::validate_scan_path(&path).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {kind}: {error}"),
        )
    })?;
    Ok(path)
}

fn parse_error(line: &str) -> Result<Profile, io::Error> {
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("can't parse line: {}", line),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn rejects_profile_names_with_path_components() {
        assert!(location("work").is_ok());
        assert!(location("../work").is_err());
        assert!(location("/tmp/work").is_err());
        assert!(location("work/other").is_err());
        assert!(location("work\\other").is_err());
        assert!(location(".").is_err());
        assert!(location("..").is_err());
    }

    #[test]
    fn parses_include_exclude_markers_after_leading_whitespace() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "/local").unwrap();
        writeln!(file, "remote /remote").unwrap();
        writeln!(file, "  +src").unwrap();
        writeln!(file, "  -target").unwrap();
        writeln!(file, "  [ignore]").unwrap();
        writeln!(file, "*.tmp").unwrap();
        writeln!(file, "  [prune]").unwrap();
        writeln!(file, "__pycache__").unwrap();

        let profile = parse_file(file.path()).unwrap();

        assert!(matches!(
            &profile.locations[1],
            Location::Include(path) if path == &PathBuf::from("src")
        ));
        assert!(matches!(
            &profile.locations[2],
            Location::Exclude(path) if path == &PathBuf::from("target")
        ));
        assert_eq!(profile.ignore, vec!["*.tmp".to_string()]);
        assert_eq!(profile.prune, vec!["__pycache__".to_string()]);
        assert_eq!(
            profile.scan_ignore(),
            vec!["*.tmp".to_string(), "__pycache__".to_string()]
        );
        assert_eq!(profile.staging_reserve, None);
    }

    #[test]
    fn parses_staging_reserve_and_can_switch_to_later_sections() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "/local").unwrap();
        writeln!(file, "remote /remote").unwrap();
        writeln!(file, "+.").unwrap();
        writeln!(file, "[staging]").unwrap();
        writeln!(file, "reserve = 12.5%").unwrap();
        writeln!(file, "[ignore]").unwrap();
        writeln!(file, "*.tmp").unwrap();

        let profile = parse_file(file.path()).unwrap();

        assert_eq!(
            profile.staging_reserve,
            Some(StagingReserve::BasisPoints(1250))
        );
        assert_eq!(profile.ignore, vec!["*.tmp".to_string()]);
    }

    #[test]
    fn rejects_invalid_duplicate_or_unknown_staging_settings() {
        for settings in [
            "reserve = invalid",
            "limit = 1GiB",
            "reserve = 1GiB\nreserve = 2GiB",
            "reserve",
        ] {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            writeln!(file, "/local").unwrap();
            writeln!(file, "remote /remote").unwrap();
            writeln!(file, "+.").unwrap();
            writeln!(file, "[staging]").unwrap();
            writeln!(file, "{settings}").unwrap();

            assert!(parse_file(file.path()).is_err(), "accepted {:?}", settings);
        }
    }

    #[test]
    fn mountpoints_are_relative_paths_inside_the_root() {
        let profile = parse_contents(
            "/local\nremote /remote\n+.\n[mountpoint]\n# comment\n data/.mounted\nother\n",
        )
        .unwrap();
        assert_eq!(
            profile.mountpoints,
            [PathBuf::from("data/.mounted"), PathBuf::from("other")]
        );

        for path in ["/absolute", "../outside"] {
            let contents = format!("/local\nremote /remote\n[mountpoint]\n{path}\n");
            let error = parse_contents(&contents).unwrap_err().to_string();
            assert!(error.contains("invalid mountpoint"), "{}", error);
        }
    }

    #[test]
    fn staging_section_can_follow_ignore_or_prune() {
        for section in ["ignore", "prune"] {
            let mut file = tempfile::NamedTempFile::new().unwrap();
            writeln!(file, "/local").unwrap();
            writeln!(file, "remote /remote").unwrap();
            writeln!(file, "+.").unwrap();
            writeln!(file, "[{section}]").unwrap();
            writeln!(file, "*.tmp").unwrap();
            writeln!(file, "[staging]").unwrap();
            writeln!(file, "reserve = 2GiB").unwrap();

            let profile = parse_file(file.path()).unwrap();
            let patterns = if section == "ignore" {
                &profile.ignore
            } else {
                &profile.prune
            };
            assert_eq!(patterns, &["*.tmp".to_string()]);
            assert_eq!(
                profile.staging_reserve,
                Some(StagingReserve::Bytes(2 * 1024 * 1024 * 1024))
            );
        }
    }

    #[test]
    fn keeps_implicit_root_exclude_before_source_rules() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "/local").unwrap();
        writeln!(file, "remote /remote").unwrap();
        writeln!(file, "+.").unwrap();

        let profile = parse_file(file.path()).unwrap();

        assert_eq!(profile.locations.len(), 2);
        assert!(profile.locations[0].is_exclude());
        assert_eq!(profile.locations[0].path(), &PathBuf::from("."));
        assert!(profile.locations[1].is_include());
    }

    fn parse_contents(contents: &str) -> Result<Profile, io::Error> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(contents.as_bytes()).unwrap();
        parse_file(file.path())
    }

    #[test]
    fn hash_prefixed_globs_are_kept_verbatim_in_glob_sections() {
        let profile = parse_contents(
            "# comment\n/local\n# comment\nremote /remote\n+src\n# comment\n\
             [ignore]\n#*#\n\n.#*\ntrailing \n[prune]\n#cache#\n\
             [staging]\n# comment\nreserve = 1GiB\n",
        )
        .unwrap();

        assert_eq!(profile.local, "/local");
        assert_eq!(profile.remote, "remote /remote");
        assert_eq!(profile.locations.len(), 2);
        assert_eq!(profile.ignore, ["#*#", ".#*", "trailing "]);
        assert_eq!(profile.prune, ["#cache#"]);
        assert!(profile.staging_reserve.is_some());
    }

    #[test]
    fn rejects_location_rules_outside_the_sync_root() {
        for rule in ["+/etc", "-/etc", "+../other", "-src/../../other", "+ .."] {
            let error =
                parse_contents(&format!("/local\nremote /remote\n{rule}\n")).expect_err(rule);
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{rule}");
            assert!(error.to_string().contains("invalid location rule"));
        }
        for rule in ["+", "+.", "+./src", "-src/..hidden"] {
            parse_contents(&format!("/local\nremote /remote\n{rule}\n")).expect(rule);
        }
    }

    type Link = fn(&Path, &Path) -> io::Result<()>;
    const HARD_LINK: Link = |from, to| std::fs::hard_link(from, to);
    const UNSUPPORTED: Link = |_, _| Err(io::ErrorKind::Unsupported.into());
    const DENIED: Link = |_, _| Err(io::ErrorKind::PermissionDenied.into());

    #[test]
    fn concurrent_client_id_creation_agrees_on_one_complete_id() {
        for links in [
            [HARD_LINK, HARD_LINK],
            [UNSUPPORTED, UNSUPPORTED],
            [DENIED, DENIED],
            // Writers that can and cannot create hard links must also agree.
            [HARD_LINK, DENIED],
        ] {
            for _ in 0..20 {
                let dir = tempfile::tempdir().unwrap();
                let path = dir.path().join("client-id");
                let barrier = std::sync::Barrier::new(16);
                let ids = std::thread::scope(|scope| {
                    let workers = (0..16)
                        .map(|worker| {
                            let (dir, path, barrier) = (dir.path(), &path, &barrier);
                            scope.spawn(move || {
                                barrier.wait();
                                // Every worker already saw that there is no id yet.
                                create_client_id(dir, path, flock_exclusive, links[worker % 2])
                                    .unwrap()
                            })
                        })
                        .collect::<Vec<_>>();
                    workers
                        .into_iter()
                        .map(|worker| worker.join().unwrap())
                        .collect::<Vec<_>>()
                });

                assert!(ids.iter().all(|id| id == &ids[0]), "{:?}", ids);
                assert_eq!(client_id_in(dir.path()).unwrap(), ids[0]);
                // Only the id and the lock remain.
                assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
            }
        }
    }

    #[test]
    fn client_id_is_never_renamed_into_place_without_the_lock() {
        let create = |code, link: Link| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("client-id");
            let flock = |_: &File| Err(io::Error::from_raw_os_error(code));
            let result = create_client_id(dir.path(), &path, flock, link);
            assert_eq!(path.exists(), result.is_ok());
            // The temporary never outlives the attempt; the lock file does.
            let files = std::fs::read_dir(dir.path()).unwrap().count();
            assert_eq!(files, 1 + result.is_ok() as usize);
            result
        };

        // Locks exist here but are exhausted, so another writer may hold this one.
        for link in [HARD_LINK, DENIED] {
            let error = create(libc::ENOLCK, link).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(libc::ENOLCK));
        }
        for code in [libc::EOPNOTSUPP, libc::ENOTSUP, libc::ENOSYS] {
            create(code, HARD_LINK).unwrap();
            let error = create(code, DENIED).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
            let error = create(code, UNSUPPORTED).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::Unsupported);
        }
    }

    #[test]
    fn client_id_is_created_once_and_then_reused() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("missing/config");
        let id = client_id_in(&config).unwrap();
        assert_eq!(client_id_in(&config).unwrap(), id);
    }

    #[test]
    fn formats_client_ids_as_safe_remote_state_ids() {
        let id = utils::hex(&[0, 1, 2, 10, 15, 16, 254, 255]);

        assert_eq!(id, "0001020a0f10feff");
        validate_remote_state_id(&id).unwrap();
    }
}
