//! The contents tree. An archive can hold a million entries, so the list view
//! builds rows on demand for what is visible instead of keeping a model per row.
//! The tree changes only the display, not the extraction plan. Rows can be
//! chosen for "Extract selected…", which extracts only those.

use crate::EntryRow;
use crate::open_entry::{self, Plan};
use hatchzip_core::{archive::Kind, engine::Job, human};
use slint::{Model, ModelNotify, ModelTracker};
use std::cell::RefCell;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::path::Path;
use std::time::SystemTime;

pub struct Entry {
    path: Box<str>,
    size: u64,
    kind: Kind,
    mtime: Option<SystemTime>,
}

pub fn collect(job: &Job) -> Vec<Entry> {
    job.units
        .iter()
        .rev()
        .flat_map(|unit| &unit.items)
        .map(|item| Entry {
            path: item.path.to_string_lossy().into(),
            size: item.size,
            kind: item.kind.clone(),
            mtime: item.mtime,
        })
        .collect()
}

#[derive(Default)]
struct Node {
    name: String,
    parent: usize,
    size: u64,
    /// The entry's own date; none for a folder the archive only implies.
    mtime: Option<SystemTime>,
    dir: bool,
    link: bool,
    expanded: bool,
    /// Chosen for "Extract selected…". A folder brings everything inside.
    selected: bool,
    children: Vec<usize>,
}

impl Node {
    fn can_open(&self) -> bool {
        !self.dir && !self.link && open_entry::is_supported(Path::new(&self.name))
    }
}

/// What a drag out of the tree takes: each path with whether it is a
/// folder, the size of it all, and whether it is the selection.
pub type DragRows = (Vec<(String, bool)>, u64, bool);

pub struct Entries {
    nodes: Vec<Node>,
    visible: Vec<(usize, i32)>,
    /// The row a Shift-click selects from: the last one clicked.
    anchor: Option<usize>,
    /// Set while the filter box has text.
    filter: Option<Filter>,
}

struct Filter {
    /// The rows the filter leaves: matches, the folders they are in, and
    /// what is inside a matching folder. A row shown has its folders shown.
    shown: Vec<bool>,
    /// Which folders were open before the filter, put back when it clears.
    expanded: Vec<bool>,
}

impl Entries {
    pub fn new(entries: Vec<Entry>) -> Self {
        let mut tree = Self {
            nodes: vec![Node {
                dir: true,
                ..Default::default()
            }],
            visible: Vec::new(),
            anchor: None,
            filter: None,
        };
        let mut folders: HashMap<(usize, String), usize> = HashMap::new();
        for entry in entries {
            let parts: Vec<_> = entry
                .path
                .split(std::path::is_separator)
                .filter(|p| !p.is_empty() && *p != ".")
                .collect();
            let mut parent = 0;
            let mut ancestors = vec![0];
            for (i, part) in parts.iter().enumerate() {
                let dir = i + 1 < parts.len() || entry.kind == Kind::Dir;
                let existing = dir
                    .then(|| folders.get(&(parent, (*part).to_string())).copied())
                    .flatten();
                let child = if let Some(child) = existing {
                    child
                } else {
                    let child = tree.nodes.len();
                    tree.nodes.push(Node {
                        name: (*part).to_string(),
                        parent,
                        dir,
                        ..Default::default()
                    });
                    tree.nodes[parent].children.push(child);
                    if dir {
                        folders.insert((parent, (*part).to_string()), child);
                    }
                    child
                };
                if i + 1 == parts.len() {
                    tree.nodes[child].mtime = entry.mtime;
                }
                parent = child;
                if dir {
                    ancestors.push(child);
                }
            }
            if !parts.is_empty() && entry.kind != Kind::Dir {
                tree.nodes[parent].size = entry.size;
                tree.nodes[parent].link = entry.kind != Kind::File;
                for node in ancestors {
                    tree.nodes[node].size = tree.nodes[node].size.saturating_add(entry.size);
                }
            }
        }
        drop(folders);
        // Sort each folder only after all entries have been collected:
        // folders first, then names in natural order.
        for i in 0..tree.nodes.len() {
            let mut children = std::mem::take(&mut tree.nodes[i].children);
            children.sort_by(|&a, &b| {
                let (a, b) = (&tree.nodes[a], &tree.nodes[b]);
                (!a.dir)
                    .cmp(&!b.dir)
                    .then_with(|| natural_cmp(&a.name, &b.name))
            });
            tree.nodes[i].children = children;
        }
        if let [root] = tree.nodes[0].children.as_slice() {
            let root = *root;
            if tree.nodes[root].dir {
                tree.nodes[root].expanded = true;
            }
        }
        tree.rebuild();
        tree
    }

