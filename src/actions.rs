use super::scan::change::{same, same_strong, Change, LegacyChange};
use super::scan::DirEntryWithMeta as Entry;
use colored::*;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Component, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Action {
    Local(Change),
    Remote(Change),
    Conflict(Change, Change),
    ResolvedLocal((Change, Change), Change),
    ResolvedRemote((Change, Change), Change),
    Identical(Change, Change), // need for bookkeeping
}

pub type Actions = Vec<Action>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum LegacyAction {
    Local(LegacyChange),
    Remote(LegacyChange),
    Conflict(LegacyChange, LegacyChange),
    ResolvedLocal((LegacyChange, LegacyChange), LegacyChange),
    ResolvedRemote((LegacyChange, LegacyChange), LegacyChange),
    Identical(LegacyChange, LegacyChange),
}

pub type LegacyActions = Vec<LegacyAction>;

impl From<LegacyAction> for Action {
    fn from(action: LegacyAction) -> Self {
        match action {
            LegacyAction::Local(c) => Self::Local(c.into()),
            LegacyAction::Remote(c) => Self::Remote(c.into()),
            LegacyAction::Conflict(a, b) => Self::Conflict(a.into(), b.into()),
            LegacyAction::ResolvedLocal((a, b), c) => {
                Self::ResolvedLocal((a.into(), b.into()), c.into())
            }
            LegacyAction::ResolvedRemote((a, b), c) => {
                Self::ResolvedRemote((a.into(), b.into()), c.into())
            }
            LegacyAction::Identical(a, b) => Self::Identical(a.into(), b.into()),
        }
    }
}

impl From<Action> for LegacyAction {
    fn from(action: Action) -> Self {
        match action {
            Action::Local(c) => Self::Local(c.into()),
            Action::Remote(c) => Self::Remote(c.into()),
            Action::Conflict(a, b) => Self::Conflict(a.into(), b.into()),
            Action::ResolvedLocal((a, b), c) => Self::ResolvedLocal((a.into(), b.into()), c.into()),
            Action::ResolvedRemote((a, b), c) => {
                Self::ResolvedRemote((a.into(), b.into()), c.into())
            }
            Action::Identical(a, b) => Self::Identical(a.into(), b.into()),
        }
    }
}

pub fn from_legacy(actions: LegacyActions) -> Actions {
    actions.into_iter().map(Into::into).collect()
}

pub fn to_legacy(actions: Actions) -> LegacyActions {
    actions.into_iter().map(Into::into).collect()
}

impl Action {
    pub fn create(loc: Option<&Change>, roc: Option<&Change>) -> Option<Action> {
        match (loc, roc) {
            (Some(lc), None) => Some(Action::Remote(lc.clone())),
            (None, Some(rc)) => Some(Action::Local(rc.clone())),
            (Some(lc), Some(rc)) => {
                if same(lc, rc) {
                    Some(Action::Identical(lc.clone(), rc.clone()))
                } else {
                    Some(Action::Conflict(lc.clone(), rc.clone()))
                }
            }
            (None, None) => None,
        }
    }

    pub fn create_strong(loc: Option<&Change>, roc: Option<&Change>) -> Option<Action> {
        match (loc, roc) {
            (Some(lc), None) => Some(Action::Remote(lc.clone())),
            (None, Some(rc)) => Some(Action::Local(rc.clone())),
            (Some(lc), Some(rc)) => {
                if same_strong(lc, rc) {
                    Some(Action::Identical(lc.clone(), rc.clone()))
                } else {
                    Some(Action::Conflict(lc.clone(), rc.clone()))
                }
            }
            (None, None) => None,
        }
    }

    pub fn is_conflict(&self) -> bool {
        match self {
            Action::Conflict(_, _)
            | Action::ResolvedLocal((_, _), _)
            | Action::ResolvedRemote((_, _), _) => true,
            _ => false,
        }
    }

    pub fn is_unresolved_conflict(&self) -> bool {
        match self {
            Action::Conflict(_, _) => true,
            _ => false,
        }
    }

    pub fn is_identical(&self) -> bool {
        if let Action::Identical(_, _) = self {
            true
        } else {
            false
        }
    }

