use color_eyre::eyre::Result;
use colored::*;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::actions::{self, num_identical, num_unresolved_conflicts, Action, Actions};
use crate::scan::{Change, DirEntryWithMeta};

#[derive(Clone, Copy)]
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
pub fn keep_directories_of_resolved_entries(
    actions: &mut Actions,
    skipped: &HashSet<PathBuf>,
) -> bool {
    // The opposite of a change that leaves no directory where there is one now.
    let restoration = |change: &Change| match change {
        Change::Removed(old) if old.is_dir() => Some(Change::Added(old.clone())),
        Change::Modified(old, new) if old.is_dir() && !new.is_dir() => {
            Some(Change::Modified(new.clone(), old.clone()))
        }
        _ => None,
    };
    let mut discards = false;
    let unapplied: HashSet<&Path> = actions
        .iter()
        .filter(|action| action.is_unresolved_conflict() || skipped.contains(action.path()))
        .map(|action| action.path().as_path())
        .collect();
    let mut needed = HashSet::new();
    for action in actions.iter() {
        if skipped.contains(action.path()) {
            continue;
        }
        if let Action::ResolvedLocal(_, change) | Action::ResolvedRemote(_, change) = action {
            let above = change.path().ancestors().skip(1);
            // Entries below an unresolved conflict or skipped entry are not synchronized.
            if current_entry(change).is_some() && !above.clone().any(|p| unapplied.contains(p)) {
                needed.extend(above.map(Path::to_path_buf));
            }
        }
    }
    for action in actions {
        if skipped.contains(action.path()) || !needed.contains(action.path()) {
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
    show_actions_with_skipped(actions, &HashSet::new(), verbose, depth, base);
}

pub fn show_actions_with_skipped(
    actions: &Actions,
    skipped: &HashSet<PathBuf>,
    verbose: bool,
    depth: Option<usize>,
    base: &Path,
) {
    let active_storage: Actions;
    let active: &[Action] = if skipped.is_empty() {
        actions
    } else {
        active_storage = actions
            .iter()
            .filter(|a| !skipped.contains(a.path()))
            .cloned()
            .collect();
        &active_storage
    };
    let num_identical = num_identical(active.iter());
    match depth {
        None => {
            for action in active {
                if verbose || !action.is_identical() {
                    println!("{}", action);
                }
            }
        }
        Some(max_depth) => {
            for line in actions::format_action_lines(active, verbose, Some(max_depth), base) {
                println!("{}", line);
            }
        }
    }
    if !skipped.is_empty() {
        let noun = if skipped.len() == 1 {
            "entry"
        } else {
            "entries"
        };
        println!("Skipped {} {} (marked skipped)", skipped.len(), noun);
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
        keep_directories_of_resolved_entries(actions, &HashSet::new());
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

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum VisibleRowKind {
    Group,
    Leaf,
    DirSelf,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct VisibleRow {
    node_id: usize,
    kind: VisibleRowKind,
    indent: usize,
}

struct TreeNode {
    parent: Option<usize>,
    path: PathBuf,
    depth: usize,
    own_action: Option<usize>,
    children: Vec<usize>,
    collapsed: bool,
    is_above_base: bool,
}

struct InteractiveView {
    nodes: Vec<TreeNode>,
    summaries: Vec<actions::ActionBucketStats>,
    skipped: Vec<bool>,
    /// Indices of `Action::Identical` entries omitted from rendering in non-verbose mode,
    /// tracked so skipping a directory subtree skips them too.
    hidden_identical: Vec<usize>,
    visible_rows: Vec<VisibleRow>,
    sel: usize,
    scroll_top: usize,
    by_size: bool,
    has_folders: bool,
    allow_skip: bool,
}

impl InteractiveView {
    fn new(
        actions: &[Action],
        verbose: bool,
        initial_depth: Option<usize>,
        base: &Path,
        allow_skip: bool,
    ) -> Self {
        let mut nodes = vec![TreeNode {
            parent: None,
            path: base.to_path_buf(),
            depth: 0,
            own_action: None,
            children: Vec::new(),
            collapsed: false,
            is_above_base: false,
        }];
        let mut child_map: HashMap<(usize, std::ffi::OsString), usize> = HashMap::new();
        let mut above_base_map: HashMap<PathBuf, usize> = HashMap::new();
        let mut hidden_identical = Vec::new();

        for (action_idx, action) in actions.iter().enumerate() {
            if !verbose && action.is_identical() {
                hidden_identical.push(action_idx);
                continue;
            }
            let path = action.path();
            if path.as_path() == base {
                nodes[0].own_action = Some(action_idx);
            } else if let Ok(rel) = path.strip_prefix(base) {
                let mut curr = 0usize;
                let mut prefix = base.to_path_buf();
                for component in rel.components() {
                    let comp_os = component.as_os_str().to_os_string();
                    prefix.push(&comp_os);
                    let next = if let Some(&existing) = child_map.get(&(curr, comp_os.clone())) {
                        existing
                    } else {
                        let depth = nodes[curr].depth + 1;
                        let id = nodes.len();
                        nodes.push(TreeNode {
                            parent: Some(curr),
                            path: prefix.clone(),
                            depth,
                            own_action: None,
                            children: Vec::new(),
                            collapsed: false,
                            is_above_base: false,
                        });
                        nodes[curr].children.push(id);
                        child_map.insert((curr, comp_os), id);
                        id
                    };
                    curr = next;
                }
                nodes[curr].own_action = Some(action_idx);
            } else {
                // Ancestor entry above a restricted base: keep in its own namespace so it
                // can never collide with a same-named child below `base`.
                let id = if let Some(&existing) = above_base_map.get(path) {
                    existing
                } else {
                    let id = nodes.len();
                    nodes.push(TreeNode {
                        parent: Some(0),
                        path: path.clone(),
                        depth: 1,
                        own_action: None,
                        children: Vec::new(),
                        collapsed: false,
                        is_above_base: true,
                    });
                    nodes[0].children.push(id);
                    above_base_map.insert(path.clone(), id);
                    id
                };
                nodes[id].own_action = Some(action_idx);
            }
        }

        let show_expanded_root = !nodes[0].children.is_empty() && nodes[0].own_action.is_some();
        let has_folders =
            show_expanded_root || nodes.iter().skip(1).any(|n| !n.children.is_empty());
        let summaries = vec![actions::ActionBucketStats::default(); nodes.len()];
        let skipped = vec![false; actions.len()];
        let mut view = Self {
            nodes,
            summaries,
            skipped,
            hidden_identical,
            visible_rows: Vec::new(),
            sel: 0,
            scroll_top: 0,
            by_size: false,
            has_folders,
            allow_skip,
        };
        view.recompute_all_summaries(actions);
        view.sort_all();
        if let Some(depth) = initial_depth {
            view.set_fold_depth(Some(depth));
        } else {
            view.rebuild_visible_rows();
        }
        view
    }

    fn is_foldable(&self, node_id: usize) -> bool {
        !self.nodes[node_id].children.is_empty()
    }

    fn shows_expanded_root_header(&self) -> bool {
        !self.nodes[0].children.is_empty() && self.nodes[0].own_action.is_some()
    }

    fn subtree_action_indices(&self, node_id: usize) -> Vec<usize> {
        let mut out = Vec::new();
        self.collect_subtree_action_indices(node_id, &mut out);
        out
    }

    fn collect_subtree_action_indices(&self, node_id: usize, out: &mut Vec<usize>) {
        let node = &self.nodes[node_id];
        if let Some(idx) = node.own_action {
            out.push(idx);
        }
        for &child in &node.children {
            self.collect_subtree_action_indices(child, out);
        }
    }

    fn recompute_node_summary(&mut self, node_id: usize, actions: &[Action]) {
        let mut stats = actions::ActionBucketStats::default();
        if let Some(idx) = self.nodes[node_id].own_action {
            if self.skipped[idx] {
                stats.add_skipped(&actions[idx]);
            } else {
                stats.add_action(&actions[idx]);
            }
        }
        for &child in &self.nodes[node_id].children {
            stats.merge(&self.summaries[child]);
        }
        self.summaries[node_id] = stats;
    }

    fn skipped_paths(&self, actions: &[Action]) -> HashSet<PathBuf> {
        actions
            .iter()
            .enumerate()
            .filter_map(|(idx, action)| self.skipped[idx].then(|| action.path().clone()))
            .collect()
    }

    fn recompute_all_summaries(&mut self, actions: &[Action]) {
        // Parent indices are always smaller than child indices in the arena.
        for id in (0..self.nodes.len()).rev() {
            self.recompute_node_summary(id, actions);
        }
    }

    fn recompute_subtree_and_ancestors(&mut self, node_id: usize, actions: &[Action]) {
        self.recompute_subtree_postorder(node_id, actions);
        let mut ancestor = self.nodes[node_id].parent;
        while let Some(id) = ancestor {
            self.recompute_node_summary(id, actions);
            ancestor = self.nodes[id].parent;
        }
    }

    fn recompute_subtree_postorder(&mut self, node_id: usize, actions: &[Action]) {
        let mut stack = vec![(node_id, false)];
        while let Some((id, visited)) = stack.pop() {
            if visited {
                self.recompute_node_summary(id, actions);
            } else {
                stack.push((id, true));
                for &child in &self.nodes[id].children {
                    stack.push((child, false));
                }
            }
        }
    }

    fn sort_all(&mut self) {
        let by_size = self.by_size;
        for id in 0..self.nodes.len() {
            if self.nodes[id].children.len() <= 1 {
                continue;
            }
            let mut children = std::mem::take(&mut self.nodes[id].children);
            children.sort_unstable_by(|&a, &b| {
                let size_order = if by_size {
                    self.summaries[b]
                        .size_bytes()
                        .cmp(&self.summaries[a].size_bytes())
                } else {
                    std::cmp::Ordering::Equal
                };
                size_order.then_with(|| self.nodes[a].path.cmp(&self.nodes[b].path))
            });
            self.nodes[id].children = children;
        }
    }

    fn rebuild_visible_rows(&mut self) {
        self.visible_rows.clear();
        let root = &self.nodes[0];
        if root.children.is_empty() {
            if root.own_action.is_some() {
                self.visible_rows.push(VisibleRow {
                    node_id: 0,
                    kind: VisibleRowKind::Leaf,
                    indent: 0,
                });
            }
            return;
        }
        if root.collapsed {
            self.visible_rows.push(VisibleRow {
                node_id: 0,
                kind: VisibleRowKind::Group,
                indent: 0,
            });
            return;
        }
        let child_indent = if self.shows_expanded_root_header() {
            self.visible_rows.push(VisibleRow {
                node_id: 0,
                kind: VisibleRowKind::Group,
                indent: 0,
            });
            self.visible_rows.push(VisibleRow {
                node_id: 0,
                kind: VisibleRowKind::DirSelf,
                indent: 1,
            });
            1
        } else {
            0
        };
        let top_children = self.nodes[0].children.clone();
        for child in top_children {
            self.push_visible_subtree(child, child_indent);
        }
    }

    fn push_visible_subtree(&mut self, node_id: usize, indent: usize) {
        if self.nodes[node_id].children.is_empty() {
            if self.nodes[node_id].own_action.is_some() {
                self.visible_rows.push(VisibleRow {
                    node_id,
                    kind: VisibleRowKind::Leaf,
                    indent,
                });
            }
            return;
        }

        self.visible_rows.push(VisibleRow {
            node_id,
            kind: VisibleRowKind::Group,
            indent,
        });
        if self.nodes[node_id].collapsed {
            return;
        }

        if self.nodes[node_id].own_action.is_some() {
            self.visible_rows.push(VisibleRow {
                node_id,
                kind: VisibleRowKind::DirSelf,
                indent: indent + 1,
            });
        }
        let children = self.nodes[node_id].children.clone();
        for child in children {
            self.push_visible_subtree(child, indent + 1);
        }
    }

    fn restore_selection(&mut self, previous: Option<VisibleRow>) {
        if self.visible_rows.is_empty() {
            self.sel = 0;
            self.scroll_top = 0;
            return;
        }
        let Some(prev) = previous else {
            self.sel = self.sel.min(self.visible_rows.len() - 1);
            self.scroll_top = self.scroll_top.min(self.sel);
            return;
        };
        if let Some(pos) = self
            .visible_rows
            .iter()
            .position(|row| row.node_id == prev.node_id && row.kind == prev.kind)
        {
            self.sel = pos;
            return;
        }
        if prev.kind == VisibleRowKind::DirSelf {
            if let Some(pos) = self
                .visible_rows
                .iter()
                .position(|row| row.node_id == prev.node_id && row.kind == VisibleRowKind::Group)
            {
                self.sel = pos;
                return;
            }
        }
        let mut cursor = self.nodes[prev.node_id].parent;
        while let Some(ancestor) = cursor {
            if let Some(pos) = self
                .visible_rows
                .iter()
                .position(|row| row.node_id == ancestor && row.kind == VisibleRowKind::Group)
            {
                self.sel = pos;
                return;
            }
            cursor = self.nodes[ancestor].parent;
        }
        self.sel = self.sel.min(self.visible_rows.len() - 1);
    }

    fn set_fold_depth(&mut self, depth: Option<usize>) {
        let previous = self.visible_rows.get(self.sel).copied();
        for node in &mut self.nodes {
            if node.children.is_empty() {
                node.collapsed = false;
            } else {
                node.collapsed = match depth {
                    None => false,
                    Some(max_depth) => node.depth >= max_depth,
                };
            }
        }
        self.rebuild_visible_rows();
        self.restore_selection(previous);
    }

    fn fold_shallower(&mut self) {
        if !self.is_foldable(0) || self.nodes[0].collapsed {
            return;
        }
        let previous = self.visible_rows.get(self.sel).copied();
        let max_expanded = self
            .visible_rows
            .iter()
            .filter(|row| row.kind == VisibleRowKind::Group && !self.nodes[row.node_id].collapsed)
            .map(|row| self.nodes[row.node_id].depth)
            .max()
            .unwrap_or(0);
        // Only collapse nodes at or deeper than `max_expanded`, preserving shallower manual folds.
        for node in &mut self.nodes {
            if !node.children.is_empty() && node.depth >= max_expanded {
                node.collapsed = true;
            }
        }
        self.rebuild_visible_rows();
        self.restore_selection(previous);
    }

    fn expand_deeper(&mut self) {
        let previous = self.visible_rows.get(self.sel).copied();
        let min_collapsed = self
            .visible_rows
            .iter()
            .filter(|row| row.kind == VisibleRowKind::Group && self.nodes[row.node_id].collapsed)
            .map(|row| self.nodes[row.node_id].depth)
            .min();
        let Some(target_depth) = min_collapsed else {
            return;
        };
        // Only expand currently visible collapsed nodes at `target_depth`, preserving all other manual folds.
        let to_expand: Vec<usize> = self
            .visible_rows
            .iter()
            .filter(|row| {
                row.kind == VisibleRowKind::Group
                    && self.nodes[row.node_id].collapsed
                    && self.nodes[row.node_id].depth == target_depth
            })
            .map(|row| row.node_id)
            .collect();
        for id in to_expand {
            self.nodes[id].collapsed = false;
        }
        self.rebuild_visible_rows();
        self.restore_selection(previous);
    }

    fn toggle_selected_fold(&mut self) {
        let Some(row) = self.visible_rows.get(self.sel).copied() else {
            return;
        };
        if row.kind != VisibleRowKind::Group || !self.is_foldable(row.node_id) {
            return;
        }
        self.nodes[row.node_id].collapsed = !self.nodes[row.node_id].collapsed;
        self.rebuild_visible_rows();
        self.restore_selection(Some(row));
    }

    fn jump_to_parent(&mut self) {
        let Some(row) = self.visible_rows.get(self.sel).copied() else {
            return;
        };
        let target_node = match row.kind {
            VisibleRowKind::DirSelf => Some(row.node_id),
            VisibleRowKind::Group | VisibleRowKind::Leaf => self.nodes[row.node_id].parent,
        };
        if let Some(parent_id) = target_node {
            if let Some(pos) = self
                .visible_rows
                .iter()
                .position(|r| r.node_id == parent_id && r.kind == VisibleRowKind::Group)
            {
                self.sel = pos;
            }
        }
    }

    fn row_is_conflict_stop(&self, row: VisibleRow, actions: &[Action]) -> bool {
        match row.kind {
            VisibleRowKind::Leaf | VisibleRowKind::DirSelf => self.nodes[row.node_id]
                .own_action
                .map(|idx| !self.skipped[idx] && actions[idx].is_conflict())
                .unwrap_or(false),
            VisibleRowKind::Group => self.summaries[row.node_id].has_conflict(),
        }
    }

    fn selected_has_conflict(&self, actions: &[Action]) -> Option<bool> {
        let row = *self.visible_rows.get(self.sel)?;
        match row.kind {
            VisibleRowKind::Leaf | VisibleRowKind::DirSelf => {
                let idx = self.nodes[row.node_id].own_action?;
                actions[idx].is_conflict().then_some(false)
            }
            VisibleRowKind::Group => self.summaries[row.node_id]
                .has_any_conflict()
                .then_some(true),
        }
    }

    fn selected_is_skipped(&self) -> bool {
        let Some(row) = self.visible_rows.get(self.sel).copied() else {
            return false;
        };
        match row.kind {
            VisibleRowKind::Leaf | VisibleRowKind::DirSelf => self.nodes[row.node_id]
                .own_action
                .map(|idx| self.skipped[idx])
                .unwrap_or(false),
            VisibleRowKind::Group => self.summaries[row.node_id].is_all_skipped(),
        }
    }

    fn next_conflict_row(&self, actions: &[Action], step: isize) -> Option<usize> {
        if self.visible_rows.is_empty() {
            return None;
        }
        let len = self.visible_rows.len() as isize;
        let mut idx = self.sel as isize;
        for _ in 0..self.visible_rows.len() {
            idx = (idx + step).rem_euclid(len);
            if self.row_is_conflict_stop(self.visible_rows[idx as usize], actions) {
                return Some(idx as usize);
            }
        }
        None
    }

    fn node_display_name(&self, node_id: usize, indent: usize, trailing_slash: bool) -> String {
        let node = &self.nodes[node_id];
        if node_id == 0 {
            return if node.path.as_os_str().is_empty() {
                "./".to_string()
            } else if trailing_slash {
                format!("{}/", actions::show_path(&node.path))
            } else {
                actions::show_path(&node.path)
            };
        }
        let base_name = if indent == 0 || node.is_above_base {
            actions::show_path(&node.path)
        } else {
            let leaf = node
                .path
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| node.path.clone());
            actions::show_path(&leaf)
        };
        if trailing_slash {
            format!("{base_name}/")
        } else {
            base_name
        }
    }

    fn render_row(&self, row: VisibleRow, actions: &[Action]) -> String {
        let pad = "  ".repeat(row.indent);
        match row.kind {
            VisibleRowKind::Group => {
                let marker = if self.nodes[row.node_id].collapsed {
                    "▸"
                } else {
                    "▾"
                };
                let name = self.node_display_name(row.node_id, row.indent, true);
                let label = format!("{pad}{marker} {name}");
                self.summaries[row.node_id].format_summary_row(&label)
            }
            VisibleRowKind::Leaf => {
                let idx = self.nodes[row.node_id].own_action.unwrap();
                let name = self.node_display_name(row.node_id, row.indent, false);
                let leaf_pad = if self.has_folders || self.nodes[0].collapsed {
                    format!("{pad}  ")
                } else {
                    String::new()
                };
                let label = format!("{leaf_pad}{name}");
                if self.skipped[idx] {
                    actions::format_skipped_action_with_label(&actions[idx], &label)
                } else {
                    actions::format_action_with_label(&actions[idx], &label)
                }
            }
            VisibleRowKind::DirSelf => {
                let idx = self.nodes[row.node_id].own_action.unwrap();
                let label = format!("{pad}  . (directory)");
                if self.skipped[idx] {
                    actions::format_skipped_action_with_label(&actions[idx], &label)
                } else {
                    actions::format_action_with_label(&actions[idx], &label)
                }
            }
        }
    }

    fn render_indexed_line(&self, idx: usize, actions: &[Action]) -> String {
        format!(
            "{} {}",
            (if self.sel == idx { ">" } else { " " }).cyan(),
            self.render_row(self.visible_rows[idx], actions)
        )
    }

    fn row_physical_height(&self, idx: usize, actions: &[Action], width: u16) -> usize {
        wrapped_rows(&self.render_indexed_line(idx, actions), width)
    }

    fn unresolved_conflicts(&self) -> usize {
        self.summaries[0].unresolved_conflicts()
    }

    fn compute_viewport(
        &mut self,
        actions: &[Action],
        width: u16,
        capacity: usize,
    ) -> (usize, usize) {
        let len = self.visible_rows.len();
        if len == 0 {
            self.scroll_top = 0;
            return (0, 0);
        }
        self.scroll_top = self.scroll_top.min(self.sel);

        let sel_height = self
            .row_physical_height(self.sel, actions, width)
            .min(capacity);
        if sel_height >= capacity {
            self.scroll_top = self.sel;
            return (self.sel, self.sel + 1);
        }

        let mut used = sel_height;
        let mut start = self.sel;
        while start > self.scroll_top {
            let candidate = start - 1;
            let h = self.row_physical_height(candidate, actions, width);
            if used + h > capacity {
                break;
            }
            used += h;
            start = candidate;
        }
        self.scroll_top = start;

        let mut end = self.sel + 1;
        while end < len {
            let h = self.row_physical_height(end, actions, width);
            if used + h > capacity {
                break;
            }
            used += h;
            end += 1;
        }

        (start, end)
    }

    fn viewport_end_from(
        &self,
        start: usize,
        actions: &[Action],
        width: u16,
        capacity: usize,
    ) -> usize {
        let len = self.visible_rows.len();
        if start >= len {
            return len;
        }
        let mut used = self
            .row_physical_height(start, actions, width)
            .min(capacity);
        let mut end = start + 1;
        while end < len {
            let h = self.row_physical_height(end, actions, width);
            if used + h > capacity {
                break;
            }
            used += h;
            end += 1;
        }
        end
    }

    fn viewport_start_before(
        &self,
        exclusive_end: usize,
        actions: &[Action],
        width: u16,
        capacity: usize,
    ) -> usize {
        if exclusive_end == 0 {
            return 0;
        }
        let mut used = 0usize;
        let mut start = exclusive_end - 1;
        loop {
            let h = self.row_physical_height(start, actions, width);
            if used > 0 && used + h > capacity {
                start += 1;
                break;
            }
            used += h;
            if start == 0 {
                break;
            }
            start -= 1;
        }
        start
    }

    fn page_selection_by_height(
        &mut self,
        actions: &[Action],
        width: u16,
        capacity: usize,
        step: isize,
    ) {
        let len = self.visible_rows.len();
        if len <= 1 {
            return;
        }
        let (start, end) = self.compute_viewport(actions, width, capacity);
        let row_offset = self.sel.saturating_sub(start);
        let new_start = if step > 0 {
            if end < len {
                end
            } else {
                0
            }
        } else if start > 0 {
            self.viewport_start_before(start, actions, width, capacity)
        } else {
            self.viewport_start_before(len, actions, width, capacity)
        };
        let new_end = self.viewport_end_from(new_start, actions, width, capacity);
        self.scroll_top = new_start;
        self.sel = (new_start + row_offset).min(new_end.saturating_sub(1));
    }

    /// Render the complete frame bounded to `terminal_height.saturating_sub(1).max(1)`
    /// physical terminal rows so neither headers nor oversized rows can scroll the display.
    /// On a 1-row terminal, the single line is kept under `width` cells and written without
    /// a trailing newline so it stays visible instead of scrolling off-screen.
    /// Returns `(lines, total_physical_height, item_capacity)`.
    fn render_frame(
        &mut self,
        actions: &[Action],
        width: u16,
        terminal_height: u16,
    ) -> (Vec<String>, usize, usize) {
        let single_row_terminal = terminal_height <= 1;
        let total_budget = usize::from(terminal_height).saturating_sub(1).max(1);
        let effective_width = if single_row_terminal && width > 1 {
            width - 1
        } else {
            width
        };
        let help_raw = self.render_help(actions);
        let details_raw = self.render_details(actions);
        let help_natural = wrapped_rows(&help_raw, effective_width);
        let details_natural = wrapped_rows(&details_raw, effective_width);

        let (help_cap, details_cap) = if total_budget <= 1 {
            (0, 0)
        } else if total_budget == 2 {
            (1, 0)
        } else {
            let header_budget = total_budget - 1;
            if help_natural + details_natural <= header_budget {
                (help_natural, details_natural)
            } else {
                let half = (header_budget / 2).max(1);
                let help_cap = help_natural.min(half);
                let details_cap = details_natural.min((header_budget - help_cap).max(1));
                (help_cap, details_cap)
            }
        };

        let mut lines = Vec::new();
        let mut used_rows = 0usize;
        if help_cap > 0 {
            let help = fit_to_rows(&help_raw, effective_width, help_cap);
            used_rows += wrapped_rows(&help, effective_width);
            lines.push(help);
        }
        if details_cap > 0 {
            let details = fit_to_rows(&details_raw, effective_width, details_cap);
            used_rows += wrapped_rows(&details, effective_width);
            lines.push(details);
        }

        let item_capacity = total_budget.saturating_sub(used_rows).max(1);
        let (start, end) = self.compute_viewport(actions, effective_width, item_capacity);
        let mut remaining = item_capacity;
        for idx in start..end {
            if remaining == 0 {
                break;
            }
            let raw = self.render_indexed_line(idx, actions);
            let fitted = fit_to_rows(&raw, effective_width, remaining);
            let rows = wrapped_rows(&fitted, effective_width);
            used_rows += rows;
            remaining = remaining.saturating_sub(rows);
            lines.push(fitted);
        }

        (lines, used_rows, item_capacity)
    }

    fn render_details(&self, actions: &[Action]) -> String {
        let row = self.visible_rows[self.sel];
        match row.kind {
            VisibleRowKind::Group => {
                let node = &self.nodes[row.node_id];
                let full_path = if node.path.as_os_str().is_empty() {
                    "./".to_string()
                } else {
                    format!("{}/", actions::show_path(&node.path))
                };
                self.summaries[row.node_id].format_summary_details(&full_path)
            }
            VisibleRowKind::Leaf => {
                let idx = self.nodes[row.node_id].own_action.unwrap();
                let details = actions::details(&actions[idx]);
                let base = if row.indent > 0 {
                    format!(
                        "{}  |  {}",
                        actions::show_path(actions[idx].path()),
                        details
                    )
                } else {
                    details
                };
                if self.skipped[idx] {
                    format!("[skipped] {base}")
                } else {
                    base
                }
            }
            VisibleRowKind::DirSelf => {
                let idx = self.nodes[row.node_id].own_action.unwrap();
                let base = format!(
                    "{} (directory)  |  {}",
                    actions::show_path(actions[idx].path()),
                    actions::details(&actions[idx])
                );
                if self.skipped[idx] {
                    format!("[skipped] {base}")
                } else {
                    base
                }
            }
        }
    }

    fn render_help(&self, actions: &[Action]) -> String {
        let num_conflicts = self.unresolved_conflicts();
        let fold_help = if self.is_foldable(0) {
            ", Enter/Space = fold, -/+/e = depth"
        } else {
            ""
        };
        let skip_help = if !self.allow_skip {
            ""
        } else if self.selected_is_skipped() {
            ", x = unskip"
        } else {
            ", x = skip"
        };
        let conflict_help = match self.selected_has_conflict(actions) {
            Some(true) => {
                ", left/l = update all local, right/r = update all remote, c = keep all conflicts"
            }
            Some(false) => ", left/l = update local, right/r = update remote, c = keep conflict",
            None => "",
        };
        format!(
            "{}{}{}, s = sort ({}), Shift+Up/Shift+Down = page, n/a = abort, f = force{} [{}]",
            if num_conflicts == 0 {
                "y/g = proceed".bright_green()
            } else {
                "Tab/S-Tab = next/previous conflict".bright_yellow()
            },
            fold_help,
            skip_help,
            if self.by_size {
                "size, largest first"
            } else {
                "name"
            },
            conflict_help,
            num_conflicts
        )
    }

    fn toggle_skip(&mut self, actions: &[Action]) -> Option<usize> {
        if !self.allow_skip {
            return None;
        }
        let row = self.visible_rows[self.sel];
        let indices = match row.kind {
            VisibleRowKind::Group => self.subtree_action_indices(row.node_id),
            VisibleRowKind::Leaf | VisibleRowKind::DirSelf => {
                self.nodes[row.node_id].own_action.into_iter().collect()
            }
        };
        if indices.is_empty() {
            return None;
        }
        let mark_skipped = indices.iter().any(|&idx| !self.skipped[idx]);
        for idx in indices {
            self.skipped[idx] = mark_skipped;
        }
        if row.kind == VisibleRowKind::Group && !self.hidden_identical.is_empty() {
            let node = &self.nodes[row.node_id];
            for &hidden_idx in &self.hidden_identical {
                let in_subtree = if row.node_id == 0 {
                    true
                } else if node.is_above_base {
                    actions[hidden_idx].path() == &node.path
                } else {
                    actions[hidden_idx].path().starts_with(&node.path)
                };
                if in_subtree {
                    self.skipped[hidden_idx] = mark_skipped;
                }
            }
        }
        Some(row.node_id)
    }

    fn apply_resolution(
        &mut self,
        actions: &mut [Action],
        resolution: Resolution,
    ) -> Option<usize> {
        let row = self.visible_rows[self.sel];
        let indices = match row.kind {
            VisibleRowKind::Group => self.subtree_action_indices(row.node_id),
            VisibleRowKind::Leaf | VisibleRowKind::DirSelf => {
                self.nodes[row.node_id].own_action.into_iter().collect()
            }
        };
        let mut changed = false;
        for idx in indices {
            if actions[idx].is_conflict() {
                self.skipped[idx] = false;
                actions[idx] = resolve_action(&actions[idx], resolution);
                changed = true;
            }
        }
        changed.then_some(row.node_id)
    }

    fn reset_conflicts(&mut self, actions: &mut [Action]) -> Option<usize> {
        let row = self.visible_rows[self.sel];
        let indices = match row.kind {
            VisibleRowKind::Group => self.subtree_action_indices(row.node_id),
            VisibleRowKind::Leaf | VisibleRowKind::DirSelf => {
                self.nodes[row.node_id].own_action.into_iter().collect()
            }
        };
        let mut changed = false;
        for idx in indices {
            if let Action::ResolvedLocal((lc, rc), _) | Action::ResolvedRemote((lc, rc), _) =
                &actions[idx]
            {
                self.skipped[idx] = false;
                actions[idx] = Action::Conflict(lc.clone(), rc.clone());
                changed = true;
            } else if self.skipped[idx] && actions[idx].is_unresolved_conflict() {
                self.skipped[idx] = false;
                changed = true;
            }
        }
        changed.then_some(row.node_id)
    }

    fn handle_key(
        &mut self,
        key: InteractiveKey,
        actions: &mut [Action],
        width: u16,
        capacity: usize,
    ) -> Option<AllResolution> {
        let num_conflicts = self.unresolved_conflicts();
        match key {
            InteractiveKey::Char('s') => {
                let previous = self.visible_rows.get(self.sel).copied();
                self.by_size = !self.by_size;
                self.sort_all();
                self.rebuild_visible_rows();
                self.restore_selection(previous);
            }
            InteractiveKey::ArrowDown | InteractiveKey::Char('j') => {
                self.sel = (self.sel + 1) % self.visible_rows.len();
            }
            InteractiveKey::ArrowUp | InteractiveKey::Char('k') => {
                self.sel = (self.sel + self.visible_rows.len() - 1) % self.visible_rows.len();
            }
            InteractiveKey::Tab => {
                if let Some(next) = self.next_conflict_row(actions, 1) {
                    self.sel = next;
                }
            }
            InteractiveKey::BackTab => {
                if let Some(previous) = self.next_conflict_row(actions, -1) {
                    self.sel = previous;
                }
            }
            InteractiveKey::Enter | InteractiveKey::Char(' ') => {
                self.toggle_selected_fold();
            }
            InteractiveKey::Backspace => {
                self.jump_to_parent();
            }
            InteractiveKey::Char('-') => {
                self.fold_shallower();
            }
            InteractiveKey::Char('+') | InteractiveKey::Char('=') => {
                self.expand_deeper();
            }
            InteractiveKey::Char('e') => {
                self.set_fold_depth(None);
            }
            InteractiveKey::Char(ch @ '0'..='9') => {
                let depth = (ch as u8 - b'0') as usize;
                self.set_fold_depth(Some(depth));
            }
            InteractiveKey::Char('x') => {
                if let Some(node_id) = self.toggle_skip(actions) {
                    self.sel = (self.sel + 1) % self.visible_rows.len();
                    let target = self.visible_rows.get(self.sel).copied();
                    self.recompute_subtree_and_ancestors(node_id, actions);
                    if self.by_size {
                        self.sort_all();
                    }
                    self.rebuild_visible_rows();
                    self.restore_selection(target);
                }
            }
            InteractiveKey::ArrowLeft | InteractiveKey::Char('l') => {
                let changed_node = self.apply_resolution(actions, Resolution::Local);
                self.sel = (self.sel + 1) % self.visible_rows.len();
                if let Some(node_id) = changed_node {
                    let target = self.visible_rows.get(self.sel).copied();
                    self.recompute_subtree_and_ancestors(node_id, actions);
                    if self.by_size {
                        self.sort_all();
                    }
                    self.rebuild_visible_rows();
                    self.restore_selection(target);
                }
            }
            InteractiveKey::ArrowRight | InteractiveKey::Char('r') => {
                let changed_node = self.apply_resolution(actions, Resolution::Remote);
                self.sel = (self.sel + 1) % self.visible_rows.len();
                if let Some(node_id) = changed_node {
                    let target = self.visible_rows.get(self.sel).copied();
                    self.recompute_subtree_and_ancestors(node_id, actions);
                    if self.by_size {
                        self.sort_all();
                    }
                    self.rebuild_visible_rows();
                    self.restore_selection(target);
                }
            }
            InteractiveKey::Char('c') => {
                let changed_node = self.reset_conflicts(actions);
                self.sel = (self.sel + 1) % self.visible_rows.len();
                if let Some(node_id) = changed_node {
                    let target = self.visible_rows.get(self.sel).copied();
                    self.recompute_subtree_and_ancestors(node_id, actions);
                    if self.by_size {
                        self.sort_all();
                    }
                    self.rebuild_visible_rows();
                    self.restore_selection(target);
                }
            }
            InteractiveKey::ShiftUp => {
                self.page_selection_by_height(actions, width, capacity, -1);
            }
            InteractiveKey::ShiftDown => {
                self.page_selection_by_height(actions, width, capacity, 1);
            }
            InteractiveKey::Char('y') | InteractiveKey::Char('g') if num_conflicts == 0 => {
                return Some(AllResolution::Proceed);
            }
            InteractiveKey::Escape | InteractiveKey::Char('a') | InteractiveKey::Char('n') => {
                return Some(AllResolution::Abort);
            }
            InteractiveKey::CtrlC => {
                return Some(AllResolution::Interrupted);
            }
            InteractiveKey::Char('f') => {
                return Some(AllResolution::Force);
            }
            _ => {}
        }
        None
    }
}

fn wrapped_rows(text: &str, width: u16) -> usize {
    let cols = usize::from(width).max(1);
    let plain = console::strip_ansi_codes(text);
    let mut rows = 1usize;
    let mut col = 0usize;
    let mut buf = [0u8; 4];
    for ch in plain.chars() {
        let w = console::measure_text_width(ch.encode_utf8(&mut buf));
        if w == 0 {
            continue;
        }
        if col > 0 && col + w > cols {
            rows += 1;
            col = 0;
        }
        col += w;
    }
    rows
}

fn fit_to_rows(text: &str, width: u16, max_rows: usize) -> String {
    let max_rows = max_rows.max(1);
    if wrapped_rows(text, width) <= max_rows {
        return text.to_string();
    }
    let cols = usize::from(width).max(1);
    let tail = if cols >= 3 { "..." } else { "" };
    let mut cap = cols.saturating_mul(max_rows);
    loop {
        let candidate = console::truncate_str(text, cap, tail);
        if wrapped_rows(&candidate, width) <= max_rows || cap == 0 {
            return candidate.into_owned();
        }
        cap -= 1;
    }
}

const SYNC_OUTPUT_START: &str = "\x1b[?2026h";
const SYNC_OUTPUT_END: &str = "\x1b[?2026l";

/// Build a single atomic terminal update that moves over the previous frame and
/// draws the new frame inside DEC Mode 2026 synchronized output, avoiding flicker.
fn build_frame_update(
    prev_height: usize,
    prev_single_row: bool,
    lines: &[String],
    single_row: bool,
) -> String {
    let mut buf = String::new();
    buf.push_str(SYNC_OUTPUT_START);
    if prev_height > 0 {
        if prev_single_row {
            buf.push('\r');
        } else {
            use std::fmt::Write;
            let _ = write!(buf, "\r\x1b[{prev_height}A");
        }
        buf.push_str("\x1b[J");
    }
    if single_row {
        if let Some(line) = lines.first() {
            buf.push_str(line);
        }
    } else {
        for line in lines {
            buf.push_str(line);
            buf.push('\n');
        }
    }
    buf.push_str(SYNC_OUTPUT_END);
    buf
}

fn build_frame_clear(prev_height: usize, prev_single_row: bool) -> String {
    let mut buf = String::new();
    buf.push_str(SYNC_OUTPUT_START);
    if prev_height > 0 {
        if prev_single_row {
            buf.push_str("\r\x1b[2K");
        } else {
            use std::fmt::Write;
            let _ = write!(buf, "\r\x1b[{prev_height}A\x1b[J");
        }
    }
    buf.push_str(SYNC_OUTPUT_END);
    buf
}

pub fn resolve_interactive(
    actions: &mut Actions,
    verbose: bool,
    initial_depth: Option<usize>,
    base: &Path,
    allow_skip: bool,
) -> Result<(AllResolution, HashSet<PathBuf>)> {
    use console::Term;
    let term = Term::buffered_stderr();
    let mut cursor_restore = CursorRestore::new(&term);

    assert!(!actions.is_empty());

    let mut view = InteractiveView::new(actions, verbose, initial_depth, base, allow_skip);
    assert!(!view.visible_rows.is_empty());

    term.hide_cursor()?;
    let mut prev_height = 0usize;
    let mut prev_single_row = false;

    let clear_and_restore = |term: &Term,
                             cursor_restore: &mut CursorRestore<'_>,
                             height: usize,
                             single_row: bool|
     -> Result<()> {
        let clear = build_frame_clear(height, single_row);
        term.write_str(&clear)?;
        term.show_cursor()?;
        term.flush()?;
        cursor_restore.disarm();
        Ok(())
    };

    let resolution = loop {
        let (terminal_height, width) = term.size();
        let single_row = terminal_height <= 1;
        let (lines, rendered_height, capacity) = view.render_frame(actions, width, terminal_height);
        let update = build_frame_update(prev_height, prev_single_row, &lines, single_row);
        term.write_str(&update)?;
        term.flush()?;
        prev_height = rendered_height;
        prev_single_row = single_row;

        let key = match read_interactive_key(&term) {
            Ok(key) => key,
            Err(error) => {
                let _ = clear_and_restore(&term, &mut cursor_restore, prev_height, prev_single_row);
                return Err(error);
            }
        };
        if let Some(resolution) = view.handle_key(key, actions, width, capacity) {
            break resolution;
        }
    };

    clear_and_restore(&term, &mut cursor_restore, prev_height, prev_single_row)?;

    let skipped = if matches!(resolution, AllResolution::Proceed | AllResolution::Force) {
        view.skipped_paths(actions)
    } else {
        HashSet::new()
    };
    Ok((resolution, skipped))
}

struct CursorRestore<'a> {
    term: &'a console::Term,
    active: bool,
}

impl<'a> CursorRestore<'a> {
    fn new(term: &'a console::Term) -> Self {
        Self { term, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for CursorRestore<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self.term.write_str(SYNC_OUTPUT_END);
            let _ = self.term.show_cursor();
            let _ = self.term.flush();
        }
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
    Enter,
    Backspace,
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
        b'\r' | b'\n' => InteractiveKey::Enter,
        b'\x7f' | b'\x08' => InteractiveKey::Backspace,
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
        let none = HashSet::new();
        keep_directories_of_resolved_entries(&mut actions, &none);
        assert!(matches!(&actions[0], Action::Local(Change::Added(e)) if e.is_dir()));
        assert!(matches!(&actions[1], Action::ResolvedLocal(_, Change::Added(e)) if e.is_dir()));
        assert!(matches!(&actions[3], Action::Remote(Change::Removed(_))));
        assert!(matches!(&actions[4], Action::Remote(Change::Removed(_))));

        // Skipping the resolved child or an ancestor suppresses restoration.
        let mut actions = plan(resolve_action(
            &conflict("tree/sub/file"),
            Resolution::Local,
        ));
        let skipped_child: HashSet<PathBuf> =
            vec![PathBuf::from("tree/sub/file")].into_iter().collect();
        keep_directories_of_resolved_entries(&mut actions, &skipped_child);
        assert!(matches!(&actions[0], Action::Remote(Change::Removed(_))));
        assert!(matches!(
            &actions[1],
            Action::ResolvedRemote(_, Change::Removed(_))
        ));

        // Neither a removal nor an unresolved conflict restores anything.
        for child in [
            resolve_action(&conflict("tree/sub/file"), Resolution::Remote),
            conflict("tree/sub/file"),
        ] {
            let mut actions = plan(child);
            keep_directories_of_resolved_entries(&mut actions, &none);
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
                    let none = HashSet::new();
                    assert!(keep_directories_of_resolved_entries(&mut actions, &none));
                    match (&actions[0], reversed) {
                        (Action::Remote(change) | Action::ResolvedRemote(_, change), false)
                        | (Action::Local(change) | Action::ResolvedLocal(_, change), true) => {
                            assert!(restores(change));
                        }
                        (action, _) => panic!("unexpected {}", action),
                    }
                    assert!(!keep_directories_of_resolved_entries(&mut actions, &none));
                }

                // Accepting the removal of the file accepts the replacement, too.
                actions[1] = resolve_action(&child, Resolution::Local);
                assert!(!keep_directories_of_resolved_entries(
                    &mut actions,
                    &HashSet::new()
                ));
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

        let none = HashSet::new();
        let mut actions = plan(true);
        assert!(!keep_directories_of_resolved_entries(&mut actions, &none));
        assert!(matches!(&actions[0], Action::Local(_)));
        assert!(actions[1].is_unresolved_conflict());

        let mut actions = plan(false);
        assert!(keep_directories_of_resolved_entries(&mut actions, &none));
        assert!(matches!(&actions[0], Action::Remote(_)));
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
    fn next_conflict_row_returns_none_without_conflicts() {
        let actions = vec![
            Action::Remote(Change::Added(entry("first.txt", 1))),
            Action::Remote(Change::Added(entry("second.txt", 2))),
        ];
        let view = InteractiveView::new(&actions, false, None, Path::new(""), true);

        assert_eq!(view.next_conflict_row(&actions, 1), None);
        assert_eq!(view.next_conflict_row(&actions, -1), None);
    }

    #[test]
    fn next_conflict_row_wraps_between_conflicts() {
        let actions = vec![
            Action::Remote(Change::Added(entry("first.txt", 1))),
            Action::Conflict(
                Change::Added(entry("second.txt", 2)),
                Change::Added(entry("second.txt", 3)),
            ),
            Action::Remote(Change::Added(entry("third.txt", 4))),
        ];
        let mut view = InteractiveView::new(&actions, false, None, Path::new(""), true);

        assert_eq!(view.next_conflict_row(&actions, 1), Some(1));
        view.sel = 2;
        assert_eq!(view.next_conflict_row(&actions, 1), Some(1));
        view.sel = 0;
        assert_eq!(view.next_conflict_row(&actions, -1), Some(1));
    }

    #[test]
    fn interactive_tree_folds_navigates_sorts_and_bulk_resolves() {
        let file =
            |p: &str, sz: u64, c: u32| DirEntryWithMeta::test_file_with_size(p.into(), sz, c);
        let mut actions = vec![
            Action::Remote(Change::Added(file("Notes/todo.md", 1024, 1))),
            Action::Conflict(
                Change::Added(file("Projects/iPad/src/a.rs", 2048, 2)),
                Change::Added(file("Projects/iPad/src/a.rs", 1024, 3)),
            ),
            Action::Conflict(
                Change::Added(file("Projects/iPad/src/b.rs", 4096, 4)),
                Change::Added(file("Projects/iPad/src/b.rs", 512, 5)),
            ),
            Action::Local(Change::Added(file("Projects/Mac/c.rs", 512, 6))),
        ];

        // Initial depth 1 starts with top-level directories collapsed: Notes/ and Projects/.
        let mut view = InteractiveView::new(&actions, false, Some(1), Path::new(""), true);
        assert_eq!(view.visible_rows.len(), 2);
        let r0 = strip_ansi(&view.render_row(view.visible_rows[0], &actions));
        let r1 = strip_ansi(&view.render_row(view.visible_rows[1], &actions));
        assert!(r0.contains("▸ Notes/ (1 change: 1 +)"), "{}", r0);
        assert!(
            r1.contains("* <===> *") && r1.contains("▸ Projects/ (3 changes: 1 <--; 1 +, 2 !)"),
            "{}",
            r1
        );

        // Tab jumps directly from Notes/ to the collapsed Projects/ folder containing conflicts.
        assert_eq!(view.sel, 0);
        assert_eq!(
            view.handle_key(InteractiveKey::Tab, &mut actions, 120, 20),
            None
        );
        assert_eq!(view.sel, 1);

        // Space expands Projects/, revealing Mac/ and iPad/ (still collapsed at depth 2).
        view.handle_key(InteractiveKey::Char(' '), &mut actions, 120, 20);
        assert_eq!(view.visible_rows.len(), 4);
        assert_eq!(view.sel, 1);
        let sub_mac = strip_ansi(&view.render_row(view.visible_rows[2], &actions));
        let sub_ipad = strip_ansi(&view.render_row(view.visible_rows[3], &actions));
        assert!(sub_mac.contains("▸ Mac/"), "{}", sub_mac);
        assert!(sub_ipad.contains("▸ iPad/"), "{}", sub_ipad);

        // Sorting by size moves Projects/ (6.5 KiB) ahead of Notes/ (1 KiB) and iPad/ ahead of Mac/,
        // keeping Projects/ selected.
        view.handle_key(InteractiveKey::Char('s'), &mut actions, 120, 20);
        assert_eq!(view.sel, 0);
        let top_after_sort = strip_ansi(&view.render_row(view.visible_rows[0], &actions));
        assert!(top_after_sort.contains("▾ Projects/"), "{}", top_after_sort);
        let first_child = strip_ansi(&view.render_row(view.visible_rows[1], &actions));
        assert!(first_child.contains("▸ iPad/"), "{}", first_child);

        // Tab from expanded Projects/ skips expanded headers and lands on collapsed iPad/.
        view.handle_key(InteractiveKey::Tab, &mut actions, 120, 20);
        assert_eq!(view.sel, 1);

        // Cannot proceed with y while unresolved conflicts remain.
        assert_eq!(
            view.handle_key(InteractiveKey::Char('y'), &mut actions, 120, 20),
            None
        );

        // Bulk 'r' on collapsed iPad/ resolves both conflicts inside iPad/ to Remote,
        // without touching Mac/c.rs or Notes/todo.md.
        view.handle_key(InteractiveKey::Char('r'), &mut actions, 120, 20);
        assert_eq!(num_unresolved_conflicts(actions.iter()), 0);
        assert!(matches!(actions[1], Action::ResolvedRemote(_, _)));
        assert!(matches!(actions[2], Action::ResolvedRemote(_, _)));
        assert!(matches!(actions[3], Action::Local(_)));
        assert!(matches!(actions[0], Action::Remote(_)));

        // Bulk 'c' on Projects/ resets both resolved conflicts back to unresolved conflicts.
        view.sel = 0;
        view.handle_key(InteractiveKey::Char('c'), &mut actions, 120, 20);
        assert_eq!(num_unresolved_conflicts(actions.iter()), 2);
        assert!(actions[1].is_unresolved_conflict());
        assert!(actions[2].is_unresolved_conflict());

        // 'e' expands everything, Backspace jumps from a leaf to its parent dir, and '-' folds shallower.
        view.handle_key(InteractiveKey::Char('e'), &mut actions, 120, 20);
        assert!(view.visible_rows.len() > 6);
        // Tab from expanded Projects/ stops on expanded conflicting directories (iPad/, src/)
        // before landing on the first conflicting file leaf (b.rs under size sort).
        view.sel = 0;
        view.handle_key(InteractiveKey::Tab, &mut actions, 120, 20);
        let ipad_row = strip_ansi(&view.render_row(view.visible_rows[view.sel], &actions));
        assert!(ipad_row.contains("▾ iPad/"), "{}", ipad_row);
        view.handle_key(InteractiveKey::Tab, &mut actions, 120, 20);
        let src_row = strip_ansi(&view.render_row(view.visible_rows[view.sel], &actions));
        assert!(src_row.contains("▾ src/"), "{}", src_row);
        view.handle_key(InteractiveKey::Tab, &mut actions, 120, 20);
        let leaf_row = strip_ansi(&view.render_row(view.visible_rows[view.sel], &actions));
        assert!(leaf_row.contains("b.rs"), "{}", leaf_row);
        let leaf_details = strip_ansi(&view.render_details(&actions));
        assert!(
            leaf_details.contains("Projects/iPad/src/b.rs"),
            "{}",
            leaf_details
        );

        // Backspace jumps from b.rs to src/.
        view.handle_key(InteractiveKey::Backspace, &mut actions, 120, 20);
        let parent_row = strip_ansi(&view.render_row(view.visible_rows[view.sel], &actions));
        assert!(parent_row.contains("▾ src/"), "{}", parent_row);

        // Pressing '0' collapses the whole tree to a single root summary row; '+' expands one level.
        view.handle_key(InteractiveKey::Char('0'), &mut actions, 120, 20);
        assert_eq!(view.visible_rows.len(), 1);
        let root_row = strip_ansi(&view.render_row(view.visible_rows[0], &actions));
        assert!(root_row.contains("▸ ./ (4 changes"), "{}", root_row);
        view.handle_key(InteractiveKey::Char('+'), &mut actions, 120, 20);
        assert_eq!(view.visible_rows.len(), 2);

        // Bulk resolve everything from depth 0 and proceed with 'y'.
        view.handle_key(InteractiveKey::Char('0'), &mut actions, 120, 20);
        view.handle_key(InteractiveKey::Char('l'), &mut actions, 120, 20);
        assert_eq!(num_unresolved_conflicts(actions.iter()), 0);
        assert_eq!(
            view.handle_key(InteractiveKey::Char('y'), &mut actions, 120, 20),
            Some(AllResolution::Proceed)
        );
    }

    #[test]
    fn expanded_conflicting_directory_exposes_dir_self_for_independent_resolution() {
        let dir = DirEntryWithMeta::test_dir("tree".into());
        let file_a = entry("tree/a.txt", 1);
        let file_b = entry("tree/a.txt", 2);
        let mut actions = vec![
            Action::Conflict(
                Change::Modified(dir.clone(), dir.clone()),
                Change::Removed(dir),
            ),
            Action::Conflict(Change::Added(file_a), Change::Added(file_b)),
        ];

        let mut view = InteractiveView::new(&actions, false, None, Path::new(""), true);
        // Rows: ▾ tree/, . (directory), a.txt
        assert_eq!(view.visible_rows.len(), 3);
        let dir_self = strip_ansi(&view.render_row(view.visible_rows[1], &actions));
        assert!(dir_self.contains(". (directory)"), "{}", dir_self);

        // Tab from ▾ tree/ lands on . (directory), resolve it to Remote, then resolve a.txt to Local.
        view.handle_key(InteractiveKey::Tab, &mut actions, 120, 20);
        assert_eq!(view.sel, 1);
        view.handle_key(InteractiveKey::Char('r'), &mut actions, 120, 20);
        assert!(matches!(actions[0], Action::ResolvedRemote(_, _)));
        assert!(actions[1].is_unresolved_conflict());
        assert_eq!(view.sel, 2);
        view.handle_key(InteractiveKey::Char('l'), &mut actions, 120, 20);
        assert!(matches!(actions[1], Action::ResolvedLocal(_, _)));
        assert_eq!(num_unresolved_conflicts(actions.iter()), 0);
    }

    #[test]
    fn incremental_folding_preserves_unrelated_manual_folds() {
        let mut actions = vec![
            Action::Remote(Change::Added(entry("A/x.txt", 1))),
            Action::Remote(Change::Added(entry("B/C/D/y.txt", 2))),
        ];
        let mut view = InteractiveView::new(&actions, false, None, Path::new(""), true);
        // Collapse A/ manually while B/C/D/ remains fully expanded.
        view.sel = 0;
        view.handle_key(InteractiveKey::Char(' '), &mut actions, 120, 20);
        let rows = |v: &InteractiveView, actions: &[Action]| -> Vec<String> {
            v.visible_rows
                .iter()
                .map(|&r| strip_ansi(&v.render_row(r, actions)))
                .collect()
        };
        let initial = rows(&view, &actions);
        assert!(initial[0].contains("▸ A/"), "{:?}", initial);
        assert!(initial.iter().any(|r| r.contains("▾ D/")), "{:?}", initial);

        // Pressing '-' collapses D/ without expanding A/.
        view.handle_key(InteractiveKey::Char('-'), &mut actions, 120, 20);
        let after_minus = rows(&view, &actions);
        assert!(after_minus[0].contains("▸ A/"), "{:?}", after_minus);
        assert!(
            after_minus.iter().any(|r| r.contains("▸ D/")),
            "{:?}",
            after_minus
        );
        assert!(
            after_minus.iter().any(|r| r.contains("▾ C/")),
            "{:?}",
            after_minus
        );

        // From the same mixed state (A/ collapsed, B/C/D/ expanded), pressing '+' expands A/
        // without collapsing B/C/D/.
        let mut view2 = InteractiveView::new(&actions, false, None, Path::new(""), true);
        view2.sel = 0;
        view2.handle_key(InteractiveKey::Char(' '), &mut actions, 120, 20);
        view2.handle_key(InteractiveKey::Char('+'), &mut actions, 120, 20);
        let after_plus = rows(&view2, &actions);
        assert!(after_plus[0].contains("▾ A/"), "{:?}", after_plus);
        assert!(
            after_plus.iter().any(|r| r.contains("▾ D/")),
            "{:?}",
            after_plus
        );
        assert!(
            after_plus.iter().any(|r| r.contains("y.txt")),
            "{:?}",
            after_plus
        );
    }

    #[test]
    fn restricted_directory_root_with_own_conflict_keeps_group_controls() {
        let dir = DirEntryWithMeta::test_dir("tree".into());
        let mut actions = vec![
            Action::Conflict(
                Change::Modified(dir.clone(), dir.clone()),
                Change::Removed(dir),
            ),
            Action::Conflict(
                Change::Added(entry("tree/file.txt", 1)),
                Change::Added(entry("tree/file.txt", 2)),
            ),
        ];
        let mut view = InteractiveView::new(&actions, false, None, Path::new("tree"), true);
        // Expanded restricted root exposes ▾ tree/, . (directory), and file.txt.
        assert_eq!(view.visible_rows.len(), 3);
        let r0 = strip_ansi(&view.render_row(view.visible_rows[0], &actions));
        let r1 = strip_ansi(&view.render_row(view.visible_rows[1], &actions));
        let r2 = strip_ansi(&view.render_row(view.visible_rows[2], &actions));
        assert!(r0.contains("▾ tree/"), "{}", r0);
        assert!(r1.contains(". (directory)"), "{}", r1);
        assert!(r2.contains("file.txt"), "{}", r2);

        // Backspace from file.txt jumps to ▾ tree/, and Space collapses it to ▸ tree/.
        view.sel = 2;
        view.handle_key(InteractiveKey::Backspace, &mut actions, 120, 20);
        assert_eq!(view.sel, 0);
        view.handle_key(InteractiveKey::Char(' '), &mut actions, 120, 20);
        assert_eq!(view.visible_rows.len(), 1);
        let collapsed = strip_ansi(&view.render_row(view.visible_rows[0], &actions));
        assert!(
            collapsed.contains("▸ tree/ (2 changes: 2 !)"),
            "{}",
            collapsed
        );

        // Bulk 'r' on ▸ tree/ resolves both the directory itself and its child.
        view.handle_key(InteractiveKey::Char('r'), &mut actions, 120, 20);
        assert_eq!(num_unresolved_conflicts(actions.iter()), 0);
        assert!(matches!(actions[0], Action::ResolvedRemote(_, _)));
        assert!(matches!(actions[1], Action::ResolvedRemote(_, _)));
    }

    #[test]
    fn narrow_terminal_viewport_budgets_wrapped_rows_and_keeps_selection_visible() {
        let mut actions = Vec::new();
        for i in 0..20 {
            let path = format!("very_long_directory_name_{i:02}/nested_file_name.txt");
            actions.push(Action::Remote(Change::Added(entry(&path, i as u32 + 1))));
        }
        let mut view = InteractiveView::new(&actions, false, Some(1), Path::new(""), true);
        let width = 40u16;
        let capacity = 12usize;

        for step in 0..view.visible_rows.len() {
            let (start, end) = view.compute_viewport(&actions, width, capacity);
            assert!(
                start <= view.sel && view.sel < end,
                "step {}: sel={} not in {}..{}",
                step,
                view.sel,
                start,
                end
            );
            let total_physical: usize = (start..end)
                .map(|i| view.row_physical_height(i, &actions, width))
                .sum();
            assert!(
                total_physical <= capacity,
                "step {}: physical rows {} exceeded capacity {}",
                step,
                total_physical,
                capacity
            );
            view.handle_key(InteractiveKey::ArrowDown, &mut actions, width, capacity);
        }

        // Shift+Down and Shift+Up preserve the selected row offset and wrap partial pages.
        let mut flat_actions: Vec<Action> = (0..14)
            .map(|i| Action::Remote(Change::Added(entry(&format!("f{i:02}.txt"), i as u32 + 1))))
            .collect();
        let mut flat_view = InteractiveView::new(&flat_actions, false, None, Path::new(""), true);
        flat_view.sel = 2;
        flat_view.handle_key(InteractiveKey::ShiftDown, &mut flat_actions, 120, 5);
        assert_eq!(flat_view.sel, 7);
        flat_view.handle_key(InteractiveKey::ShiftDown, &mut flat_actions, 120, 5);
        assert_eq!(flat_view.sel, 12);
        flat_view.handle_key(InteractiveKey::ShiftDown, &mut flat_actions, 120, 5);
        assert_eq!(flat_view.sel, 2);
        // Shift+Up from page 0 wraps to the full 5-row bottom viewport (9..14) preserving offset 2.
        flat_view.handle_key(InteractiveKey::ShiftUp, &mut flat_actions, 120, 5);
        assert_eq!(flat_view.sel, 11);
        flat_view.handle_key(InteractiveKey::ShiftUp, &mut flat_actions, 120, 5);
        assert_eq!(flat_view.sel, 6);
        // Partial last page clamps row offset cleanly.
        let mut short_actions: Vec<Action> = (0..12)
            .map(|i| Action::Remote(Change::Added(entry(&format!("f{i:02}.txt"), i as u32 + 1))))
            .collect();
        let mut short_view = InteractiveView::new(&short_actions, false, None, Path::new(""), true);
        short_view.scroll_top = 5;
        short_view.sel = 9;
        short_view.handle_key(InteractiveKey::ShiftDown, &mut short_actions, 120, 5);
        assert_eq!(short_view.sel, 11);

        // Mixed-height wrapped rows page cleanly without overflowing capacity or losing selection.
        let mut mixed_actions = Vec::new();
        for i in 0..12 {
            let name = if i % 3 == 0 {
                format!("long_wrapped_directory_name_{i:02}_extra_segment/file.txt")
            } else {
                format!("d{i:02}/f.txt")
            };
            mixed_actions.push(Action::Remote(Change::Added(entry(&name, i as u32 + 1))));
        }
        let mut mixed_view =
            InteractiveView::new(&mixed_actions, false, Some(1), Path::new(""), true);
        for key in [
            InteractiveKey::ShiftDown,
            InteractiveKey::ShiftDown,
            InteractiveKey::ShiftDown,
            InteractiveKey::ShiftUp,
            InteractiveKey::ShiftUp,
        ] {
            mixed_view.handle_key(key, &mut mixed_actions, 40, 8);
            let (s, e) = mixed_view.compute_viewport(&mixed_actions, 40, 8);
            assert!(s <= mixed_view.sel && mixed_view.sel < e);
            let total: usize = (s..e)
                .map(|i| mixed_view.row_physical_height(i, &mixed_actions, 40))
                .sum();
            assert!(total <= 8, "physical height {} > 8", total);
        }
    }

    #[test]
    fn oversized_rows_and_headers_never_exceed_terminal_height_budget() {
        // Non-hex characters avoid hex-component abbreviation; include a double-width
        // character at a wrap boundary (column 19 of a 20-column terminal).
        let long_ascii_dir = "x".repeat(250);
        let wide_boundary_dir = format!("{}界{}", "x".repeat(19), "x".repeat(230));
        // Naive width/cols gives 40/20 = 2, but '界' cannot fit in column 19 so it wraps to 3 rows.
        assert_eq!(
            wrapped_rows(&format!("{}界{}", "x".repeat(19), "x".repeat(19)), 20),
            3
        );
        assert_eq!(wrapped_rows(&wide_boundary_dir, 20), 13);

        for dir in [long_ascii_dir, wide_boundary_dir] {
            let actions = vec![Action::Conflict(
                Change::Added(entry(&format!("{dir}/file.txt"), 1)),
                Change::Added(entry(&format!("{dir}/file.txt"), 2)),
            )];
            let mut view = InteractiveView::new(&actions, false, Some(1), Path::new(""), true);

            for (width, terminal_height) in [(40u16, 16u16), (20, 6), (12, 3), (10, 2), (10, 1)] {
                let max_budget = usize::from(terminal_height).saturating_sub(1).max(1);
                let (lines, total_height, _capacity) =
                    view.render_frame(&actions, width, terminal_height);
                let measured: usize = lines.iter().map(|l| wrapped_rows(l, width)).sum();
                assert_eq!(total_height, measured);
                assert!(
                    total_height <= max_budget,
                    "{}x{}: rendered {} physical rows > budget {}",
                    width,
                    terminal_height,
                    total_height,
                    max_budget
                );
                assert!(
                    lines.last().unwrap().contains(">"),
                    "{}x{}: selected row missing from frame: {:?}",
                    width,
                    terminal_height,
                    lines
                );
                if terminal_height == 1 {
                    assert_eq!(lines.len(), 1);
                    assert!(
                        console::measure_text_width(&lines[0]) < usize::from(width),
                        "1-row terminal line must not trigger auto-wrap: {:?}",
                        lines[0]
                    );
                }
            }
        }
    }

    #[test]
    fn interactive_tree_keeps_restricted_base_and_ancestor_entries_clean() {
        let mut actions = vec![
            Action::Remote(Change::Added(DirEntryWithMeta::test_dir("a".into()))),
            Action::Remote(Change::Added(entry("a/b/a", 1))),
            Action::Remote(Change::Added(entry("a/b/c/d.txt", 2))),
        ];
        // Ancestor "a" and child "a/b/a" must not collide under base "a/b".
        let mut view = InteractiveView::new(&actions, false, Some(1), Path::new("a/b"), true);
        assert_eq!(view.visible_rows.len(), 3);
        let rows: Vec<String> = view
            .visible_rows
            .iter()
            .map(|&r| strip_ansi(&view.render_row(r, &actions)))
            .collect();
        assert!(rows[0].ends_with(" a"), "{:?}", rows);
        assert!(rows[1].ends_with(" a/b/a"), "{:?}", rows);
        assert!(rows[2].contains("▸ a/b/c/"), "{:?}", rows);

        view.handle_key(InteractiveKey::Char('0'), &mut actions, 120, 20);
        assert_eq!(view.visible_rows.len(), 1);
        let root = strip_ansi(&view.render_row(view.visible_rows[0], &actions));
        assert!(root.contains("▸ a/b/ (3 changes: 3 +)"), "{}", root);
    }

    #[test]
    fn interactive_skip_toggles_leaves_and_subtrees_and_clears_conflict_gate() {
        let mut actions = vec![
            Action::Remote(Change::Added(entry("Notes/todo.md", 1))),
            Action::Conflict(
                Change::Added(entry("Projects/a.rs", 2)),
                Change::Added(entry("Projects/a.rs", 3)),
            ),
            Action::Local(Change::Added(entry("Projects/b.rs", 4))),
        ];

        // Start folded at depth 1: Notes/ and Projects/.
        let mut view = InteractiveView::new(&actions, false, Some(1), Path::new(""), true);
        assert_eq!(view.unresolved_conflicts(), 1);
        assert!(strip_ansi(&view.render_help(&actions)).contains("x = skip"));

        // Skip Projects/ (subtree contains 1 conflict + 1 local add).
        view.sel = 1;
        view.handle_key(InteractiveKey::Char('x'), &mut actions, 120, 20);
        assert_eq!(view.unresolved_conflicts(), 0);
        assert_eq!(view.next_conflict_row(&actions, 1), None);
        let skipped_row = strip_ansi(&view.render_row(view.visible_rows[1], &actions));
        assert!(
            skipped_row.contains("* --x-- *") && skipped_row.contains("▸ Projects/ (2 skipped)"),
            "{}",
            skipped_row
        );
        // Help switches to x = unskip when on the skipped folder, and y can now proceed.
        view.sel = 1;
        assert!(strip_ansi(&view.render_help(&actions)).contains("x = unskip"));
        assert_eq!(
            view.handle_key(InteractiveKey::Char('y'), &mut actions, 120, 20),
            Some(AllResolution::Proceed)
        );
        let skipped = view.skipped_paths(&actions);
        assert!(skipped.contains(Path::new("Projects/a.rs")));
        assert!(skipped.contains(Path::new("Projects/b.rs")));
        assert!(!skipped.contains(Path::new("Notes/todo.md")));

        // Pressing 'r' on a skipped folder containing a conflict unskips and resolves the conflict
        // while keeping non-conflict b.rs skipped.
        view.sel = 1;
        view.handle_key(InteractiveKey::Char('r'), &mut actions, 120, 20);
        assert!(matches!(actions[1], Action::ResolvedRemote(_, _)));
        let skipped_after_resolve = view.skipped_paths(&actions);
        assert!(!skipped_after_resolve.contains(Path::new("Projects/a.rs")));
        assert!(skipped_after_resolve.contains(Path::new("Projects/b.rs")));

        // Pressing 'x' on a partially-skipped folder skips all entries, then pressing 'x' again unskips all.
        view.sel = 1;
        view.handle_key(InteractiveKey::Char('x'), &mut actions, 120, 20);
        assert_eq!(view.skipped_paths(&actions).len(), 2);
        view.sel = 1;
        view.handle_key(InteractiveKey::Char('x'), &mut actions, 120, 20);
        assert!(view.skipped_paths(&actions).is_empty());

        // When allow_skip is false (reconcile/migration), 'x' is ignored and omitted from help.
        let mut locked = InteractiveView::new(&actions, false, Some(1), Path::new(""), false);
        assert!(!strip_ansi(&locked.render_help(&actions)).contains("x = skip"));
        locked.handle_key(InteractiveKey::Char('x'), &mut actions, 120, 20);
        assert!(locked.skipped_paths(&actions).is_empty());
    }

    #[test]
    fn frame_update_uses_synchronized_output_and_moves_over_previous_frame() {
        let lines = vec![
            "help".to_string(),
            "details".to_string(),
            "> row".to_string(),
        ];
        let first = build_frame_update(0, false, &lines, false);
        assert!(first.starts_with(SYNC_OUTPUT_START));
        assert!(first.ends_with(SYNC_OUTPUT_END));
        assert!(!first.contains("\x1b[J"));

        let next = build_frame_update(3, false, &lines, false);
        assert!(next.starts_with(SYNC_OUTPUT_START));
        assert!(next.contains("\r\x1b[3A\x1b[J"));
        assert!(next.ends_with(SYNC_OUTPUT_END));

        let single = build_frame_update(1, true, &["> row".to_string()], true);
        assert!(single.contains("\r\x1b[J> row"));
        assert!(!single.contains('\n'));

        let clear_multi = build_frame_clear(3, false);
        assert!(clear_multi.contains("\r\x1b[3A\x1b[J"));
        let clear_single = build_frame_clear(1, true);
        assert!(clear_single.contains("\r\x1b[2K"));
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
    fn interactive_byte_parser_recognizes_ctrl_c_enter_and_backspace() {
        assert_eq!(parse_interactive_byte(b'\x03'), InteractiveKey::CtrlC);
        assert_eq!(parse_interactive_byte(b'\r'), InteractiveKey::Enter);
        assert_eq!(parse_interactive_byte(b'\n'), InteractiveKey::Enter);
        assert_eq!(parse_interactive_byte(b'\x7f'), InteractiveKey::Backspace);
        assert_eq!(parse_interactive_byte(b'\x08'), InteractiveKey::Backspace);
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