    fn shown(&self, node: usize) -> bool {
        self.filter.as_ref().is_none_or(|f| f.shown[node])
    }

    /// The children of `node` the filter leaves.
    fn kids(&self, node: usize) -> impl DoubleEndedIterator<Item = usize> + '_ {
        self.nodes[node]
            .children
            .iter()
            .copied()
            .filter(|&n| self.shown(n))
    }

    fn rebuild(&mut self) {
        self.visible.clear();
        let mut stack: Vec<_> = self.kids(0).rev().map(|n| (n, 0)).collect();
        while let Some((node, depth)) = stack.pop() {
            self.visible.push((node, depth));
            if self.nodes[node].expanded {
                stack.extend(self.kids(node).rev().map(|n| (n, depth + 1)));
            }
        }
    }

    /// Shows only the rows whose name has `query` in it, ignoring case, or
    /// whose path does, such as `data/x`, with the folders they are in open.
    /// An empty query shows every row again, with the folders open as they
    /// were before the filter. Returns whether the rows changed.
    ///
    /// The selection stays, but rows the filter hides are left out of
    /// [`Self::chosen`] and drags: what is extracted is what is on screen.
    pub fn set_filter(&mut self, query: &str) -> bool {
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            let Some(filter) = self.filter.take() else {
                return false;
            };
            for (node, expanded) in self.nodes.iter_mut().zip(filter.expanded) {
                node.expanded = expanded;
            }
        } else {
            let expanded = match self.filter.take() {
                Some(filter) => filter.expanded,
                None => self.nodes.iter().map(|n| n.expanded).collect(),
            };
            let (shown, open) = self.matching(&query);
            for (node, open) in self.nodes.iter_mut().zip(open) {
                node.expanded = open;
            }
            self.filter = Some(Filter { shown, expanded });
        }
        self.rebuild();
        true
    }

    /// Which nodes `query`, already lowercase, shows, and which folders it
    /// opens: those with a match inside. One walk over the tree, building
    /// each path from its folder's, so a large archive filters as it types.
    fn matching(&self, query: &str) -> (Vec<bool>, Vec<bool>) {
        let mut shown = vec![false; self.nodes.len()];
        let mut open = vec![false; self.nodes.len()];
        shown[0] = true;
        let mut path = String::new();
        // A node, where its folder's path ends, whether that path has the
        // query, and whether a folder it is in matched.
        let mut stack: Vec<_> = self.nodes[0]
            .children
            .iter()
            .rev()
            .map(|&n| (n, 0, false, false))
            .collect();
        while let Some((node, at, outer, inside)) = stack.pop() {
            path.truncate(at);
            if at > 0 {
                path.push('/');
            }
            let name = self.nodes[node].name.to_lowercase();
            path.push_str(&name);
            let has = path.contains(query);
            // A path match counts once, at the row it ends in: "data"
            // matches the folder, not each file inside it.
            let hit = name.contains(query) || (has && !outer);
            if hit {
                let mut up = self.nodes[node].parent;
                while up != 0 && !open[up] {
                    open[up] = true;
                    shown[up] = true;
                    up = self.nodes[up].parent;
                }
            }
            shown[node] |= hit || inside;
            let end = path.len();
            stack.extend(
                self.nodes[node]
                    .children
                    .iter()
                    .rev()
                    .map(|&c| (c, end, has, inside || hit)),
            );
        }
        (shown, open)
    }

    pub fn toggle(&mut self, row: usize, expand: Option<bool>) -> Option<(bool, usize)> {
        let &(node, depth) = self.visible.get(row)?;
        if !self.nodes[node].dir {
            return None;
        }
        let expanded = expand.unwrap_or(!self.nodes[node].expanded);
        if self.nodes[node].expanded == expanded {
            return None;
        }
        self.nodes[node].expanded = expanded;
        if !expanded {
            let end = self.visible[row + 1..]
                .iter()
                .position(|&(_, d)| d <= depth)
                .map_or(self.visible.len(), |n| row + 1 + n);
            let count = end - row - 1;
            self.visible.drain(row + 1..end);
            Some((false, count))
        } else {
            let mut stack: Vec<_> = self.kids(node).rev().map(|n| (n, depth + 1)).collect();
            let mut added = Vec::new();
            while let Some((child, child_depth)) = stack.pop() {
                added.push((child, child_depth));
                if self.nodes[child].expanded {
                    stack.extend(self.kids(child).rev().map(|n| (n, child_depth + 1)));
                }
            }
            let count = added.len();
            self.visible.splice(row + 1..row + 1, added);
            Some((true, count))
        }
    }

    /// Changes the selection with the row at `row`: `mode` 0 chooses
    /// nothing and only makes it where a Shift-click starts, 1 adds it or
    /// takes it out, 2 selects every row from the last one clicked to it,
    /// and 3 empties the selection. Returns the visible rows whose look
    /// changed.
    pub fn choose(&mut self, row: usize, mode: i32) -> Vec<usize> {
        let node = self.visible.get(row).map(|&(n, _)| n);
        if mode == 0 {
            self.anchor = node.or(self.anchor);
            return Vec::new();
        }
        let node = match (mode, node) {
            (3, _) => 0,
            (_, Some(n)) => n,
            (_, None) => return Vec::new(),
        };
        let before: Vec<bool> = self
            .visible
            .iter()
            .map(|&(n, _)| self.nodes[n].selected)
            .collect();
        match mode {
            1 => {
                self.nodes[node].selected = !self.nodes[node].selected;
                self.anchor = Some(node);
            }
            2 => {
                // The anchor may be inside a folder closed since; the range
                // then starts here.
                let from = self
                    .anchor
                    .and_then(|a| self.visible.iter().position(|&(n, _)| n == a))
                    .unwrap_or(row);
                self.clear_selection();
                for i in from.min(row)..=from.max(row) {
                    let n = self.visible[i].0;
                    self.nodes[n].selected = true;
                }
            }
            _ => self.clear_selection(),
        }
        before
            .iter()
            .enumerate()
            .filter(|&(i, was)| self.nodes[self.visible[i].0].selected != *was)
            .map(|(i, _)| i)
            .collect()
    }

    fn clear_selection(&mut self) {
        for n in &mut self.nodes {
            n.selected = false;
        }
    }

    /// The fewest rows that take what `seed` marks and what is shown
    /// inside it, and nothing the filter hides: a folder with hidden rows
    /// in it stands for its shown rows instead of itself. Without a filter
    /// that is each marked row not inside a marked folder.
    fn cover(&self, seed: impl Fn(usize) -> bool) -> Vec<usize> {
        let n = self.nodes.len();
        // A node's index is always past its folder's, so going down the
        // indices sees every child before its folder.
        let mut whole = vec![false; n];
        for i in (1..n).rev() {
            whole[i] = self.shown(i) && self.nodes[i].children.iter().all(|&c| whole[c]);
        }
        let mut taken = vec![false; n];
        let mut out = Vec::new();
        for i in 1..n {
            if !self.shown(i) {
                continue;
            }
            let parent = self.nodes[i].parent;
            taken[i] = seed(i) || taken[parent];
            if taken[i] && whole[i] && !(taken[parent] && whole[parent]) {
                out.push(i);
            }
        }
        out
    }

    /// What the chosen rows on screen take. A chosen row the filter hides
    /// is never extracted unseen, nor are hidden rows in a chosen folder.
    fn picked(&self) -> Vec<usize> {
        self.cover(|i| self.nodes[i].selected)
    }

    /// What "Extract selected…" takes: the chosen rows on screen, or while
    /// the filter has text and none is chosen, every row it shows.
    fn taken(&self) -> Vec<usize> {
        let picked = self.picked();
        if picked.is_empty() && self.filter.is_some() {
            self.cover(|_| true)
        } else {
            picked
        }
    }

    /// Whether the filter has text, so "Extract selected…" is what
    /// extracting does.
    pub fn filtering(&self) -> bool {
        self.filter.is_some()
    }

    /// How many paths [`Self::chosen`] gives, without building them.
    pub fn chosen_count(&self) -> usize {
        self.taken().len()
    }

    /// The paths to extract, from [`Self::taken`].
    pub fn chosen(&self) -> Vec<String> {
        self.taken().into_iter().map(|i| self.path(i)).collect()
    }

    /// What dragging the row at `row` takes: the whole selection when the
    /// row is part of it, as file managers do, and the row alone otherwise.
    /// Each path comes with whether it is a folder, then the size of it all
    /// and whether it was the selection.
    pub fn dragged(&self, row: usize) -> Option<DragRows> {
        let &(node, _) = self.visible.get(row)?;
        let chosen = self.nodes[node].selected || self.inside_chosen(node);
        let picked = if chosen {
            self.picked()
        } else {
            self.cover(|i| i == node)
        };
        Some(self.drag_rows(picked, chosen))
    }

    fn drag_rows(&self, picked: Vec<usize>, chosen: bool) -> DragRows {
        let size = picked
            .iter()
            .fold(0u64, |sum, &i| sum.saturating_add(self.nodes[i].size));
        let paths = picked
            .iter()
            .map(|&i| (self.path(i), self.nodes[i].dir))
            .collect();
        (paths, size, chosen)
    }

    fn inside_chosen(&self, mut node: usize) -> bool {
        while node != 0 {
            node = self.nodes[node].parent;
            if self.nodes[node].selected {
                return true;
            }
        }
        false
    }

    // Only rows requested by ListView allocate a full path for accessibility.
    fn path(&self, mut node: usize) -> String {
        let mut parts = Vec::new();
        while node != 0 {
            parts.push(self.nodes[node].name.as_str());
            node = self.nodes[node].parent;
        }
        parts.reverse();
        parts.join("/")
    }

    #[cfg(test)]
    pub fn rows(&self) -> Vec<EntryRow> {
        self.visible
            .iter()
            .map(|&(i, depth)| {
                let n = &self.nodes[i];
                EntryRow {
                    name: n.name.as_str().into(),
                    path: self.path(i).into(),
                    size: if n.link {
                        "link".into()
                    } else {
                        human(n.size).into()
                    },
                    dir: n.dir,
                    link: n.link,
                    can_open: n.can_open(),
                    expanded: n.expanded,
                    depth,
                    selected: n.selected,
                    modified: modified(n.mtime).into(),
                }
            })
            .collect()
    }
}

