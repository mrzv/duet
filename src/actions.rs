use super::scan::change::{same, Change};
use super::scan::DirEntryWithMeta as Entry;
use super::sync_error::{display_path, escape_control_chars};
use colored::*;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Component, Path, PathBuf};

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
    display_path(&abbreviate_hex_components(p))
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

pub(crate) fn format_action_with_label(action: &Action, label: &str) -> String {
    let size = ListingSize(action.listing_entry());
    let arrow = match action {
        Action::Local(c) => format!("  <---- {}", c),
        Action::Remote(c) => format!("{} ---->  ", c),
        Action::Conflict(l, r) => format!("{} {} {}", l, "<===>".bright_red(), r),
        Action::ResolvedLocal(_, c) => format!("  <==== {}", c),
        Action::ResolvedRemote(_, c) => format!("{} ====>  ", c),
        Action::Identical(l, r) => format!("{} --I-- {}", l, r),
    };
    format!("{arrow} {size} {label}")
}

pub(crate) fn format_skipped_action_with_label(action: &Action, label: &str) -> String {
    let size = ListingSize(action.listing_entry());
    let arrow = match action {
        Action::Local(c) | Action::ResolvedLocal(_, c) => format!("  --x-- {}", c),
        Action::Remote(c) | Action::ResolvedRemote(_, c) => format!("{} --x--  ", c),
        Action::Conflict(l, r) | Action::Identical(l, r) => format!("{} --x-- {}", l, r),
    };
    format!("{arrow} {size} {label} [skipped]")
        .dimmed()
        .to_string()
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&format_action_with_label(self, &show_path(self.path())))
    }
}

/// Format actions for terminal display, optionally rolling up entries deeper
/// than `depth` levels below `base` into ancestor directory summary lines.
/// When `depth` is `Some(0)`, all visible actions roll up into a single total
/// summary line.
pub(crate) fn format_action_lines(
    actions: &[Action],
    verbose: bool,
    depth: Option<usize>,
    base: &Path,
) -> Vec<String> {
    let Some(max_depth) = depth else {
        return actions
            .iter()
            .filter(|a| verbose || !a.is_identical())
            .map(|a| format!("{a}"))
            .collect();
    };

    struct Bucket<'a> {
        actions: Vec<&'a Action>,
        has_deeper: bool,
    }

    let mut buckets: BTreeMap<PathBuf, Bucket<'_>> = BTreeMap::new();
    for action in actions.iter().filter(|a| verbose || !a.is_identical()) {
        let (bucket_path, deeper) = bucket_path_for(action.path(), base, max_depth);
        let entry = buckets.entry(bucket_path).or_insert_with(|| Bucket {
            actions: Vec::new(),
            has_deeper: false,
        });
        entry.actions.push(action);
        entry.has_deeper |= deeper;
    }

    if buckets.is_empty() && max_depth == 0 {
        let size = ListingSizeBytes(None);
        let shown_path = format_bucket_path(&base.to_path_buf(), false);
        return vec![format!("  -----   {size} {shown_path} (0 changes)")];
    }

    buckets
        .into_iter()
        .map(|(bucket_path, bucket)| {
            if max_depth > 0 && !bucket.has_deeper && bucket.actions.len() == 1 {
                format!("{}", bucket.actions[0])
            } else {
                format_action_bucket(&bucket_path, &bucket.actions, bucket.has_deeper)
            }
        })
        .collect()
}

/// Format local `Change` items (for `_changes`), optionally rolled up to `depth`.
pub(crate) fn format_change_lines(changes: &[Change], depth: Option<usize>) -> Vec<String> {
    let Some(max_depth) = depth else {
        return changes
            .iter()
            .map(|c| format!("{} {} {}", c, listing_size(c), display_path(c.path())))
            .collect();
    };

    struct Bucket<'a> {
        changes: Vec<&'a Change>,
        has_deeper: bool,
    }

    let base = Path::new("");
    let mut buckets: BTreeMap<PathBuf, Bucket<'_>> = BTreeMap::new();
    for change in changes {
        let (bucket_path, deeper) = bucket_path_for(change.path(), base, max_depth);
        let entry = buckets.entry(bucket_path).or_insert_with(|| Bucket {
            changes: Vec::new(),
            has_deeper: false,
        });
        entry.changes.push(change);
        entry.has_deeper |= deeper;
    }

    if buckets.is_empty() && max_depth == 0 {
        let size = ListingSizeBytes(None);
        let shown_path = format_bucket_path(&base.to_path_buf(), true);
        return vec![format!("  {size} {shown_path} (0 changes)")];
    }

    buckets
        .into_iter()
        .map(|(bucket_path, bucket)| {
            if max_depth > 0 && !bucket.has_deeper && bucket.changes.len() == 1 {
                let c = bucket.changes[0];
                format!("{} {} {}", c, listing_size(c), display_path(c.path()))
            } else {
                format_change_bucket(&bucket_path, &bucket.changes, bucket.has_deeper)
            }
        })
        .collect()
}

