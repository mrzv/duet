use color_eyre::eyre::Result;
use colored::*;
use std::collections::HashSet;
use std::path::Path;

use crate::actions::{self, num_identical, num_unresolved_conflicts, Action, Actions};
use crate::scan::{Change, DirEntryWithMeta};

enum Resolution {
    Local,
    Remote,
}

/// The entry a side has now, given how it changed.
fn current_entry(change: &Change) -> Option<&DirEntryWithMeta> {
    match change {
        Change::Added(entry) | Change::Modified(_, entry) => Some(entry),
        Change::Removed(_) => None,
    }
}

/// The change that makes the side holding `old` match the side holding `new`.
fn change_between(
    old: Option<&DirEntryWithMeta>,
    new: Option<&DirEntryWithMeta>,
) -> Option<Change> {
    match (old, new) {
        (Some(old), Some(new)) => Some(Change::Modified(old.clone(), new.clone())),
        (Some(old), None) => Some(Change::Removed(old.clone())),
        (None, Some(new)) => Some(Change::Added(new.clone())),
        (None, None) => None,
    }
}

fn resolve_action(action: &Action, resolution: Resolution) -> Action {
    let (lc, rc) = match action {
        Action::Conflict(lc, rc)
        | Action::ResolvedLocal((lc, rc), _)
        | Action::ResolvedRemote((lc, rc), _) => (lc, rc),
        Action::Local(_) | Action::Remote(_) | Action::Identical(_, _) => return action.clone(),
    };
    let (local, remote) = (current_entry(lc), current_entry(rc));
    let conflict = (lc.clone(), rc.clone());
    let resolved = match resolution {
        Resolution::Local => {
            change_between(local, remote).map(|change| Action::ResolvedLocal(conflict, change))
        }
        Resolution::Remote => {
            change_between(remote, local).map(|change| Action::ResolvedRemote(conflict, change))
        }
    };
    // Without an entry on either side, there is nothing left to do.
    resolved.unwrap_or_else(|| Action::Identical(lc.clone(), rc.clone()))
}

/// Resolving a conflict in favor of an entry keeps or restores it on both sides, so
/// the directories above it have to exist there too. Restore those that one side
/// removed or replaced, instead of doing the same on the other side. Returns whether
/// this discards a file or symlink that replaced a directory.
pub fn keep_directories_of_resolved_entries(actions: &mut Actions) -> bool {
    // The opposite of a change that leaves no directory where there is one now.
    let restoration = |change: &Change| match change {
        Change::Removed(old) if old.is_dir() => Some(Change::Added(old.clone())),
        Change::Modified(old, new) if old.is_dir() && !new.is_dir() => {
            Some(Change::Modified(new.clone(), old.clone()))
        }
        _ => None,
    };
    let mut discards = false;
    let unresolved: HashSet<&Path> = actions
        .iter()
        .filter(|action| action.is_unresolved_conflict())
        .map(|action| action.path().as_path())
        .collect();
    let mut needed = HashSet::new();
    for action in actions.iter() {
        if let Action::ResolvedLocal(_, change) | Action::ResolvedRemote(_, change) = action {
            let above = change.path().ancestors().skip(1);
            // Entries below an unresolved conflict are not synchronized.
            if current_entry(change).is_some() && !above.clone().any(|p| unresolved.contains(p)) {
                needed.extend(above.map(Path::to_path_buf));
            }
        }
    }
    for action in actions {
        if !needed.contains(action.path()) {
            continue;
        }
        let restored =
            match &*action {
                Action::Local(change) => restoration(change).map(Action::Remote),
                Action::Remote(change) => restoration(change).map(Action::Local),
                Action::ResolvedLocal(conflict, change) => restoration(change)
                    .map(|change| Action::ResolvedRemote(conflict.clone(), change)),
                Action::ResolvedRemote(conflict, change) => restoration(change)
                    .map(|change| Action::ResolvedLocal(conflict.clone(), change)),
                Action::Conflict(_, _) | Action::Identical(_, _) => None,
            };
        let Some(restored) = restored else {
            continue;
        };
        let replacement = match &restored {
            Action::Local(Change::Modified(old, _))
            | Action::Remote(Change::Modified(old, _))
            | Action::ResolvedLocal(_, Change::Modified(old, _))
            | Action::ResolvedRemote(_, Change::Modified(old, _)) => Some(old),
            _ => None,
        };
        println!(
            "Keeping directory {}{} because of a resolved conflict in it",
            actions::show_path(action.path()),
            match replacement {
                Some(entry) if entry.is_symlink() => " and discarding the symlink that replaced it",
                Some(_) => " and discarding the file that replaced it",
                None => "",
            }
        );
        discards |= replacement.is_some();
        *action = restored;
    }
    discards
}