/// An entry's date in the Modified column, in this computer's time zone.
/// Year first, as the systems' short forms are in most languages, so it
/// needs no translation and sorts as it reads.
fn modified(mtime: Option<SystemTime>) -> String {
    let secs = mtime.and_then(|t| match t.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => i64::try_from(d.as_secs()).ok(),
        Err(e) => {
            let d = e.duration();
            let s = d.as_secs().checked_add(u64::from(d.subsec_nanos() != 0))?;
            i64::try_from(s).ok()?.checked_neg()
        }
    });
    secs.and_then(|s| chrono::TimeZone::timestamp_opt(&chrono::Local, s, 0).single())
        .map_or_else(String::new, |dt| dt.format("%Y-%m-%d %H:%M").to_string())
}

/// Natural order: `part2` before `part10`. Digit runs compare by value, any
/// length without overflow; text runs compare without case. Leading zeros
/// and then the raw name only break ties, so the order stays total.
fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut x, mut y) = (runs(a), runs(b));
    let mut zeros = Ordering::Equal;
    loop {
        let (p, q) = match (x.next(), y.next()) {
            (None, None) => return zeros.then_with(|| a.cmp(b)),
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(p), Some(q)) => (p, q),
        };
        if p == q {
            continue;
        }
        let digits = |s: &str| s.as_bytes()[0].is_ascii_digit();
        let order = if digits(p) && digits(q) {
            let (tp, tq) = (p.trim_start_matches('0'), q.trim_start_matches('0'));
            zeros = zeros.then(p.len().cmp(&q.len()));
            tp.len().cmp(&tq.len()).then_with(|| tp.cmp(tq))
        } else {
            p.chars()
                .flat_map(char::to_lowercase)
                .cmp(q.chars().flat_map(char::to_lowercase))
        };
        if order != Ordering::Equal {
            return order;
        }
    }
}