fn bucket_path_for(path: &Path, base: &Path, max_depth: usize) -> (PathBuf, bool) {
    if max_depth == 0 {
        return (base.to_path_buf(), path != base);
    }
    let Ok(rel) = path.strip_prefix(base) else {
        return (path.to_path_buf(), false);
    };
    let rel_depth = rel.components().count();
    if rel_depth <= max_depth {
        (path.to_path_buf(), false)
    } else {
        let mut prefix = base.to_path_buf();
        for component in rel.components().take(max_depth) {
            prefix.push(component.as_os_str());
        }
        (prefix, true)
    }
}

fn action_is_dir_entry(action: &Action) -> bool {
    match action {
        Action::Local(c)
        | Action::Remote(c)
        | Action::ResolvedLocal(_, c)
        | Action::ResolvedRemote(_, c) => change_entry(c).is_dir(),
        Action::Conflict(l, r) | Action::Identical(l, r) => {
            change_entry(l).is_dir() && change_entry(r).is_dir()
        }
    }
}

fn format_bucket_path(path: &PathBuf, is_dir_or_group: bool) -> String {
    if path.as_os_str().is_empty() {
        "./".to_string()
    } else if is_dir_or_group {
        format!("{}/", show_path(path))
    } else {
        show_path(path)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ActionBucketStats {
    total: usize,
    local_count: usize,
    remote_count: usize,
    conflict_count: usize,
    resolved_conflict_count: usize,
    identical_count: usize,
    skipped_count: usize,
    skipped_conflict_count: usize,
    added: usize,
    modified: usize,
    removed: usize,
    total_bytes: u64,
    has_file: bool,
}

impl ActionBucketStats {
    pub(crate) fn add_action(&mut self, action: &Action) {
        self.total += 1;
        if let Some(bytes) = action.listing_size_bytes() {
            self.total_bytes = self.total_bytes.saturating_add(bytes);
            self.has_file = true;
        }
        match action {
            Action::Local(c) => {
                self.local_count += 1;
                count_change_kind(c, &mut self.added, &mut self.modified, &mut self.removed);
            }
            Action::ResolvedLocal(_, c) => {
                self.local_count += 1;
                self.resolved_conflict_count += 1;
                count_change_kind(c, &mut self.added, &mut self.modified, &mut self.removed);
            }
            Action::Remote(c) => {
                self.remote_count += 1;
                count_change_kind(c, &mut self.added, &mut self.modified, &mut self.removed);
            }
            Action::ResolvedRemote(_, c) => {
                self.remote_count += 1;
                self.resolved_conflict_count += 1;
                count_change_kind(c, &mut self.added, &mut self.modified, &mut self.removed);
            }
            Action::Conflict(_, _) => self.conflict_count += 1,
            Action::Identical(_, _) => self.identical_count += 1,
        }
    }

    pub(crate) fn add_skipped(&mut self, action: &Action) {
        self.total += 1;
        self.skipped_count += 1;
        if action.is_conflict() {
            self.skipped_conflict_count += 1;
        }
    }

    pub(crate) fn merge(&mut self, other: &Self) {
        self.total += other.total;
        self.local_count += other.local_count;
        self.remote_count += other.remote_count;
        self.conflict_count += other.conflict_count;
        self.resolved_conflict_count += other.resolved_conflict_count;
        self.identical_count += other.identical_count;
        self.skipped_count += other.skipped_count;
        self.skipped_conflict_count += other.skipped_conflict_count;
        self.added += other.added;
        self.modified += other.modified;
        self.removed += other.removed;
        self.total_bytes = self.total_bytes.saturating_add(other.total_bytes);
        self.has_file |= other.has_file;
    }

    fn collect(actions: &[&Action]) -> Self {
        let mut stats = Self::default();
        for action in actions {
            stats.add_action(action);
        }
        stats
    }

    pub(crate) fn size_bytes(&self) -> Option<u64> {
        self.has_file.then_some(self.total_bytes)
    }

    pub(crate) fn has_conflict(&self) -> bool {
        self.conflict_count > 0 || self.resolved_conflict_count > 0
    }

    pub(crate) fn has_any_conflict(&self) -> bool {
        self.has_conflict() || self.skipped_conflict_count > 0
    }

    pub(crate) fn unresolved_conflicts(&self) -> usize {
        self.conflict_count
    }

    pub(crate) fn is_all_skipped(&self) -> bool {
        self.total > 0 && self.skipped_count == self.total
    }

    fn arrow(&self) -> String {
        if self.conflict_count > 0 {
            format!("* {} *", "<===>".bright_red())
        } else if self.local_count > 0 && self.remote_count > 0 {
            "* <---> *".to_string()
        } else if self.local_count > 0 {
            "  <---- *".to_string()
        } else if self.remote_count > 0 {
            "* ---->  ".to_string()
        } else if self.identical_count > 0 {
            "* --I-- *".to_string()
        } else if self.skipped_count > 0 {
            "* --x-- *".to_string()
        } else {
            "  -----  ".to_string()
        }
    }

    fn size(&self) -> ListingSizeBytes {
        ListingSizeBytes(self.size_bytes())
    }

    fn breakdown(&self) -> String {
        let total = self.total;
        let noun = if total == 1 { "change" } else { "changes" };
        if total == 0 {
            return format!("0 {noun}");
        }
        if self.is_all_skipped() {
            return format!("{total} skipped");
        }
        let mut kinds = Vec::new();
        if self.added > 0 {
            kinds.push(format!("{} {}", self.added, "+".green()));
        }
        if self.modified > 0 {
            kinds.push(format!("{} {}", self.modified, "M".yellow()));
        }
        if self.removed > 0 {
            kinds.push(format!("{} {}", self.removed, "-".red()));
        }
        if self.conflict_count > 0 {
            kinds.push(format!("{} {}", self.conflict_count, "!".bright_red()));
        }
        if self.identical_count > 0 {
            kinds.push(format!("{} I", self.identical_count));
        }
        if self.skipped_count > 0 {
            kinds.push(format!("{} skipped", self.skipped_count));
        }

        let mut directions = Vec::new();
        if (self.local_count > 0 && self.remote_count > 0)
            || (self.conflict_count > 0 && (self.local_count > 0 || self.remote_count > 0))
        {
            if self.remote_count > 0 {
                directions.push(format!("{} -->", self.remote_count));
            }
            if self.local_count > 0 {
                directions.push(format!("{} <--", self.local_count));
            }
        }
        if directions.is_empty() {
            format!("{total} {noun}: {}", kinds.join(", "))
        } else {
            format!(
                "{total} {noun}: {}; {}",
                directions.join(", "),
                kinds.join(", ")
            )
        }
    }

    pub(crate) fn format_summary_row(&self, label: &str) -> String {
        let line = format!(
            "{} {} {label} ({})",
            self.arrow(),
            self.size(),
            self.breakdown()
        );
        if self.is_all_skipped() {
            line.dimmed().to_string()
        } else {
            line
        }
    }

    pub(crate) fn format_summary_details(&self, full_path: &str) -> String {
        let total = self.total;
        let noun = if total == 1 { "change" } else { "changes" };
        let mut notes = Vec::new();
        if self.conflict_count > 0 {
            let cn = if self.conflict_count == 1 {
                "unresolved conflict"
            } else {
                "unresolved conflicts"
            };
            notes.push(
                format!("{} {}", self.conflict_count, cn)
                    .bright_red()
                    .to_string(),
            );
        }
        if self.resolved_conflict_count > 0 {
            let rn = if self.resolved_conflict_count == 1 {
                "resolved conflict"
            } else {
                "resolved conflicts"
            };
            notes.push(format!("{} {}", self.resolved_conflict_count, rn));
        }
        if self.skipped_count > 0 {
            notes.push(format!("{} skipped", self.skipped_count));
        }
        if notes.is_empty() {
            format!("{full_path}  ({total} {noun})")
        } else {
            format!("{full_path}  ({total} {noun}, {})", notes.join(", "))
        }
    }
}

fn format_action_bucket(bucket_path: &PathBuf, actions: &[&Action], has_deeper: bool) -> String {
    let is_dir_or_group = has_deeper || actions.len() > 1 || action_is_dir_entry(actions[0]);
    let shown_path = format_bucket_path(bucket_path, is_dir_or_group);
    ActionBucketStats::collect(actions).format_summary_row(&shown_path)
}

fn format_change_bucket(bucket_path: &PathBuf, changes: &[&Change], has_deeper: bool) -> String {
    let mut added = 0usize;
    let mut modified = 0usize;
    let mut removed = 0usize;
    let mut total_bytes = 0u64;
    let mut has_file = false;

    for change in changes {
        let entry = change_entry(change);
        if entry.is_file() {
            total_bytes = total_bytes.saturating_add(entry.size());
            has_file = true;
        }
        count_change_kind(change, &mut added, &mut modified, &mut removed);
    }

    let symbol = match (added > 0, modified > 0, removed > 0) {
        (true, false, false) => "+".green().to_string(),
        (false, true, false) => "M".yellow().to_string(),
        (false, false, true) => "-".red().to_string(),
        _ => "*".to_string(),
    };

    let size = ListingSizeBytes(has_file.then_some(total_bytes));
    let is_dir_or_group = has_deeper || changes.len() > 1 || change_entry(changes[0]).is_dir();
    let shown_path = format_bucket_path(bucket_path, is_dir_or_group);

    let total = changes.len();
    let noun = if total == 1 { "change" } else { "changes" };
    let mut kinds = Vec::new();
    if added > 0 {
        kinds.push(format!("{added} {}", "+".green()));
    }
    if modified > 0 {
        kinds.push(format!("{modified} {}", "M".yellow()));
    }
    if removed > 0 {
        kinds.push(format!("{removed} {}", "-".red()));
    }

    format!(
        "{symbol} {size} {shown_path} ({total} {noun}: {})",
        kinds.join(", ")
    )
}

fn count_change_kind(
    change: &Change,
    added: &mut usize,
    modified: &mut usize,
    removed: &mut usize,
) {
    match change {
        Change::Added(_) => *added += 1,
        Change::Modified(_, _) => *modified += 1,
        Change::Removed(_) => *removed += 1,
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
    fn symlink_targets_are_shown_without_control_characters() {
        let link = |target: &str| Entry::test_symlink(PathBuf::from("link"), PathBuf::from(target));
        let evil = link("bad\x1b[2J\ntarget");
        let shown = [
            Action::Local(Change::Added(evil.clone())),
            Action::Remote(Change::Removed(evil.clone())),
            Action::Local(Change::Modified(link("old"), evil.clone())),
            Action::Conflict(
                Change::Modified(evil.clone(), link("new")),
                Change::Modified(link("old"), evil),
            ),
        ];
        for action in shown {
            let shown = details(&action);
            assert!(!shown.contains("\x1b[2J"), "{:?}", shown);
            assert!(!shown.contains("\ntarget"), "{:?}", shown);
            assert!(shown.contains("bad\\u{1b}[2J\\ntarget"), "{:?}", shown);
        }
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

    fn strip_ansi(s: &str) -> String {
        let mut out = String::with_capacity(s.len());
        let mut chars = s.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '\x1b' && chars.peek() == Some(&'[') {
                chars.next();
                for ch in chars.by_ref() {
                    if ('@'..='~').contains(&ch) {
                        break;
                    }
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    #[test]
    fn depth_rollup_aggregates_by_depth_relative_to_base_and_supports_zero() {
        let strip_lines = |lines: Vec<String>| -> Vec<String> {
            lines.into_iter().map(|line| strip_ansi(&line)).collect()
        };
        let file = |p: &str, sz: u64| Entry::test_file_with_size(PathBuf::from(p), sz, 1);
        let actions = vec![
            Action::Remote(Change::Added(file("Notes/todo.md", 1024))),
            Action::Remote(Change::Added(file("Projects/iPad/src/a.rs", 2048))),
            Action::Local(Change::Modified(
                file("Projects/iPad/src/b.rs", 1024),
                file("Projects/iPad/src/b.rs", 4096),
            )),
            Action::Conflict(
                Change::Added(file("Projects/Mac/c.rs", 512)),
                Change::Added(file("Projects/Mac/c.rs", 1024)),
            ),
            Action::Identical(
                Change::Added(file("Same/x.txt", 100)),
                Change::Added(file("Same/x.txt", 100)),
            ),
        ];

        // Depth 0 rolls all visible actions into a single total summary line (excluding Identical unless verbose).
        let d0 = strip_lines(format_action_lines(&actions, false, Some(0), Path::new("")));
        assert_eq!(d0.len(), 1, "{:?}", d0);
        assert!(
            d0[0].contains("./ (4 changes: 2 -->, 1 <--; 2 +, 1 M, 1 !)"),
            "{}",
            d0[0]
        );
        assert!(d0[0].contains("* <===> *"), "{}", d0[0]);
        assert!(d0[0].contains("8 KiB"), "{}", d0[0]);

        // Depth 0 with verbose includes Identical.
        let d0v = strip_lines(format_action_lines(&actions, true, Some(0), Path::new("")));
        assert_eq!(d0v.len(), 1, "{:?}", d0v);
        assert!(d0v[0].contains("5 changes"), "{}", d0v[0]);
        assert!(d0v[0].contains("1 I"), "{}", d0v[0]);

        // Depth 0 with zero visible actions (empty or non-verbose identical-only) still emits one summary line.
        let empty0 = strip_lines(format_action_lines(&[], false, Some(0), Path::new("")));
        assert_eq!(empty0.len(), 1, "{:?}", empty0);
        assert!(
            empty0[0].contains("  -----  ") && empty0[0].contains("./ (0 changes)"),
            "{}",
            empty0[0]
        );
        let empty0_sub = strip_lines(format_action_lines(
            &[],
            false,
            Some(0),
            Path::new("Projects"),
        ));
        assert_eq!(empty0_sub.len(), 1, "{:?}", empty0_sub);
        assert!(
            empty0_sub[0].contains("Projects (0 changes)") && !empty0_sub[0].contains("Projects/"),
            "{}",
            empty0_sub[0]
        );
        let identical_only = vec![Action::Identical(
            Change::Added(file("Same/x.txt", 100)),
            Change::Added(file("Same/x.txt", 100)),
        )];
        let ident0 = strip_lines(format_action_lines(
            &identical_only,
            false,
            Some(0),
            Path::new(""),
        ));
        assert_eq!(ident0.len(), 1, "{:?}", ident0);
        assert!(ident0[0].contains("./ (0 changes)"), "{}", ident0[0]);
        let ident0v = strip_lines(format_action_lines(
            &identical_only,
            true,
            Some(0),
            Path::new(""),
        ));
        assert_eq!(ident0v.len(), 1, "{:?}", ident0v);
        assert!(ident0v[0].contains("./ (1 change: 1 I)"), "{}", ident0v[0]);

        // Depth 2 shows Notes/todo.md directly, and rolls up Projects/Mac/ and Projects/iPad/
        // (sorted lexicographically by path).
        let d2 = strip_lines(format_action_lines(&actions, false, Some(2), Path::new("")));
        assert_eq!(d2.len(), 3, "{:?}", d2);
        assert!(
            d2[0].contains("+ ---->  ") && d2[0].contains("Notes/todo.md"),
            "{}",
            d2[0]
        );
        assert!(
            d2[1].contains("* <===> *") && d2[1].contains("Projects/Mac/ (1 change: 1 !)"),
            "{}",
            d2[1]
        );
        assert!(
            d2[2].contains("* <---> *")
                && d2[2].contains("Projects/iPad/ (2 changes: 1 -->, 1 <--; 1 +, 1 M)")
                && d2[2].contains("6 KiB"),
            "{}",
            d2[2]
        );

        // Depth relative to a restricted base ("Projects"): depth 1 splits into Projects/Mac/ and Projects/iPad/.
        let sub_actions: Actions = actions
            .iter()
            .filter(|a| a.path().starts_with("Projects"))
            .cloned()
            .collect();
        let rel1 = strip_lines(format_action_lines(
            &sub_actions,
            false,
            Some(1),
            Path::new("Projects"),
        ));
        assert_eq!(rel1.len(), 2, "{:?}", rel1);
        assert!(rel1[0].contains("Projects/Mac/"), "{}", rel1[0]);
        assert!(rel1[1].contains("Projects/iPad/"), "{}", rel1[1]);

        let rel0 = strip_lines(format_action_lines(
            &sub_actions,
            false,
            Some(0),
            Path::new("Projects"),
        ));
        assert_eq!(rel0.len(), 1, "{:?}", rel0);
        assert!(rel0[0].contains("Projects/ (3 changes"), "{}", rel0[0]);

        // Ancestor entry above a restricted base stays untouched at depth > 0 and rolls into base at depth 0.
        let ancestor_actions = vec![
            Action::Remote(Change::Added(Entry::test_dir(PathBuf::from("a/b")))),
            Action::Remote(Change::Added(file("a/b/c/d/e.txt", 512))),
        ];
        let anc1 = strip_lines(format_action_lines(
            &ancestor_actions,
            false,
            Some(1),
            Path::new("a/b/c"),
        ));
        assert_eq!(anc1.len(), 2, "{:?}", anc1);
        assert!(
            anc1[0].contains("a/b") && !anc1[0].contains("a/b/c/a"),
            "{}",
            anc1[0]
        );
        assert!(anc1[1].contains("a/b/c/d/ (1 change: 1 +)"), "{}", anc1[1]);
        let anc0 = strip_lines(format_action_lines(
            &ancestor_actions,
            false,
            Some(0),
            Path::new("a/b/c"),
        ));
        assert_eq!(anc0.len(), 1, "{:?}", anc0);
        assert!(anc0[0].contains("a/b/c/ (2 changes: 2 +)"), "{}", anc0[0]);

        // Directory replaced by a file does not get a trailing slash on a singleton depth-0 summary,
        // while a file replaced by a directory does.
        let dir_to_file = vec![Action::Remote(Change::Modified(
            Entry::test_dir(PathBuf::from("foo")),
            file("foo", 1024),
        ))];
        let dtf0 = strip_lines(format_action_lines(
            &dir_to_file,
            false,
            Some(0),
            Path::new("foo"),
        ));
        assert_eq!(dtf0.len(), 1, "{:?}", dtf0);
        assert!(
            dtf0[0].contains("foo (1 change: 1 M)") && !dtf0[0].contains("foo/"),
            "{}",
            dtf0[0]
        );
        let file_to_dir = vec![Action::Remote(Change::Modified(
            file("foo", 1024),
            Entry::test_dir(PathBuf::from("foo")),
        ))];
        let ftd0 = strip_lines(format_action_lines(
            &file_to_dir,
            false,
            Some(0),
            Path::new("foo"),
        ));
        assert_eq!(ftd0.len(), 1, "{:?}", ftd0);
        assert!(ftd0[0].contains("foo/ (1 change: 1 M)"), "{}", ftd0[0]);

        // Local _changes formatting with depth 0 (empty and non-empty), depth 1, and dir->file.
        let c_empty = strip_lines(format_change_lines(&[], Some(0)));
        assert_eq!(c_empty.len(), 1, "{:?}", c_empty);
        assert!(c_empty[0].contains("./ (0 changes)"), "{}", c_empty[0]);

        let changes = vec![
            Change::Added(file("dir/sub/a.txt", 1024)),
            Change::Removed(file("dir/sub/b.txt", 2048)),
            Change::Added(file("top.txt", 512)),
        ];
        let c0 = strip_lines(format_change_lines(&changes, Some(0)));
        assert_eq!(c0.len(), 1, "{:?}", c0);
        assert!(c0[0].contains("./ (3 changes: 2 +, 1 -)"), "{}", c0[0]);
        let c1 = strip_lines(format_change_lines(&changes, Some(1)));
        assert_eq!(c1.len(), 2, "{:?}", c1);
        assert!(c1[0].contains("dir/ (2 changes: 1 +, 1 -)"), "{}", c1[0]);
        assert!(c1[1].contains("top.txt"), "{}", c1[1]);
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
        ListingSizeBytes(
            self.0
                .filter(|entry| entry.is_file())
                .map(|entry| entry.size()),
        )
        .fmt(f)
    }
}

struct ListingSizeBytes(Option<u64>);

impl fmt::Display for ListingSizeBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(bytes) => {
                let size = byte_unit::Byte::from_u64(bytes)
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
            highlight(show_target(e), !e.same_target(before))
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

fn show_target(e: &Entry) -> String {
    let target = e
        .target()
        .as_ref()
        .map(|target| target.display().to_string());
    escape_control_chars(&target.unwrap_or_default())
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
