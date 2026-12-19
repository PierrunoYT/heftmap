//! Flat, index-based representation of a scanned directory tree.
//!
//! Memory layout is tuned for drives with millions of entries: nodes are fixed-size
//! (56 bytes), names live in one shared buffer, and a directory's children occupy a
//! contiguous slice of one shared index array instead of a `Vec` per node.

use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub type NodeId = u32;
pub const ROOT: NodeId = 0;
const NO_PARENT: NodeId = NodeId::MAX;
/// `mtime` of an entry whose modification time is unknown.
pub const NO_TIME: i64 = i64::MIN;

pub struct Node {
    name_offset: u64,
    /// Total bytes: the file length, or the recursive sum for directories.
    pub size: u64,
    /// Bytes allocated on disk (see [`crate::listing::Item::allocated`]), summed for directories.
    pub allocated: u64,
    /// Unix seconds of the file mtime, or the newest mtime below a directory.
    mtime: i64,
    parent: NodeId,
    first_child: u32,
    child_count: u32,
    /// Recursive file count (0 for files).
    pub files: u32,
    /// Recursive subdirectory count (0 for files).
    pub dirs: u32,
    name_len: u16,
    pub is_dir: bool,
    /// The directory (or part of it) could not be read.
    pub error: bool,
}

const _: () = assert!(std::mem::size_of::<Node>() == 56);

impl Node {
    pub fn parent(&self) -> Option<NodeId> {
        (self.parent != NO_PARENT).then_some(self.parent)
    }