/// Splits a name into alternating runs of ASCII digits and everything else.
fn runs(s: &str) -> impl Iterator<Item = &str> {
    let mut rest = s;
    std::iter::from_fn(move || {
        let digit = rest.as_bytes().first()?.is_ascii_digit();
        // ASCII digits are single bytes and cannot occur inside a UTF-8
        // character, so a change of kind always falls on a character boundary.
        let end = rest
            .bytes()
            .position(|c| c.is_ascii_digit() != digit)
            .unwrap_or(rest.len());
        let (run, tail) = rest.split_at(end);
        rest = tail;
        Some(run)
    })
}

pub struct EntriesModel {
    tree: RefCell<Entries>,
    notify: ModelNotify,
}

impl EntriesModel {
    pub fn new(tree: Entries) -> Self {
        Self {
            tree: RefCell::new(tree),
            notify: ModelNotify::default(),
        }
    }

    pub fn navigate(&self, row: usize, right: bool) -> usize {
        let tree = self.tree.borrow();
        let Some(&(node, depth)) = tree.visible.get(row) else {
            return row;
        };
        let current = &tree.nodes[node];
        match (right, current.expanded) {
            (true, true) if tree.kids(node).next().is_some() => row + 1,
            (false, false) if depth > 0 => {
                // Walk the visible indices without building any display rows.
                tree.visible[..row]
                    .iter()
                    .rposition(|&(id, _)| id == current.parent)
                    .unwrap_or(row)
            }
            _ if current.dir && right != current.expanded => {
                drop(tree);
                self.toggle(row, Some(right));
                row
            }
            _ => row,
        }
    }

    /// See [`Entries::choose`]. Returns how many rows are chosen now.
    pub fn choose(&self, row: usize, mode: i32) -> usize {
        let changed = self.tree.borrow_mut().choose(row, mode);
        for r in changed {
            self.notify.row_changed(r);
        }
        self.tree.borrow().chosen_count()
    }

    pub fn chosen(&self) -> Vec<String> {
        self.tree.borrow().chosen()
    }