    pub fn path(&self) -> &PathBuf {
        match self {
            Action::Local(l) => l.path(),
            Action::Remote(r) => r.path(),
            Action::Conflict(l, _r) => l.path(),
            Action::ResolvedLocal((_, _), l) => l.path(),
            Action::ResolvedRemote((_, _), r) => r.path(),
            Action::Identical(l, _r) => l.path(),
        }
    }
}

pub fn num_unresolved_conflicts<'a, I>(actions: I) -> usize
where
    I: Iterator<Item = &'a Action>,
{
    actions.filter(|a| a.is_unresolved_conflict()).count()
}

pub fn num_identical<'a, I>(actions: I) -> usize
where
    I: Iterator<Item = &'a Action>,
{
    actions.filter(|a| a.is_identical()).count()
}

pub fn reverse(actions: &Vec<Action>) -> Vec<Action> {
    actions
        .iter()
        .map(|a| match a {
            Action::Local(l) => Action::Remote(l.clone()),
            Action::Remote(r) => Action::Local(r.clone()),
            Action::Conflict(l, r) => Action::Conflict(r.clone(), l.clone()),
            Action::ResolvedLocal((o, n), l) => {
                Action::ResolvedRemote((o.clone(), n.clone()), l.clone())
            }
            Action::ResolvedRemote((o, n), r) => {
                Action::ResolvedLocal((o.clone(), n.clone()), r.clone())
            }
            Action::Identical(l, r) => Action::Identical(r.clone(), l.clone()),
        })
        .collect()
}

fn abbreviate_hex_components(path: &PathBuf) -> PathBuf {
    let mut result = PathBuf::new();

    for component in path.components() {
        match component {
            Component::Normal(os_str) => {
                let abbreviated = os_str.to_str().and_then(|s| {
                    if s.len() > 8 && s.chars().all(|c| c.is_ascii_hexdigit()) {
                        Some(format!("{}..{}", &s[..3], &s[s.len() - 3..]))
                    } else {
                        None
                    }
                });

                match abbreviated {
                    Some(abbr) => result.push(abbr),
                    None => result.push(os_str),
                }
            }
            // Preserve root, prefix, cur_dir, parent_dir as-is
            _ => result.push(component.as_os_str()),
        }
    }

    result
}

pub(crate) fn show_path(p: &PathBuf) -> String {
    escape_control_chars(&abbreviate_hex_components(p).display().to_string())
}

fn escape_control_chars(value: &str) -> String {
    let mut escaped = String::new();
    for c in value.chars() {
        if c.is_control() {
            escaped.extend(c.escape_default());
        } else {
            escaped.push(c);
        }
    }
    escaped
}

impl Action {
    fn listing_entry(&self) -> Option<&Entry> {
        // Actions name the destination, not the source.
        match self {
            Action::Local(c)
            | Action::Remote(c)
            | Action::Identical(c, _)
            | Action::ResolvedLocal(_, c)
            | Action::ResolvedRemote(_, c) => Some(change_entry(c)).filter(|entry| entry.is_file()),
            Action::Conflict(l, r) => [change_entry(l), change_entry(r)]
                .iter()
                .copied()
                .filter(|entry| entry.is_file())
                .max_by_key(|entry| entry.size()),
        }
    }