    pub fn modified(&self) -> Option<SystemTime> {
        match self.mtime {
            NO_TIME => None,
            s if s >= 0 => Some(UNIX_EPOCH + Duration::from_secs(s as u64)),
            s => UNIX_EPOCH.checked_sub(Duration::from_secs(s.unsigned_abs())),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum SortKey {
    Name,
    Size,
    Allocated,
    Files,
    Folders,
    Modified,
}

/// Order of every directory's children in a freshly built [`Tree`]: key and descending.
pub const INITIAL_SORT: (SortKey, bool) = (SortKey::Allocated, true);

pub struct ExtStat {
    pub ext: String,
    pub bytes: u64,
    pub files: u64,
}

pub struct SubtreeStats {
    /// Sorted by allocated bytes, descending.
    pub extensions: Vec<ExtStat>,
    /// Files using the most disk space, descending.
    pub largest: Vec<NodeId>,
}

pub struct Tree {
    /// `nodes[ROOT]` is the scanned directory; its name is the full root path.
    nodes: Vec<Node>,
    names: String,
    /// Children of node `n` are `child_order[first_child .. first_child + child_count]`.
    child_order: Vec<NodeId>,
    pub root_path: PathBuf,
    /// Directories or entries that could not be read.
    pub errors: u64,
    pub elapsed: Duration,
    /// Read from the NTFS master file table rather than by listing directories.
    pub from_mft: bool,
}

impl Tree {
    #[inline]
    pub fn node(&self, id: NodeId) -> &Node {
        &self.nodes[id as usize]
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn name(&self, id: NodeId) -> &str {
        let n = self.node(id);
        &self.names[n.name_offset as usize..n.name_offset as usize + n.name_len as usize]
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        let n = self.node(id);
        &self.child_order[n.first_child as usize..(n.first_child + n.child_count) as usize]
    }

    /// Extension of a file as written on disk; `None` for directories and extensionless files.
    pub fn extension(&self, id: NodeId) -> Option<&str> {
        if self.node(id).is_dir {
            return None;
        }
        match self.name(id).rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => Some(ext),
            _ => None,
        }
    }

    pub fn path(&self, id: NodeId) -> PathBuf {
        let mut names: Vec<&str> = self
            .ancestors_inclusive(id)
            .filter(|&a| a != ROOT)
            .map(|a| self.name(a))
            .collect();
        names.reverse();
        let mut path = self.root_path.clone();
        path.extend(names);
        path
    }

    /// `id`, its parent, …, up to and including the root.
    pub fn ancestors_inclusive(&self, id: NodeId) -> impl Iterator<Item = NodeId> + '_ {
        std::iter::successors(Some(id), |&n| self.node(n).parent())
    }

    /// Nearest directory: `id` itself if it is a directory, otherwise its parent.
    pub fn dir_of(&self, id: NodeId) -> NodeId {
        let node = self.node(id);
        if node.is_dir { id } else { node.parent().unwrap_or(ROOT) }
    }

    pub fn sort_children(&mut self, id: NodeId, key: SortKey, descending: bool) {
        let n = &self.nodes[id as usize];
        let range = n.first_child as usize..(n.first_child + n.child_count) as usize;
        let (nodes, names) = (&self.nodes, &self.names);
        let name = |i: NodeId| {
            let n = &nodes[i as usize];
            &names[n.name_offset as usize..n.name_offset as usize + n.name_len as usize]
        };
        self.child_order[range].sort_unstable_by(|&a, &b| {
            let (x, y) = (&nodes[a as usize], &nodes[b as usize]);
            let ord = match key {
                SortKey::Name => cmp_name(name(a), name(b)),
                SortKey::Size => x.size.cmp(&y.size),
                SortKey::Allocated => x.allocated.cmp(&y.allocated),
                SortKey::Files => x.files.cmp(&y.files),
                SortKey::Folders => x.dirs.cmp(&y.dirs),
                SortKey::Modified => x.mtime.cmp(&y.mtime),
            };
            let ord = if descending { ord.reverse() } else { ord };
            // By name, folders come first in both directions.
            let ord = if key == SortKey::Name { y.is_dir.cmp(&x.is_dir).then(ord) } else { ord };
            ord.then_with(|| cmp_name(name(a), name(b)))
        });
    }

    /// File-type breakdown and the `top_n` files using the most disk space below `id`.
    #[cfg(test)]
    pub fn subtree_stats(&self, id: NodeId, top_n: usize) -> SubtreeStats {
        let mut job = StatsJob::new(id, top_n);
        loop {
            if let Some(stats) = job.step(self, usize::MAX) {
                return stats;
            }
        }
    }
}

/// [`SubtreeStats`] computed in slices, so a huge subtree does not stall the UI for one frame.
/// Weighted by allocated size, so cloud-only placeholders do not dominate.
pub struct StatsJob {
    root: NodeId,
    top_n: usize,
    stack: Vec<NodeId>,
    by_ext: HashMap<String, (u64, u64)>,
    heap: BinaryHeap<Reverse<(u64, NodeId)>>,
}

impl StatsJob {
    pub fn new(root: NodeId, top_n: usize) -> Self {
        Self {
            root,
            top_n,
            stack: vec![root],
            by_ext: HashMap::new(),
            heap: BinaryHeap::with_capacity(top_n + 1),
        }
    }

    pub fn root(&self) -> NodeId {
        self.root
    }

    /// Visits at most `budget` nodes; returns the result once the whole subtree is done.
    /// Node ids stay valid when the tree view re-sorts children, so `tree` may change in between.
    pub fn step(&mut self, tree: &Tree, budget: usize) -> Option<SubtreeStats> {
        for _ in 0..budget {
            let Some(n) = self.stack.pop() else { break };
            let node = tree.node(n);
            if node.is_dir {
                self.stack.extend_from_slice(tree.children(n));
                continue;
            }
            let ext = tree.extension(n).unwrap_or("");
            // Avoid allocating for the common already-lower-case case.
            let entry = if ext.bytes().any(|b| b.is_ascii_uppercase()) {
                self.by_ext.entry(ext.to_ascii_lowercase()).or_default()
            } else if let Some(e) = self.by_ext.get_mut(ext) {
                e
            } else {
                self.by_ext.entry(ext.to_owned()).or_default()
            };
            entry.0 += node.allocated;
            entry.1 += 1;

            if self.top_n > 0 {
                self.heap.push(Reverse((node.allocated, n)));
                if self.heap.len() > self.top_n {
                    self.heap.pop();
                }
            }
        }
        if !self.stack.is_empty() {
            return None;
        }

        let mut extensions: Vec<ExtStat> = std::mem::take(&mut self.by_ext)
            .into_iter()
            .map(|(ext, (bytes, files))| ExtStat { ext, bytes, files })
            .collect();
        extensions.sort_unstable_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.ext.cmp(&b.ext)));

        let mut largest: Vec<(u64, NodeId)> =
            std::mem::take(&mut self.heap).into_iter().map(|Reverse(e)| e).collect();
        largest.sort_unstable_by(|a, b| b.cmp(a));

        Some(SubtreeStats {
            extensions,
            largest: largest.into_iter().map(|(_, n)| n).collect(),
        })
    }
}

/// Case-insensitive name order, without allocating.
fn cmp_name(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        a.bytes()
            .map(|c| c.to_ascii_lowercase())
            .cmp(b.bytes().map(|c| c.to_ascii_lowercase()))
    } else {
        a.chars()
            .flat_map(char::to_lowercase)
            .cmp(b.chars().flat_map(char::to_lowercase))
    }
}