    pub fn filtering(&self) -> bool {
        self.tree.borrow().filtering()
    }

    /// See [`Entries::set_filter`]. Returns how many rows "Extract
    /// selected…" takes now.
    pub fn filter(&self, query: &str) -> usize {
        let changed = self.tree.borrow_mut().set_filter(query);
        if changed {
            self.notify.reset();
        }
        self.tree.borrow().chosen_count()
    }

    /// See [`Entries::dragged`].
    pub fn dragged(&self, row: usize) -> Option<DragRows> {
        self.tree.borrow().dragged(row)
    }

    /// The shortcut takes the selection even if the cursor moved away.
    /// With no selection it copies just the cursor, even under a filter.
    pub fn copied(&self, cursor: usize) -> Option<DragRows> {
        let tree = self.tree.borrow();
        let picked = tree.picked();
        if picked.is_empty() {
            tree.dragged(cursor)
        } else {
            Some(tree.drag_rows(picked, true))
        }
    }

    pub(crate) fn open_plan(&self, row: usize) -> Option<Plan> {
        let tree = self.tree.borrow();
        let &(node, _) = tree.visible.get(row)?;
        if !tree.nodes[node].can_open() {
            return None;
        }
        Plan::for_entry(tree.path(node).into())
    }

    pub fn toggle(&self, row: usize, expand: Option<bool>) {
        let change = self.tree.borrow_mut().toggle(row, expand);
        if let Some((added, count)) = change {
            if count > 0 {
                if added {
                    self.notify.row_added(row + 1, count);
                } else {
                    self.notify.row_removed(row + 1, count);
                }
            }
            self.notify.row_changed(row);
        }
    }
}

impl Model for EntriesModel {
    type Data = EntryRow;

    fn row_count(&self) -> usize {
        self.tree.borrow().visible.len()
    }

    fn row_data(&self, row: usize) -> Option<EntryRow> {
        let tree = self.tree.borrow();
        let &(i, depth) = tree.visible.get(row)?;
        let n = &tree.nodes[i];
        Some(EntryRow {
            name: n.name.as_str().into(),
            path: tree.path(i).into(),
            size: if n.link {
                "link".into()
            } else {
                human(n.size).into()
            },
            dir: n.dir,
            link: n.link,
            can_open: n.can_open(),
            expanded: n.expanded,
            depth,
            selected: n.selected,
            modified: modified(n.mtime).into(),
        })
    }