pub fn show_actions(actions: &Actions, verbose: bool, depth: Option<usize>, base: &Path) {
    let num_identical = num_identical(actions.iter());
    match depth {
        None => {
            for action in actions {
                if verbose || !action.is_identical() {
                    println!("{}", action);
                }
            }
        }
        Some(max_depth) => {
            for line in actions::format_action_lines(actions, verbose, Some(max_depth), base) {
                println!("{}", line);
            }
        }
    }
    if !verbose && num_identical > 0 {
        println!(
            "Skipped {} identical changes (use --verbose to show all)",
            num_identical
        );
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum AllResolution {
    Proceed,
    Abort,
    Force,
    Interrupted,
}

#[derive(Debug, PartialEq, Eq)]
enum ConflictPromptChoice {
    Local,
    Remote,
    Keep,
    Abort,
    Interrupted,
}

fn conflict_prompt_choice(key: console::Key) -> Option<ConflictPromptChoice> {
    use console::Key;

    match key {
        Key::ArrowLeft | Key::Char('l') => Some(ConflictPromptChoice::Local),
        Key::ArrowRight | Key::Char('r') => Some(ConflictPromptChoice::Remote),
        Key::Char('c') => Some(ConflictPromptChoice::Keep),
        Key::Escape | Key::Char('a') | Key::Char('n') => Some(ConflictPromptChoice::Abort),
        Key::CtrlC => Some(ConflictPromptChoice::Interrupted),
        _ => None,
    }
}

fn confirmation_prompt_resolution(key: console::Key) -> Option<AllResolution> {
    use console::Key;

    match key {
        Key::Char('y') | Key::Char('Y') => Some(AllResolution::Proceed),
        Key::Escape | Key::Char('n') | Key::Char('N') => Some(AllResolution::Abort),
        Key::CtrlC => Some(AllResolution::Interrupted),
        _ => None,
    }
}

pub fn resolve_sequential(actions: &mut Actions, _verbose: bool) -> Result<AllResolution> {
    use console::Term;
    let term = Term::stdout();
    if num_unresolved_conflicts(actions.iter()) > 0 {
        term.write_line("Resolve conflicts:")?;

        for a in actions.iter_mut() {
            if let Action::Conflict(_, _) = &a {
                term.write_line(format!("{}", a).as_str())?;
                term.write_line(actions::details(a).as_str())?;

                loop {
                    term.write_line("left/l = update local, right/r = update remote, c = keep conflict, n/a = abort")?;
                    match conflict_prompt_choice(term.read_key()?) {
                        Some(ConflictPromptChoice::Local) => {
                            *a = resolve_action(&a, Resolution::Local);
                        }
                        Some(ConflictPromptChoice::Remote) => {
                            *a = resolve_action(&a, Resolution::Remote);
                        }
                        Some(ConflictPromptChoice::Keep) => {
                            // keep as is
                        }
                        Some(ConflictPromptChoice::Abort) => {
                            term.clear_last_lines(1)?;
                            return Ok(AllResolution::Abort);
                        }
                        Some(ConflictPromptChoice::Interrupted) => {
                            return Ok(AllResolution::Interrupted);
                        }
                        None => {
                            term.clear_last_lines(1)?;
                            continue;
                        }
                    }
                    term.clear_last_lines(3)?;
                    term.write_line(format!("{}", a).as_str())?;
                    break;
                }
            }
        }
        keep_directories_of_resolved_entries(actions);
    }
    confirm(&term)
}

/// Ask whether to apply the plan.
pub fn confirm(term: &console::Term) -> Result<AllResolution> {
    term.write_str("Do you want to continue? [y/n] ")?;
    term.flush()?;
    loop {
        if let Some(resolution) = confirmation_prompt_resolution(term.read_key()?) {
            if resolution == AllResolution::Interrupted {
                return Ok(resolution);
            }
            term.write_line("")?;
            return Ok(resolution);
        }
    }
}

fn sort_interactive_actions(actions: &mut [&mut Action], selected: usize, by_size: bool) -> usize {
    let selected_action: *const Action = &*actions[selected];
    actions.sort_unstable_by(|a, b| {
        let size_order = if by_size {
            b.listing_size_bytes().cmp(&a.listing_size_bytes())
        } else {
            std::cmp::Ordering::Equal
        };
        size_order.then_with(|| a.path().cmp(b.path()))
    });
    actions
        .iter()
        .position(|action| std::ptr::eq(&**action, selected_action))
        .expect("selected action remains in the interactive view")
}

pub fn resolve_interactive(actions: &mut Actions, verbose: bool) -> Result<AllResolution> {
    use console::Term;
    use std::ops::Rem;
    let term = Term::stderr();
    let _cursor_restore = CursorRestore(&term);

    assert!(!actions.is_empty());

    let mut actions: Vec<&mut Action> = actions
        .iter_mut()
        .filter(|a| verbose || !a.is_identical())
        .collect();
    actions.sort_unstable_by(|a, b| a.path().cmp(b.path()));
    let mut by_size = false;

    let mut sel = 0;
    let mut height = 0;
    let mut num_conflicts = num_unresolved_conflicts(actions.iter().map(|a| &**a));

    let resolution = loop {
        let (terminal_height, width) = term.size();
        let help = format!(
            "{}, s = sort ({}), Shift+Up/Shift+Down = page, n/a = abort, f = force{} [{}]",
            if num_conflicts == 0 {
                "y/g = proceed".bright_green()
            } else {
                "Tab/S-Tab = next/previous conflict".bright_yellow()
            },
            if by_size {
                "size, largest first"
            } else {
                "name"
            },
            if actions[sel].is_conflict() {
                ", left/l = update local, right/r = update remote, c = keep conflict"
            } else {
                ""
            },
            num_conflicts
        );
        let help_rows = console::measure_text_width(&help)
            .max(1)
            .div_ceil(usize::from(width).max(1));
        let capacity = usize::from(terminal_height)
            .saturating_sub(help_rows + 2)
            .max(1);
        let page = sel / capacity;
        term.write_line(&help)?;
        term.write_line(actions::details(&actions[sel]).as_str())?;
        height += help_rows + 1;

        for (idx, action) in actions
            .iter()
            .enumerate()
            .skip(page * capacity)
            .take(capacity)
        {
            term.write_line(
                format!("{} {}", (if sel == idx { ">" } else { " " }).cyan(), action).as_str(),
            )?;
            height += 1;
        }

        term.hide_cursor()?;
        term.flush()?;

        let key = match read_interactive_key(&term) {
            Ok(key) => key,
            Err(error) => {
                term.show_cursor()?;
                term.flush()?;
                return Err(error);
            }
        };
        let mut resort = false;
        match key {
            InteractiveKey::Char('s') => {
                by_size = !by_size;
                resort = true;
            }
            InteractiveKey::ArrowDown | InteractiveKey::Char('j') => loop {
                sel = (sel as u64 + 1).rem(actions.len() as u64) as usize;
                if verbose || !actions[sel].is_identical() {
                    break;
                }
            },
            InteractiveKey::ArrowUp | InteractiveKey::Char('k') => loop {
                sel = ((sel as i64 - 1 + actions.len() as i64) % (actions.len() as i64)) as usize;
                if verbose || !actions[sel].is_identical() {
                    break;
                }
            },
            InteractiveKey::Tab => {
                if let Some(next) = next_conflict_index(&actions, sel, 1) {
                    sel = next;
                }
            }
            InteractiveKey::BackTab => {
                if let Some(previous) = next_conflict_index(&actions, sel, -1) {
                    sel = previous;
                }
            }
            InteractiveKey::ArrowLeft | InteractiveKey::Char('l') => {
                if actions[sel].is_conflict() {
                    if actions[sel].is_unresolved_conflict() {
                        num_conflicts -= 1;
                    }
                    *actions[sel] = resolve_action(&actions[sel], Resolution::Local);
                    resort = by_size;
                }
                sel = (sel as u64 + 1).rem(actions.len() as u64) as usize;
            }
            InteractiveKey::ArrowRight | InteractiveKey::Char('r') => {
                if actions[sel].is_conflict() {
                    if actions[sel].is_unresolved_conflict() {
                        num_conflicts -= 1;
                    }
                    *actions[sel] = resolve_action(&actions[sel], Resolution::Remote);
                    resort = by_size;
                }
                sel = (sel as u64 + 1).rem(actions.len() as u64) as usize;
            }
            InteractiveKey::Char('c') => {
                if let Action::ResolvedLocal((lc, rc), _) | Action::ResolvedRemote((lc, rc), _) =
                    &*actions[sel]
                {
                    *actions[sel] = Action::Conflict(lc.clone(), rc.clone());
                    num_conflicts += 1;
                    resort = by_size;
                }
                sel = (sel as u64 + 1).rem(actions.len() as u64) as usize;
            }
            InteractiveKey::ShiftUp => {
                sel = page_selection(sel, capacity, actions.len(), -1);
            }
            InteractiveKey::ShiftDown => {
                sel = page_selection(sel, capacity, actions.len(), 1);
            }

            InteractiveKey::Char('y') | InteractiveKey::Char('g') if num_conflicts == 0 => {
                break AllResolution::Proceed;
            }

            InteractiveKey::Escape | InteractiveKey::Char('a') | InteractiveKey::Char('n') => {
                break AllResolution::Abort;
            }

            InteractiveKey::CtrlC => {
                return Ok(AllResolution::Interrupted);
            }

            InteractiveKey::Char('f') => {
                break AllResolution::Force;
            }

            _ => {}
        }
        if resort {
            sel = sort_interactive_actions(&mut actions, sel, by_size);
        }

        term.clear_last_lines(height)?;
        height = 0;
    };

    term.clear_last_lines(height)?;
    term.show_cursor()?;
    term.flush()?;

    Ok(resolution)
}

struct CursorRestore<'a>(&'a console::Term);

impl Drop for CursorRestore<'_> {
    fn drop(&mut self) {
        let _ = self.0.show_cursor();
        let _ = self.0.flush();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum InteractiveKey {
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    ShiftUp,
    ShiftDown,
    Tab,
    BackTab,
    Escape,
    CtrlC,
    Char(char),
    Other,
}

fn read_interactive_key(term: &console::Term) -> Result<InteractiveKey> {
    if !term.is_term() {
        return Err(color_eyre::eyre::eyre!(
            "interactive conflict resolution requires a terminal"
        ));
    }
    read_unix_interactive_key().map_err(Into::into)
}

fn parse_interactive_escape_sequence(sequence: &[u8]) -> InteractiveKey {
    match sequence {
        [] => InteractiveKey::Escape,
        b"[A" | b"OA" => InteractiveKey::ArrowUp,
        b"[B" | b"OB" => InteractiveKey::ArrowDown,
        b"[C" | b"OC" => InteractiveKey::ArrowRight,
        b"[D" | b"OD" => InteractiveKey::ArrowLeft,
        b"[Z" => InteractiveKey::BackTab,
        b"[1;2A" => InteractiveKey::ShiftUp,
        b"[1;2B" => InteractiveKey::ShiftDown,
        _ => InteractiveKey::Other,
    }
}

fn interactive_escape_sequence_complete(sequence: &[u8]) -> bool {
    match sequence {
        [] => false,
        [b'O'] => false,
        [b'O', _] => true,
        [b'[', b'A' | b'B' | b'C' | b'D' | b'H' | b'F' | b'Z'] => true,
        [b'[', rest @ ..] => rest
            .last()
            .map(|byte| (b'@'..=b'~').contains(byte))
            .unwrap_or(false),
        _ => true,
    }
}

fn parse_interactive_byte(byte: u8) -> InteractiveKey {
    match byte {
        b'\x03' => InteractiveKey::CtrlC,
        b'\t' => InteractiveKey::Tab,
        b'\r' | b'\n' => InteractiveKey::Other,
        b if b.is_ascii() && !b.is_ascii_control() => InteractiveKey::Char(b as char),
        _ => InteractiveKey::Other,
    }
}

/// Whether there is something to read before the timeout.
#[cfg(unix)]
fn wait_for_input(fd: std::os::fd::RawFd, timeout_ms: Option<i32>) -> std::io::Result<bool> {
    let mut input = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        let ready = unsafe { libc::poll(&mut input, 1, timeout_ms.unwrap_or(-1)) };
        if ready < 0 {
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if input.revents & libc::POLLNVAL != 0 {
            return poll_unsupported(fd, timeout_ms);
        }
        // Reading finds out about the end of the input and errors, too.
        return Ok(ready > 0);
    }
}

#[cfg(all(unix, not(target_vendor = "apple")))]
fn poll_unsupported(_fd: std::os::fd::RawFd, _timeout_ms: Option<i32>) -> std::io::Result<bool> {
    Err(std::io::Error::from_raw_os_error(libc::EBADF))
}

/// There, `poll` does not support all devices.
#[cfg(target_vendor = "apple")]
fn poll_unsupported(fd: std::os::fd::RawFd, timeout_ms: Option<i32>) -> std::io::Result<bool> {
    if fd < 0 || fd as usize >= libc::FD_SETSIZE {
        return Err(std::io::Error::from_raw_os_error(libc::EBADF));
    }
    loop {
        let mut read_set: libc::fd_set = unsafe { std::mem::zeroed() };
        let mut timeout = libc::timeval {
            tv_sec: (timeout_ms.unwrap_or(0) / 1000) as _,
            tv_usec: ((timeout_ms.unwrap_or(0) % 1000) * 1000) as _,
        };
        let ready = unsafe {
            libc::FD_SET(fd, &mut read_set);
            libc::select(
                fd + 1,
                &mut read_set,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                if timeout_ms.is_some() {
                    &mut timeout
                } else {
                    std::ptr::null_mut()
                },
            )
        };
        if ready >= 0 {
            return Ok(ready > 0);
        }
        let error = std::io::Error::last_os_error();
        if error.kind() != std::io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

#[cfg(unix)]
fn read_unix_interactive_key() -> std::io::Result<InteractiveKey> {
    use std::os::fd::{AsRawFd, RawFd};

    const ESCAPE_SEQUENCE_TIMEOUT_MS: i32 = 20;
    const MAX_ESCAPE_SEQUENCE_BYTES: usize = 8;

    struct RawModeGuard {
        fd: RawFd,
        original: libc::termios,
    }

    fn tcsetattr_retry(
        fd: RawFd,
        optional_actions: libc::c_int,
        termios: &libc::termios,
    ) -> std::io::Result<()> {
        loop {
            let result = unsafe { libc::tcsetattr(fd, optional_actions, termios) };
            if result == 0 {
                return Ok(());
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error);
            }
        }
    }

    impl Drop for RawModeGuard {
        fn drop(&mut self) {
            let _ = tcsetattr_retry(self.fd, libc::TCSADRAIN, &self.original);
        }
    }

    enum TerminalInput {
        Stdin(std::io::Stdin),
        Tty(std::fs::File),
    }

    impl AsRawFd for TerminalInput {
        fn as_raw_fd(&self) -> RawFd {
            match self {
                TerminalInput::Stdin(stdin) => stdin.as_raw_fd(),
                TerminalInput::Tty(file) => file.as_raw_fd(),
            }
        }
    }

    fn terminal_input() -> std::io::Result<TerminalInput> {
        let stdin = std::io::stdin();
        if unsafe { libc::isatty(stdin.as_raw_fd()) != 0 } {
            Ok(TerminalInput::Stdin(stdin))
        } else {
            let tty = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")?;
            Ok(TerminalInput::Tty(tty))
        }
    }

    fn read_byte(fd: RawFd, timeout_ms: Option<i32>) -> std::io::Result<Option<u8>> {
        if !wait_for_input(fd, timeout_ms)? {
            return Ok(None);
        }
        let mut byte = 0u8;
        let read = loop {
            let read = unsafe { libc::read(fd, &mut byte as *mut u8 as *mut _, 1) };
            if read >= 0
                || std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            {
                break read;
            }
        };
        if read < 0 {
            Err(std::io::Error::last_os_error())
        } else if read == 0 {
            Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "reached end of terminal input",
            ))
        } else {
            Ok(Some(byte))
        }
    }

    let input = terminal_input()?;
    let fd = input.as_raw_fd();
    let mut termios = std::mem::MaybeUninit::uninit();
    if unsafe { libc::tcgetattr(fd, termios.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut raw = unsafe { termios.assume_init() };
    let original = raw;
    unsafe { libc::cfmakeraw(&mut raw) };
    raw.c_oflag = original.c_oflag;
    tcsetattr_retry(fd, libc::TCSADRAIN, &raw)?;
    let _guard = RawModeGuard { fd, original };

    let Some(first) = read_byte(fd, None)? else {
        return Ok(InteractiveKey::Other);
    };
    if first != b'\x1b' {
        return Ok(parse_interactive_byte(first));
    }

    let mut sequence = Vec::new();
    while sequence.len() < MAX_ESCAPE_SEQUENCE_BYTES {
        match read_byte(fd, Some(ESCAPE_SEQUENCE_TIMEOUT_MS))? {
            Some(byte) => {
                sequence.push(byte);
                if interactive_escape_sequence_complete(&sequence) {
                    break;
                }
            }
            None => break,
        }
    }
    Ok(parse_interactive_escape_sequence(&sequence))
}

#[cfg(not(unix))]
fn read_unix_interactive_key() -> std::io::Result<InteractiveKey> {
    Ok(InteractiveKey::Other)
}

fn page_selection(sel: usize, capacity: usize, len: usize, step: isize) -> usize {
    let pages = (len + capacity - 1) / capacity;
    let page = sel / capacity;
    let row = sel % capacity;
    let next_page = (page as isize + step).rem_euclid(pages as isize) as usize;

    (next_page * capacity + row).min(len - 1)
}

fn next_conflict_index(actions: &[&mut Action], sel: usize, step: isize) -> Option<usize> {
    if actions.is_empty() {
        return None;
    }

    let len = actions.len() as isize;
    let mut idx = sel as isize;
    for _ in 0..actions.len() {
        idx = (idx + step).rem_euclid(len);
        if actions[idx as usize].is_conflict() {
            return Some(idx as usize);
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan::DirEntryWithMeta;
    use std::path::PathBuf;

    fn entry(path: &str, checksum: u32) -> DirEntryWithMeta {
        DirEntryWithMeta::test_file(PathBuf::from(path), checksum)
    }

    /// Wait for input from descriptors that are at least as large as the given one.
    fn await_input_from(lowest: libc::c_int) {
        use std::io::{Read, Write};
        use std::os::fd::{AsRawFd, FromRawFd};

        let (mut reader, mut writer) = std::io::pipe().unwrap();
        let fd = unsafe { libc::fcntl(reader.as_raw_fd(), libc::F_DUPFD_CLOEXEC, lowest) };
        assert!(fd >= lowest, "{}", std::io::Error::last_os_error());
        let input = unsafe { std::fs::File::from_raw_fd(fd) };
        assert!(!wait_for_input(fd, Some(0)).unwrap());
        writer.write_all(b"x").unwrap();
        assert!(wait_for_input(fd, Some(0)).unwrap());
        assert!(wait_for_input(fd, None).unwrap());
        reader.read_exact(&mut [0]).unwrap();
        // The end of the input has to be read, too.
        drop(writer);
        assert!(wait_for_input(fd, None).unwrap());
        drop(input);
    }

    #[test]
    fn input_is_awaited() {
        await_input_from(0);
        // Nothing opens this many files.
        assert!(wait_for_input(libc::c_int::MAX, Some(0)).is_err());
    }

    /// This needs another limit on open files, which other tests must not notice. It runs
    /// this very test in a process of its own to set that.
    #[test]
    fn input_is_awaited_on_descriptors_that_select_cannot_handle() {
        const IS_CHILD: &str = "DUET_TEST_LARGE_DESCRIPTORS";
        let lowest = libc::FD_SETSIZE as libc::rlim_t;
        let mut limit = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        let result = unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) };
        assert_eq!(result, 0);
        if limit.rlim_max <= lowest {
            eprintln!("skipped: this process cannot open enough files");
            return;
        }
        if std::env::var_os(IS_CHILD).is_some() {
            limit.rlim_cur = limit.rlim_cur.max(lowest + 1);
            let result = unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &limit) };
            assert_eq!(result, 0);
            await_input_from(lowest as libc::c_int);
            return;
        }
        let name = "input_is_awaited_on_descriptors_that_select_cannot_handle";
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("resolution::tests::{name}")])
            .env(IS_CHILD, "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{}", text);
        assert!(text.contains("1 passed"), "{}", text);
    }

    #[test]
    fn local_resolution_turns_added_added_conflict_into_local_update() {
        let local = Change::Added(entry("file.txt", 1));
        let remote = Change::Added(entry("file.txt", 2));
        let resolved = resolve_action(
            &Action::Conflict(local.clone(), remote.clone()),
            Resolution::Local,
        );

        match resolved {
            Action::ResolvedLocal(
                (original_local, original_remote),
                Change::Modified(from, to),
            ) => {
                assert_eq!(original_local.path(), local.path());
                assert_eq!(original_remote.path(), remote.path());
                assert_eq!(from.checksum(), 1);
                assert_eq!(to.checksum(), 2);
            }
            _ => panic!("expected local resolution"),
        }
    }

    #[test]
    fn remote_resolution_turns_modified_removed_conflict_into_remote_add() {
        let old = entry("file.txt", 1);
        let local_new = entry("file.txt", 2);
        let remote_old = entry("file.txt", 1);
        let local = Change::Modified(old, local_new.clone());
        let remote = Change::Removed(remote_old);
        let resolved = resolve_action(
            &Action::Conflict(local.clone(), remote.clone()),
            Resolution::Remote,
        );

        match resolved {
            Action::ResolvedRemote((original_local, original_remote), Change::Added(added)) => {
                assert_eq!(original_local.path(), local.path());
                assert_eq!(original_remote.path(), remote.path());
                assert_eq!(added.checksum(), local_new.checksum());
            }
            _ => panic!("expected remote resolution"),
        }
    }

    #[test]
    fn resolving_any_pair_of_changes_reconciles_the_current_entries() {
        let old = entry("file", 1);
        let changes = |new: DirEntryWithMeta| {
            [
                (Change::Added(new.clone()), Some(new.checksum())),
                (
                    Change::Modified(old.clone(), new.clone()),
                    Some(new.checksum()),
                ),
                (Change::Removed(old.clone()), None),
            ]
        };
        let summary = |change: &Change| match change {
            Change::Added(new) => (None, Some(new.checksum())),
            Change::Modified(old, new) => (Some(old.checksum()), Some(new.checksum())),
            Change::Removed(old) => (Some(old.checksum()), None),
        };
        for (local_change, local) in changes(entry("file", 2)) {
            for (remote_change, remote) in changes(entry("file", 3)) {
                let conflict = Action::Conflict(local_change.clone(), remote_change.clone());
                for action in [
                    resolve_action(&conflict, Resolution::Local),
                    // Changing one's mind starts over from the conflict.
                    resolve_action(
                        &resolve_action(&conflict, Resolution::Remote),
                        Resolution::Local,
                    ),
                ] {
                    match action {
                        Action::ResolvedLocal(_, change) => {
                            // A removal names the entry that is there now.
                            assert_eq!(summary(&change), (local, remote));
                        }
                        Action::Identical(_, _) | Action::Conflict(_, _) => {
                            assert_eq!((local, remote), (None, None));
                        }
                        action => panic!("unexpected {}", action),
                    }
                }
                match resolve_action(&conflict, Resolution::Remote) {
                    Action::ResolvedRemote(_, change) => {
                        assert_eq!(summary(&change), (remote, local));
                    }
                    Action::Identical(_, _) => assert_eq!((local, remote), (None, None)),
                    action => panic!("unexpected {}", action),
                }
            }
        }
    }

    #[test]
    fn resolved_entries_keep_only_the_directories_above_them() {
        let directory = |path: &str| Change::Removed(DirEntryWithMeta::test_dir(path.into()));
        let conflict = |path: &str| {
            Action::Conflict(
                Change::Removed(entry(path, 1)),
                Change::Modified(entry(path, 1), entry(path, 2)),
            )
        };
        let plan = |child: Action| {
            vec![
                Action::Remote(directory("tree")),
                Action::ResolvedRemote((directory("tree"), directory("tree")), {
                    directory("tree/sub")
                }),
                child,
                Action::Remote(directory("tree/sub2")),
                Action::Remote(Change::Removed(entry("tree/x", 1))),
            ]
        };

        let mut actions = plan(resolve_action(
            &conflict("tree/sub/file"),
            Resolution::Local,
        ));
        keep_directories_of_resolved_entries(&mut actions);
        assert!(matches!(&actions[0], Action::Local(Change::Added(e)) if e.is_dir()));
        assert!(matches!(&actions[1], Action::ResolvedLocal(_, Change::Added(e)) if e.is_dir()));
        assert!(matches!(&actions[3], Action::Remote(Change::Removed(_))));
        assert!(matches!(&actions[4], Action::Remote(Change::Removed(_))));

        // Neither a removal nor an unresolved conflict restores anything.
        for child in [
            resolve_action(&conflict("tree/sub/file"), Resolution::Remote),
            conflict("tree/sub/file"),
        ] {
            let mut actions = plan(child);
            keep_directories_of_resolved_entries(&mut actions);
            assert!(matches!(&actions[0], Action::Remote(Change::Removed(_))));
            assert!(matches!(
                &actions[1],
                Action::ResolvedRemote(_, Change::Removed(_))
            ));
        }
    }

    #[test]
    fn resolved_entries_undo_the_replacement_of_directories_above_them() {
        let directory = DirEntryWithMeta::test_dir("tree".into());
        let link = DirEntryWithMeta::test_symlink_with_mode_and_mtime(
            "tree".into(),
            "target".into(),
            0o120777,
            1,
        );
        for new in [entry("tree", 3), link] {
            let is_new = |e: &DirEntryWithMeta| {
                (e.is_file(), e.is_symlink()) == (new.is_file(), new.is_symlink())
            };
            let replacement = Change::Modified(directory.clone(), new.clone());
            let restores = |change: &Change| matches!(change, Change::Modified(old, new) if is_new(old) && new.is_dir());
            let conflict = (replacement.clone(), replacement.clone());
            // The remote side replaced the directory, and the local one edited the file.
            let child = Action::Conflict(
                Change::Modified(entry("tree/file", 1), entry("tree/file", 2)),
                Change::Removed(entry("tree/file", 1)),
            );
            let plans = [
                Action::Local(replacement.clone()),
                Action::ResolvedLocal(conflict, replacement.clone()),
            ];
            for tree in plans {
                let mut actions = vec![tree, resolve_action(&child, Resolution::Remote)];
                for reversed in [false, true] {
                    let mut actions = if reversed {
                        actions::reverse(&actions)
                    } else {
                        actions.clone()
                    };
                    assert!(keep_directories_of_resolved_entries(&mut actions));
                    match (&actions[0], reversed) {
                        (Action::Remote(change) | Action::ResolvedRemote(_, change), false)
                        | (Action::Local(change) | Action::ResolvedLocal(_, change), true) => {
                            assert!(restores(change));
                        }
                        (action, _) => panic!("unexpected {}", action),
                    }
                    assert!(!keep_directories_of_resolved_entries(&mut actions));
                }

                // Accepting the removal of the file accepts the replacement, too.
                actions[1] = resolve_action(&child, Resolution::Local);
                assert!(!keep_directories_of_resolved_entries(&mut actions));
                assert!(matches!(
                    &actions[0],
                    Action::Local(_) | Action::ResolvedLocal(_, _)
                ));
            }
        }
    }

    #[test]
    fn resolved_entries_below_unresolved_conflicts_restore_nothing() {
        let directory = |path: &str| DirEntryWithMeta::test_dir(path.into());
        let replacement = Change::Modified(directory("tree"), entry("tree", 3));
        let removed = Change::Removed(directory("tree/sub"));
        let edited = Change::Modified(directory("tree/sub"), directory("tree/sub"));
        let plan = |below_unresolved: bool| {
            let conflict = Action::Conflict(edited.clone(), removed.clone());
            let child = Action::Conflict(
                Change::Modified(entry("tree/sub/file", 1), entry("tree/sub/file", 2)),
                Change::Removed(entry("tree/sub/file", 1)),
            );
            vec![
                Action::Local(replacement.clone()),
                if below_unresolved {
                    conflict
                } else {
                    resolve_action(&conflict, Resolution::Remote)
                },
                resolve_action(&child, Resolution::Remote),
            ]
        };

        let mut actions = plan(true);
        assert!(!keep_directories_of_resolved_entries(&mut actions));
        assert!(matches!(&actions[0], Action::Local(_)));
        assert!(actions[1].is_unresolved_conflict());

        let mut actions = plan(false);
        assert!(keep_directories_of_resolved_entries(&mut actions));
        assert!(matches!(&actions[0], Action::Remote(_)));
    }

    #[test]
    fn next_conflict_index_returns_none_without_conflicts() {
        let mut first = Action::Remote(Change::Added(entry("first.txt", 1)));
        let mut second = Action::Remote(Change::Added(entry("second.txt", 2)));
        let actions = vec![&mut first, &mut second];

        assert_eq!(next_conflict_index(&actions, 0, 1), None);
        assert_eq!(next_conflict_index(&actions, 0, -1), None);
    }

    #[test]
    fn next_conflict_index_wraps_between_conflicts() {
        let mut first = Action::Remote(Change::Added(entry("first.txt", 1)));
        let mut second = Action::Conflict(
            Change::Added(entry("second.txt", 2)),
            Change::Added(entry("second.txt", 3)),
        );
        let mut third = Action::Remote(Change::Added(entry("third.txt", 4)));
        let actions = vec![&mut first, &mut second, &mut third];

        assert_eq!(next_conflict_index(&actions, 0, 1), Some(1));
        assert_eq!(next_conflict_index(&actions, 2, 1), Some(1));
        assert_eq!(next_conflict_index(&actions, 0, -1), Some(1));
    }

    #[test]
    fn page_selection_moves_by_a_page_and_preserves_the_row() {
        assert_eq!(page_selection(2, 5, 14, 1), 7);
        assert_eq!(page_selection(7, 5, 14, -1), 2);
    }

    #[test]
    fn page_selection_wraps_and_clamps_partial_pages() {
        assert_eq!(page_selection(2, 5, 14, -1), 12);
        assert_eq!(page_selection(12, 5, 14, 1), 2);
        assert_eq!(page_selection(9, 5, 12, 1), 11);
    }

    #[test]
    fn interactive_escape_parser_recognizes_shift_arrows() {
        assert_eq!(
            parse_interactive_escape_sequence(b"[1;2A"),
            InteractiveKey::ShiftUp
        );
        assert_eq!(
            parse_interactive_escape_sequence(b"[1;2B"),
            InteractiveKey::ShiftDown
        );
    }

    #[test]
    fn interactive_escape_parser_ignores_page_keys() {
        assert_eq!(
            parse_interactive_escape_sequence(b"[5~"),
            InteractiveKey::Other
        );
        assert_eq!(
            parse_interactive_escape_sequence(b"[6~"),
            InteractiveKey::Other
        );
    }

    #[test]
    fn interactive_byte_parser_recognizes_ctrl_c() {
        assert_eq!(parse_interactive_byte(b'\x03'), InteractiveKey::CtrlC);
    }

    #[test]
    fn sequential_conflict_prompt_classifies_ctrl_c_as_interrupted() {
        assert_eq!(
            conflict_prompt_choice(console::Key::CtrlC),
            Some(ConflictPromptChoice::Interrupted)
        );
        assert_eq!(
            conflict_prompt_choice(console::Key::Escape),
            Some(ConflictPromptChoice::Abort)
        );
        assert_eq!(
            conflict_prompt_choice(console::Key::Char('n')),
            Some(ConflictPromptChoice::Abort)
        );
    }

    #[test]
    fn sequential_confirmation_classifies_ctrl_c_separately_from_no() {
        assert_eq!(
            confirmation_prompt_resolution(console::Key::CtrlC),
            Some(AllResolution::Interrupted)
        );
        assert_eq!(
            confirmation_prompt_resolution(console::Key::Char('n')),
            Some(AllResolution::Abort)
        );
        assert_eq!(
            confirmation_prompt_resolution(console::Key::Char('y')),
            Some(AllResolution::Proceed)
        );
    }

    #[test]
    fn interactive_escape_parser_keeps_existing_navigation_keys() {
        assert_eq!(
            parse_interactive_escape_sequence(b"[A"),
            InteractiveKey::ArrowUp
        );
        assert_eq!(
            parse_interactive_escape_sequence(b"[B"),
            InteractiveKey::ArrowDown
        );
        assert_eq!(
            parse_interactive_escape_sequence(b"[C"),
            InteractiveKey::ArrowRight
        );
        assert_eq!(
            parse_interactive_escape_sequence(b"[D"),
            InteractiveKey::ArrowLeft
        );
        assert_eq!(
            parse_interactive_escape_sequence(b"[Z"),
            InteractiveKey::BackTab
        );
    }

    #[test]
    fn interactive_escape_completion_stops_after_one_key_sequence() {
        assert!(!interactive_escape_sequence_complete(b"["));
        assert!(!interactive_escape_sequence_complete(b"O"));
        assert!(!interactive_escape_sequence_complete(b"[1"));
        assert!(!interactive_escape_sequence_complete(b"[1;2"));
        assert!(interactive_escape_sequence_complete(b"[B"));
        assert!(interactive_escape_sequence_complete(b"[1;2A"));
        assert!(interactive_escape_sequence_complete(b"[5~"));
        assert!(!interactive_escape_sequence_complete(b"[B\x1b"));
    }

    #[test]
    fn interactive_key_reader_rejects_non_terminal_output() {
        let err = read_interactive_key(&console::Term::buffered_stderr()).unwrap_err();
        assert!(err.to_string().contains("requires a terminal"));
    }
}