    pub(crate) fn listing_size_bytes(&self) -> Option<u64> {
        self.listing_entry().map(|entry| entry.size().into())
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let size = ListingSize(self.listing_entry());
        match self {
            Action::Local(c) => write!(f, "  <---- {}", c)?,
            Action::Remote(c) => write!(f, "{} ---->  ", c)?,
            Action::Conflict(l, r) => write!(f, "{} {} {}", l, "<===>".bright_red(), r)?,
            Action::ResolvedLocal(_, c) => write!(f, "  <==== {}", c)?,
            Action::ResolvedRemote(_, c) => write!(f, "{} ====>  ", c)?,
            Action::Identical(l, r) => write!(f, "{} --I-- {}", l, r)?,
        }
        write!(f, " {} {}", size, show_path(self.path()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn show_path_escapes_control_characters() {
        let shown = show_path(&PathBuf::from("bad\x1b[31m\nname"));

        assert!(!shown.contains('\x1b'));
        assert!(!shown.contains('\n'));
        assert!(shown.contains("\\u{1b}"));
        assert!(shown.contains("\\n"));
    }

    #[test]
    fn show_mtime_handles_out_of_range_timestamps() {
        let link = |mtime| {
            Entry::test_symlink_with_mode_and_mtime(
                PathBuf::from("link"),
                PathBuf::from("target"),
                0o120777,
                mtime,
            )
        };
        for mtime in [i64::MIN, i64::MAX] {
            assert_eq!(show_mtime(&link(mtime)), format!("unix:{}", mtime));
        }
        assert!(!show_mtime(&link(0)).starts_with("unix:"));
    }
}

pub fn details(action: &Action) -> String {
    match action {
        Action::Local(c) => {
            match c {
                Change::Added(d) | Change::Removed(d) => {
                    format!("{}", show_meta(d, d))
                }
                Change::Modified(o, n) => {
                    format!("{}      {}", show_meta(o, o), show_meta(n, o)) // remote is new, local is old
                }
            }
        }
        Action::Remote(c) => {
            match c {
                Change::Added(d) | Change::Removed(d) => {
                    format!("{}", show_meta(d, d))
                }
                Change::Modified(o, n) => {
                    format!("{}      {}", show_meta(n, o), show_meta(o, o)) // local is new, remote is old
                }
            }
        }
        Action::Conflict(l, r)
        | Action::ResolvedLocal((l, r), _)
        | Action::ResolvedRemote((l, r), _) => {
            format!(
                "{}      {}",
                show_meta(change_entry(l), change_entry(r)),
                show_meta(change_entry(r), change_entry(l))
            )
        }
        Action::Identical(l, _) => format!("{}", show_meta(change_entry(l), change_entry(l))),
    }
}

fn change_entry(change: &Change) -> &Entry {
    match change {
        Change::Added(d) | Change::Removed(d) | Change::Modified(_, d) => d,
    }
}

pub(crate) fn listing_size(change: &Change) -> impl fmt::Display + '_ {
    ListingSize(Some(change_entry(change)))
}

struct ListingSize<'a>(Option<&'a Entry>);

impl fmt::Display for ListingSize<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0.filter(|entry| entry.is_file()) {
            Some(entry) => {
                let size = byte_unit::Byte::from_u64(entry.size().into())
                    .get_appropriate_unit(byte_unit::UnitType::Binary);
                let value = size.get_value();
                let precision = if value.fract() == 0.0 { 0 } else { 1 };
                write!(f, "{:>6.*} {:<3}", precision, value, size.get_unit())
            }
            None => write!(f, "{:>10}", ""),
        }
    }
}

fn highlight(s: String, status: bool) -> ColoredString {
    if status {
        s.yellow()
    } else {
        s.normal()
    }
}

fn show_meta(e: &Entry, before: &Entry) -> String {
    if e.is_symlink() {
        // permissions don't matter
        format!(
            "{} -> {}",
            highlight(show_mtime(e), e.mtime() != before.mtime()),
            highlight(
                e.target().as_ref().unwrap().display().to_string(),
                !e.same_target(before)
            )
        )
    } else if e.is_dir() {
        format!(
            "{} {}",
            highlight(show_permissions(e), e.mode() != before.mode()),
            highlight(show_mtime(e), e.mtime() != before.mtime())
        )
    } else {
        format!(
            "{} {} {} {}",
            highlight(show_permissions(e), e.mode() != before.mode()),
            highlight(show_mtime(e), e.mtime() != before.mtime()),
            highlight(show_size(e), e.size() != before.size()),
            highlight(show_checksum(e), e.checksum() != before.checksum())
        )
    }
}

fn show_mtime(e: &Entry) -> String {
    let mtime = e.mtime();
    use chrono::prelude::*;
    match Local.timestamp_opt(mtime, 0).single() {
        Some(date_time) => date_time.format("%a %Y-%m-%d %H:%M:%S").to_string(),
        None => format!("unix:{mtime}"),
    }
}

fn show_permissions(e: &Entry) -> String {
    let mode = e.mode();
    unix_mode::to_string(mode)
}

fn show_size(e: &Entry) -> String {
    let size = e.size();
    format!(
        "{:>10}",
        byte_unit::Byte::from_u64(size.into())
            .get_appropriate_unit(byte_unit::UnitType::Decimal)
            .to_string()
    )
}

fn show_checksum(e: &Entry) -> String {
    let checksum = e.checksum();
    format!("{:08x}", checksum)
}