    fn model_tracker(&self) -> &dyn ModelTracker {
        &self.notify
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(path: &str, size: u64) -> Entry {
        Entry {
            path: path.into(),
            size,
            kind: Kind::File,
            mtime: None,
        }
    }

    #[test]
    fn open_only_offers_regular_files_of_supported_types() {
        let model = EntriesModel::new(Entries::new(vec![
            file("a.pdf", 1),
            file("b.exe", 1),
            file("c.msi", 1),
            file("d.cmd", 1),
            Entry {
                path: "e.pdf".into(),
                size: 1,
                kind: Kind::Symlink,
                mtime: None,
            },
        ]));
        assert!(model.open_plan(0).is_some());
        for row in 1..=5 {
            assert!(model.open_plan(row).is_none());
        }
    }

    #[test]
    fn right_on_an_expanded_empty_folder_keeps_selection() {
        let model = EntriesModel::new(Entries::new(vec![
            Entry {
                path: "empty".into(),
                size: 0,
                kind: Kind::Dir,
                mtime: None,
            },
            file("sibling", 1),
        ]));
        assert_eq!(model.navigate(0, true), 0);
        assert!(model.row_data(0).unwrap().expanded);
        assert_eq!(model.navigate(0, true), 0);
        assert_eq!(model.row_data(1).unwrap().path, "sibling");
    }

    #[test]
    fn implicit_folders_sort_expand_and_sum() {
        let mut tree = Entries::new(vec![file("root/z.txt", 7), file("root/sub/a.txt", 3)]);
        let rows = tree.rows();
        assert_eq!(
            rows.iter().map(|r| r.name.as_str()).collect::<Vec<_>>(),
            ["root", "sub", "z.txt"]
        );
        assert_eq!(rows[0].size.as_str(), human(10));
        tree.toggle(1, Some(true));
        assert_eq!(
            tree.rows()
                .iter()
                .map(|r| r.name.as_str().to_string())
                .collect::<Vec<_>>(),
            ["root", "sub", "a.txt", "z.txt"]
        );
        tree.toggle(0, Some(false));
        assert_eq!(tree.rows().len(), 1);
    }

    #[test]
    fn multiple_roots_and_nested_expansion() {
        let mut tree = Entries::new(vec![
            file("folder/nested/file", 4),
            file("a.txt", 2),
            Entry {
                path: "folder".into(),
                size: 0,
                kind: Kind::Dir,
                mtime: None,
            },
        ]);
        assert_eq!(
            tree.rows()
                .iter()
                .map(|r| r.name.as_str().to_string())
                .collect::<Vec<_>>(),
            ["folder", "a.txt"]
        );
        tree.toggle(0, Some(true));
        tree.toggle(1, Some(true));
        tree.toggle(0, Some(false));
        tree.toggle(0, Some(true));
        assert_eq!(
            tree.rows()
                .iter()
                .map(|r| r.name.as_str().to_string())
                .collect::<Vec<_>>(),
            ["folder", "nested", "file", "a.txt"]
        );
    }

    #[test]
    fn repeated_names_keep_their_full_paths() {
        let model = EntriesModel::new(Entries::new(vec![
            file("root/a/bin/tool", 1),
            file("root/b/bin/tool", 2),
        ]));
        for path in ["root/a", "root/a/bin", "root/b", "root/b/bin"] {
            let row = (0..model.row_count())
                .find(|&row| model.row_data(row).unwrap().path == path)
                .unwrap();
            model.toggle(row, Some(true));
        }
        let paths: Vec<_> = (0..model.row_count())
            .map(|row| model.row_data(row).unwrap().path.to_string())
            .collect();
        assert_eq!(
            paths,
            [
                "root",
                "root/a",
                "root/a/bin",
                "root/a/bin/tool",
                "root/b",
                "root/b/bin",
                "root/b/bin/tool"
            ]
        );
    }

    #[test]
    fn names_sort_without_case_affecting_order() {
        let tree = Entries::new(vec![
            file("z.txt", 1),
            file("Beta.txt", 1),
            file("alpha.txt", 1),
        ]);
        assert_eq!(
            tree.rows()
                .iter()
                .map(|r| r.name.as_str().to_string())
                .collect::<Vec<_>>(),
            ["alpha.txt", "Beta.txt", "z.txt"]
        );
    }

    #[test]
    fn names_sort_in_natural_order() {
        let tree = Entries::new(vec![
            file("file2", 1),
            file("file10", 1),
            file("File1", 1),
            file("a01", 1),
            file("a1", 1),
            file("data10/x", 1),
            file("data2/x", 1),
        ]);
        assert_eq!(
            tree.rows()
                .iter()
                .map(|r| r.name.as_str().to_string())
                .collect::<Vec<_>>(),
            ["data2", "data10", "a1", "a01", "File1", "file2", "file10"]
        );
    }

    #[test]
    fn natural_order_handles_long_digit_runs_and_ties() {
        let long = format!("x{}", "9".repeat(40));
        let longer = format!("x1{}", "0".repeat(40));
        assert_eq!(natural_cmp(&long, &longer), Ordering::Less);
        assert_eq!(natural_cmp(&longer, &long), Ordering::Greater);
        let padded = format!("x{}5", "0".repeat(40));
        assert_eq!(natural_cmp("x5", &padded), Ordering::Less);
        assert_eq!(natural_cmp(&padded, "x6"), Ordering::Less);
        assert_eq!(natural_cmp("a", "A"), "a".cmp("A"));
        assert_eq!(natural_cmp("abc", "abc"), Ordering::Equal);
        assert_eq!(natural_cmp("part", "part1"), Ordering::Less);
        assert_eq!(natural_cmp("", "a"), Ordering::Less);
    }

    #[test]
    fn natural_order_keeps_unicode_and_numeric_ties() {
        assert_eq!(natural_cmp("Über2", "über10"), Ordering::Less);
        assert_eq!(natural_cmp("地图02层3", "地图2层10"), Ordering::Less);
        assert_eq!(natural_cmp("地图02层3", "地图2层3"), Ordering::Greater);
        assert_eq!(natural_cmp("📁1a2", "📁1a10"), Ordering::Less);
    }

    #[test]
    fn folder_total_includes_link_sizes() {
        let tree = Entries::new(vec![
            file("root/file", 5),
            Entry {
                path: "root/link".into(),
                size: 5,
                kind: Kind::HardLink("root/file".into()),
                mtime: None,
            },
        ]);
        assert_eq!(tree.rows()[0].size.as_str(), human(10));
        assert_eq!(tree.rows()[2].size.as_str(), "link");
        let model = EntriesModel::new(tree);
        assert!(!model.row_data(0).unwrap().link);
        assert!(!model.row_data(1).unwrap().link);
        assert!(model.row_data(2).unwrap().link);
    }

    #[test]
    fn rows_are_added_by_range_and_cleared() {
        let model = EntriesModel::new(Entries::new(vec![
            file("a.txt", 1),
            file("b.txt", 1),
            file("c.txt", 1),
            file("d/e.txt", 1),
        ]));
        let names = || {
            (0..model.row_count())
                .filter(|&r| model.row_data(r).unwrap().selected)
                .map(|r| model.row_data(r).unwrap().path.to_string())
                .collect::<Vec<_>>()
        };
        // The folder sorts first: d, a.txt, b.txt, c.txt.
        assert_eq!(model.choose(1, 0), 0, "a plain click chooses nothing");
        assert_eq!(model.choose(1, 1), 1);
        assert_eq!(model.choose(3, 1), 2);
        assert_eq!(names(), ["a.txt", "c.txt"]);
        assert_eq!(model.choose(3, 1), 1, "a second Ctrl-click takes it out");
        assert_eq!(model.choose(1, 0), 1, "nor does it clear the selection");
        assert_eq!(model.choose(3, 2), 3, "Shift selects from the click");
        assert_eq!(names(), ["a.txt", "b.txt", "c.txt"]);
        assert_eq!(model.choose(0, 3), 0, "Escape empties it");
        assert!(names().is_empty());
        assert_eq!(model.choose(0, 1), 1);
        assert_eq!(names(), ["d"]);
        // Inside a chosen folder, a chosen file adds nothing to extract.
        model.toggle(0, Some(true));
        assert_eq!(model.choose(1, 1), 1);
        assert_eq!(names(), ["d", "d/e.txt"]);
        assert_eq!(model.chosen(), ["d"]);
        // A closed folder keeps what was chosen inside it.
        model.choose(0, 1);
        model.toggle(0, Some(false));
        assert_eq!(model.chosen(), ["d/e.txt"]);
        assert!(names().is_empty());
        // Escape works with no row under the cursor too.
        assert_eq!(model.choose(99, 3), 0);
        assert!(model.chosen().is_empty());
    }

    #[test]
    fn dragging_takes_the_selection_or_the_row_alone() {
        let model = EntriesModel::new(Entries::new(vec![
            file("a.txt", 1),
            file("b.txt", 2),
            file("d/e.txt", 4),
        ]));
        // d, a.txt, b.txt; nothing chosen drags the row under the pointer.
        assert_eq!(model.copied(0), model.dragged(0));
        assert_eq!(
            model.dragged(1),
            Some((vec![("a.txt".to_string(), false)], 1, false))
        );
        assert_eq!(
            model.dragged(0),
            Some((vec![("d".to_string(), true)], 4, false))
        );
        model.choose(0, 1);
        model.choose(2, 1);
        assert_eq!(model.copied(1), model.dragged(2));
        let (mut paths, size, chosen) = model.dragged(2).unwrap();
        paths.sort();
        assert_eq!(
            paths,
            [("b.txt".to_string(), false), ("d".to_string(), true)]
        );
        assert_eq!((size, chosen), (6, true));
        // A row outside the selection goes alone, and leaves it as it is.
        assert_eq!(
            model.dragged(1),
            Some((vec![("a.txt".to_string(), false)], 1, false))
        );
        assert_eq!(model.chosen().len(), 2);
        // A row inside a chosen folder takes the selection with it.
        model.toggle(0, Some(true));
        assert_eq!(model.row_data(1).unwrap().path, "d/e.txt");
        assert!(model.dragged(1).unwrap().2);
        assert_eq!(model.dragged(99), None);
    }

    fn paths(tree: &Entries) -> Vec<String> {
        tree.rows().iter().map(|r| r.path.to_string()).collect()
    }

    fn sample() -> Entries {
        Entries::new(vec![
            file("Docs/Readme.md", 1),
            file("docs2/notes.txt", 1),
            file("data/x/one.bin", 1),
            file("data/x/two.bin", 1),
            file("data/y/README", 1),
            file("top.txt", 1),
        ])
    }

    #[test]
    fn filter_keeps_matches_and_opens_their_folders() {
        let mut tree = sample();
        assert!(tree.set_filter("readme"));
        assert_eq!(
            paths(&tree),
            ["data", "data/y", "data/y/README", "Docs", "Docs/Readme.md"],
            "case is ignored, and only the folders holding a match stay"
        );
        assert!(tree.rows().iter().filter(|r| r.dir).all(|r| r.expanded));
    }

    #[test]
    fn filter_matches_the_path_once_where_it_ends() {
        let mut tree = sample();
        tree.set_filter("DATA/X");
        assert_eq!(paths(&tree), ["data", "data/x"]);
        // The match is a closed folder that still opens on what it holds.
        assert!(!tree.rows()[1].expanded);
        tree.toggle(1, Some(true));
        assert_eq!(
            paths(&tree),
            ["data", "data/x", "data/x/one.bin", "data/x/two.bin"]
        );
        tree.set_filter("x/one");
        assert_eq!(paths(&tree), ["data", "data/x", "data/x/one.bin"]);
        tree.set_filter("nothing like it");
        assert!(tree.rows().is_empty());
    }

    #[test]
    fn clearing_the_filter_puts_folders_back_as_they_were() {
        let mut tree = sample();
        // data, Docs, docs2, top.txt: open Docs only.
        tree.toggle(1, Some(true));
        let before = paths(&tree);
        tree.set_filter("bin");
        tree.toggle(0, Some(false));
        tree.set_filter("bi");
        assert!(tree.set_filter("  "));
        assert_eq!(paths(&tree), before);
        assert!(!tree.set_filter(""), "nothing to clear");
    }

    #[test]
    fn hidden_chosen_rows_are_not_extracted() {
        let model = EntriesModel::new(sample());
        // data, Docs, docs2, top.txt.
        model.choose(3, 1);
        assert_eq!(model.filter("docs"), 2, "top.txt is hidden now");
        assert_eq!(model.chosen(), ["Docs", "docs2"], "so all shown are taken");
        assert_eq!(model.copied(0).unwrap().0, [("Docs".to_string(), true)]);
        // Docs, docs2: choose docs2 among the shown rows.
        assert_eq!(model.choose(1, 1), 1);
        assert_eq!(model.chosen(), ["docs2"]);
        assert_eq!(model.dragged(1).unwrap().0, [("docs2".to_string(), true)]);
        // Cleared, the choice made before the filter is back.
        assert_eq!(model.filter(""), 2);
        assert_eq!(model.chosen(), ["docs2", "top.txt"]);
    }

    #[test]
    fn a_chosen_folder_takes_only_its_shown_rows() {
        let mut entries = vec![file("data/y/other", 4)];
        entries.extend([
            file("data/x/one.bin", 1),
            file("data/y/README", 2),
            file("Docs/Readme.md", 8),
        ]);
        let model = EntriesModel::new(Entries::new(entries));
        model.filter("readme");
        // data, data/y, data/y/README, Docs, Docs/Readme.md.
        assert_eq!(model.choose(0, 1), 1);
        assert_eq!(model.chosen(), ["data/y/README"], "not data/x or other");
        assert_eq!(
            model.dragged(0).unwrap(),
            (vec![("data/y/README".to_string(), false)], 2, true)
        );
        // A row dragged alone is cut down the same way; a folder the
        // filter shows whole goes as itself.
        model.choose(0, 3);
        assert_eq!(
            model.dragged(1).unwrap(),
            (vec![("data/y/README".to_string(), false)], 2, false)
        );
        assert_eq!(
            model.dragged(3).unwrap(),
            (vec![("Docs".to_string(), true)], 8, false)
        );
        // Cleared, the folder is the folder again.
        model.choose(0, 1);
        model.filter("");
        assert_eq!(model.chosen(), ["data"]);
    }

    #[test]
    fn filter_over_a_large_archive_is_quick() {
        let entries = (0..200_000)
            .map(|i| file(&format!("root/{:03}/file{i}.dat", i % 500), 1))
            .collect();
        let mut tree = Entries::new(entries);
        let start = std::time::Instant::now();
        tree.set_filter("file123456.");
        let took = start.elapsed();
        assert_eq!(
            paths(&tree),
            ["root", "root/456", "root/456/file123456.dat"]
        );
        tree.set_filter("");
        assert_eq!(tree.visible.len(), 501);
        // Generous for a debug build on a busy CI machine; a release build
        // takes a few milliseconds.
        eprintln!("filtered 200k entries in {took:?}");
        assert!(took.as_secs() < 5, "{took:?}");
    }

    #[test]
    fn large_archive_starts_with_only_visible_rows() {
        let entries = (0..100_000)
            .map(|i| file(&format!("root/{i:06}/file"), 1))
            .collect();
        let tree = Entries::new(entries);
        assert_eq!(tree.visible.len(), 100_001);
        assert_eq!(tree.nodes[1].size, 100_000);
        assert!(tree.rows().iter().all(|r| r.name != "file"));
    }

    #[test]
    fn modified_returns_empty_for_out_of_range_timestamps() {
        assert_eq!(modified(None), "");
        if let Some(far) =
            std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(10_000_000_000_000))
        {
            assert_eq!(modified(Some(far)), "");
        }
        let sample = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        assert_eq!(
            modified(Some(sample)),
            chrono::DateTime::<chrono::Local>::from(sample)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        );
        if let Some(before) =
            std::time::UNIX_EPOCH.checked_sub(std::time::Duration::from_millis(1_500))
        {
            assert_eq!(
                modified(Some(before)),
                chrono::DateTime::<chrono::Local>::from(before)
                    .format("%Y-%m-%d %H:%M")
                    .to_string()
            );
        }
    }
}