pub fn unix_secs(time: Option<SystemTime>) -> i64 {
    match time.map(|t| t.duration_since(UNIX_EPOCH)) {
        None => NO_TIME,
        Some(Ok(d)) => d.as_secs().min(i64::MAX as u64) as i64,
        Some(Err(e)) => -(e.duration().as_secs().min(i64::MAX as u64) as i64),
    }
}

/// Fields of a new entry; aggregates of directories are filled in by [`TreeBuilder::finish_dir`].
pub struct Entry<'a> {
    pub name: &'a str,
    pub size: u64,
    pub allocated: u64,
    pub mtime: i64,
    pub is_dir: bool,
    pub error: bool,
}

/// Builds a [`Tree`] top-down: create a directory's children as one contiguous block,
/// then descend into each child directory, then `finish_dir` to aggregate.
pub struct TreeBuilder {
    nodes: Vec<Node>,
    names: String,
}

impl TreeBuilder {
    pub fn new(capacity: usize, root: Entry) -> Self {
        let mut b = Self { nodes: Vec::with_capacity(capacity), names: String::new() };
        b.push(root, NO_PARENT);
        b
    }

    fn push(&mut self, e: Entry, parent: NodeId) -> NodeId {
        let id = self.nodes.len() as NodeId;
        let name_offset = self.names.len() as u64;
        // A root path may exceed u16; components never do (255 UTF-16 units).
        let name = &e.name[..floor_char_boundary(e.name, u16::MAX as usize)];
        self.names.push_str(name);
        self.nodes.push(Node {
            name_offset,
            size: e.size,
            allocated: e.allocated,
            mtime: e.mtime,
            parent,
            first_child: 0,
            child_count: 0,
            files: 0,
            dirs: 0,
            name_len: name.len() as u16,
            is_dir: e.is_dir,
            error: e.error,
        });
        id
    }

    /// Appends all children of `parent` (which must have none yet); returns the first child's id.
    pub fn add_children<'a>(&mut self, parent: NodeId, children: impl IntoIterator<Item = Entry<'a>>) -> NodeId {
        let first = self.nodes.len() as NodeId;
        for child in children {
            self.push(child, parent);
        }
        let count = self.nodes.len() as u32 - first;
        let node = &mut self.nodes[parent as usize];
        node.first_child = first;
        node.child_count = count;
        first
    }

    /// Sums sizes, counts and newest mtime of `dir`'s children (already finished) into `dir`.
    pub fn finish_dir(&mut self, dir: NodeId) {
        let node = &self.nodes[dir as usize];
        let range = node.first_child as usize..(node.first_child + node.child_count) as usize;
        let (mut size, mut allocated, mut files, mut dirs, mut mtime) = (0u64, 0u64, 0u32, 0u32, node.mtime);
        for c in &self.nodes[range] {
            size += c.size;
            allocated += c.allocated;
            mtime = mtime.max(c.mtime);
            if c.is_dir {
                files += c.files;
                dirs += c.dirs + 1;
            } else {
                files += 1;
            }
        }
        let node = &mut self.nodes[dir as usize];
        (node.size, node.allocated, node.files, node.dirs, node.mtime) = (size, allocated, files, dirs, mtime);
    }

    /// Children come out sorted by [`INITIAL_SORT`].
    pub fn finish(mut self, root_path: PathBuf, errors: u64, elapsed: Duration) -> Tree {
        self.nodes.shrink_to_fit();
        self.names.shrink_to_fit();
        let mut tree = Tree {
            child_order: (0..self.nodes.len() as NodeId).collect(),
            nodes: self.nodes,
            names: self.names,
            root_path,
            errors,
            elapsed,
            from_mft: false,
        };
        for id in 0..tree.nodes.len() as NodeId {
            if tree.node(id).child_count > 1 {
                tree.sort_children(id, INITIAL_SORT.0, INITIAL_SORT.1);
            }
        }
        tree
    }
}

