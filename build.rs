use std::{env, fs, path::Path, process::Command};

fn main() {
    // Dirty-version detection depends on the crate's own sources, not only VCS
    // metadata. Watching the whole checkout would also track build output.
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=Cargo.toml");
    // `built` records dependency versions from the lock file.
    println!("cargo:rerun-if-changed=Cargo.lock");
    for path in [
        ".git/HEAD",
        ".git/refs/heads",
        ".git/refs/tags",
        ".git/packed-refs",
        ".jj/repo",
        ".jj/working_copy/checkout",
        ".jj/working_copy/tree_state",
    ] {
        rerun_if_changed(Path::new(path));
    }
    emit_vcs_rerun_paths();
    println!(
        "cargo:rustc-env=DUET_VERSION_SUFFIX={}",
        version_suffix().unwrap_or_default()
    );

    built::write_built_file().expect("Failed to acquire build-time information");
}

fn version_suffix() -> Option<String> {
    let version = env::var("CARGO_PKG_VERSION").ok()?;
    // Prefer plain Git checkouts; fall back to jj checkouts when Git metadata is
    // not directly available.
    match git_version_suffix(&version) {
        Ok(suffix) => suffix,
        Err(()) => jj_version_suffix(&version),
    }
}

fn git_version_suffix(version: &str) -> Result<Option<String>, ()> {
    let tag = format!("v{}", version);
    let count = command_output("git", &["rev-list", "--count", &format!("{}..HEAD", tag)])?
        .parse::<u32>()
        .map_err(|_| ())?;
    let dirty =
        !command_output("git", &["status", "--porcelain", "--untracked-files=all"])?.is_empty();

    if count == 0 && !dirty {
        return Ok(None);
    }

    let commit = command_output("git", &["rev-parse", "--short=12", "HEAD"])?;
    let suffix = if dirty {
        format!("+{}.{}.dirty", count, commit)
    } else {
        format!("+{}.{}", count, commit)
    };
    Ok(Some(suffix))
}

fn jj_version_suffix(version: &str) -> Option<String> {
    let tag = format!("v{}", version);
    let revset = format!("({}..@-) | (@ & ~empty())", tag);
    let commits = command_output(
        "jj",
        &[
            "log",
            "--no-graph",
            "-r",
            &revset,
            "-T",
            "commit_id.short(12) ++ \"\\n\"",
        ],
    )
    .ok()?;
    let count = commits.lines().count();

    if count == 0 {
        return None;
    }

    let commit = commits.lines().next()?;
    Some(format!("+{}.{}", count, commit))
}

/// Watch a path only if it exists: Cargo treats a missing one as always changed,
/// which would rebuild the crate every time.
fn rerun_if_changed(path: &Path) {
    if path.exists() {
        println!("cargo:rerun-if-changed={}", path.display());
    }
}

fn emit_vcs_rerun_paths() {
    if let Ok(git_dir) = command_output("git", &["rev-parse", "--absolute-git-dir"]) {
        for path in ["HEAD", "refs/heads", "refs/tags", "packed-refs"] {
            rerun_if_changed(&Path::new(&git_dir).join(path));
        }
    }

    if let Ok(repo) = fs::read_to_string(".jj/repo") {
        let path = Path::new(".jj").join(repo.trim());
        if let Ok(path) = fs::canonicalize(path) {
            rerun_if_changed(&path);
        }
    }
}

fn command_output(command: &str, args: &[&str]) -> Result<String, ()> {
    let output = Command::new(command).args(args).output().map_err(|_| ())?;
    if !output.status.success() {
        return Err(());
    }

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}