fn floor_char_boundary(s: &str, max: usize) -> usize {
    if s.len() <= max {
        return s.len();
    }
    (0..=max).rev().find(|&i| s.is_char_boundary(i)).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file<'a>(name: &'a str, size: u64, allocated: u64, mtime: i64) -> Entry<'a> {
        Entry { name, size, allocated, mtime, is_dir: false, error: false }
    }

    fn dir(name: &str) -> Entry<'_> {
        Entry { name, size: 0, allocated: 0, mtime: NO_TIME, is_dir: true, error: false }
    }

    /// root/{b.TXT, a/{x.txt}, .bashrc, Makefile, c.tar.gz}
    fn sample() -> Tree {
        let mut b = TreeBuilder::new(0, dir("root"));
        let first = b.add_children(
            ROOT,
            [
                file("b.TXT", 30, 4096, 300),
                dir("a"),
                file(".bashrc", 5, 0, 100),
                file("Makefile", 10, 4096, 200),
                file("c.tar.gz", 20, 8192, NO_TIME),
            ],
        );
        let a = first + 1;
        b.add_children(a, [file("x.txt", 1, 4096, 400)]);
        b.finish_dir(a);
        b.finish_dir(ROOT);
        b.finish(PathBuf::from("root"), 0, Duration::ZERO)
    }

    fn order(tree: &Tree) -> Vec<&str> {
        tree.children(ROOT).iter().map(|&c| tree.name(c)).collect()
    }

    fn find(tree: &Tree, name: &str) -> NodeId {
        (0..tree.len() as NodeId).find(|&i| tree.name(i) == name).unwrap()
    }

    #[test]
    fn aggregates_and_sorts_like_the_builder_promises() {
        let mut tree = sample();
        let root = tree.node(ROOT);
        assert_eq!((root.size, root.allocated, root.files, root.dirs), (66, 20_480, 5, 1));
        let a = tree.node(find(&tree, "a"));
        assert_eq!(a.modified(), Some(UNIX_EPOCH + Duration::from_secs(400)), "newest below");
        assert_eq!(tree.node(find(&tree, "c.tar.gz")).modified(), None);

        // INITIAL_SORT, ties broken by name.
        assert_eq!(order(&tree), ["c.tar.gz", "a", "b.TXT", "Makefile", ".bashrc"]);

        let mut sorted = |key, descending| {
            tree.sort_children(ROOT, key, descending);
            order(&tree).join(" ")
        };
        assert_eq!(sorted(SortKey::Size, false), "a .bashrc Makefile c.tar.gz b.TXT");
        assert_eq!(sorted(SortKey::Size, true), "b.TXT c.tar.gz Makefile .bashrc a");
        assert_eq!(sorted(SortKey::Name, false), "a .bashrc b.TXT c.tar.gz Makefile", "case-insensitive");
        assert_eq!(sorted(SortKey::Name, true), "a Makefile c.tar.gz b.TXT .bashrc", "folders first");
        assert_eq!(sorted(SortKey::Modified, false), "c.tar.gz .bashrc Makefile b.TXT a", "unknown first");
        assert_eq!(sorted(SortKey::Files, true), "a .bashrc b.TXT c.tar.gz Makefile", "ties by name");
    }

    #[test]
    fn names_extensions_and_paths() {
        let tree = sample();
        let ext = |name| tree.extension(find(&tree, name));
        assert_eq!(ext("c.tar.gz"), Some("gz"));
        assert_eq!(ext("b.TXT"), Some("TXT"));
        assert_eq!(ext(".bashrc"), None, "dotfile");
        assert_eq!(ext("Makefile"), None);
        assert_eq!(ext("a"), None, "folder");
        let x = find(&tree, "x.txt");
        assert_eq!(tree.path(x), PathBuf::from("root").join("a").join("x.txt"));
        assert_eq!(tree.dir_of(x), find(&tree, "a"));
        assert_eq!(tree.dir_of(find(&tree, "a")), find(&tree, "a"));
    }

    #[test]
    fn subtree_stats_by_type_and_size() {
        let tree = sample();
        let stats = tree.subtree_stats(ROOT, 1);
        let exts: Vec<_> = stats.extensions.iter().map(|e| (e.ext.as_str(), e.bytes, e.files)).collect();
        // Case-folded, by allocated bytes then name; extensionless and dotfiles share "".
        assert_eq!(exts, [("gz", 8192, 1), ("txt", 8192, 2), ("", 4096, 2)]);
        assert_eq!(stats.largest, [find(&tree, "c.tar.gz")]);

        assert!(tree.subtree_stats(ROOT, 0).largest.is_empty());
        let x = find(&tree, "x.txt");
        let one = tree.subtree_stats(x, 10);
        assert_eq!((one.extensions.len(), one.largest.as_slice()), (1, [x].as_slice()), "a file on its own");
    }

    #[test]
    fn long_names_are_cut_on_a_char_boundary() {
        assert_eq!(floor_char_boundary("aé", 2), 1);
        assert_eq!(floor_char_boundary("abc", 5), 3);
    }
}
