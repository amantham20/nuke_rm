//! Walks targets and works out exactly what may be deleted.

use std::{
    cmp::Reverse,
    fs::{self, Metadata},
    io,
    os::unix::fs::MetadataExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Error, Result, bail};
use walkdir::WalkDir;

use crate::{filter::Filter, paths};

/// Directory handles kept open while walking. walkdir has no limit by default,
/// which fails on trees deeper than the descriptor limit (256 on macOS).
const MAX_OPEN_DIRS: usize = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Regular file: the only kind that is ever shredded.
    File,
    Dir,
    /// Symlink, socket, fifo, device: only ever unlinked, never followed.
    Other,
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub path: PathBuf,
    pub kind: Kind,
    /// Bytes; 0 for directories.
    pub size: u64,
    /// Index of the parent directory in [`Selection::entries`]. Always smaller
    /// than this entry's own index. `None` for a target itself.
    pub parent: Option<usize>,
    pub selected: bool,
}

/// Everything found under the targets, parents before children.
///
/// Invariant after [`Selection::settle`]: a directory is selected only if
/// everything inside it is selected too, so removing a selected directory can
/// never take along something the user excluded or declined.
#[derive(Debug, Default)]
pub struct Selection {
    pub entries: Vec<Entry>,
    /// The contents were narrowed (filter or interactive), so a directory must
    /// be re-checked for newcomers right before it is moved as a whole.
    pub narrowed: bool,
    /// Problems met while walking, for display.
    pub warnings: Vec<String>,
}

impl Selection {
    /// Scans `root` (absolute) and appends the result.
    ///
    /// * A missing path is an error whose root cause is the `io::Error`.
    /// * Without `recursive`, a directory is accepted only when empty;
    ///   otherwise the error says to use `-r`.
    /// * An excluded directory protects everything inside it.
    /// * `trash_root` is never entered or selected, and a target at or inside
    ///   it is an error pointing to `--empty-trash`.
    /// * Symlinks are never followed.
    pub fn add(
        &mut self,
        root: &Path,
        recursive: bool,
        filter: &Filter,
        trash_root: Option<&Path>,
    ) -> Result<()> {
        let cannot_access = || format!("cannot access '{}'", root.display());
        let root_meta = fs::symlink_metadata(root).with_context(cannot_access)?;
        let trash = TrashRoot::new(trash_root);
        if trash.contains(root, &root_meta) {
            bail!(
                "'{}' belongs to the trash; use --empty-trash to empty it",
                root.display()
            );
        }
        if root_meta.is_dir() && !recursive && !is_empty_dir(root).with_context(cannot_access)? {
            bail!(
                "'{}' is a directory; use -r to delete it and its contents",
                root.display()
            );
        }

        let start = self.entries.len();
        let active = filter.is_active();
        // The directories from the root down to the current one.
        let mut parents: Vec<usize> = Vec::new();
        let mut walk = WalkDir::new(root)
            .follow_root_links(false)
            .max_open(MAX_OPEN_DIRS)
            .max_depth(if recursive { usize::MAX } else { 0 })
            .sort_by_file_name()
            .into_iter();

        while let Some(item) = walk.next() {
            let item = match item {
                Ok(item) => item,
                // Nothing was appended yet: the root has just disappeared.
                Err(error) if self.entries.len() == start => {
                    return Err(Error::new(io::Error::from(error)).context(cannot_access()));
                }
                Err(error) => {
                    self.incomplete(&error, &parents, active);
                    continue;
                }
            };
            parents.truncate(item.depth());
            let parent = parents.last().copied();
            // What the walker takes it for, and so whether it would descend.
            let walks_into = item.file_type().is_dir();
            let walked_kind = Kind::new(walks_into, item.file_type().is_file());
            let path = item.into_path();

            let meta = match parent {
                None => Ok(root_meta.clone()),
                Some(_) => fs::symlink_metadata(&path),
            };
            let (kind, size, protected, selected) = match &meta {
                Ok(meta) => {
                    let kind = Kind::new(meta.is_dir(), meta.is_file());
                    let size = if meta.is_dir() { 0 } else { meta.len() };
                    let protected = trash.is(&path, meta) || filter.excludes(&path, root);
                    let selected = !protected && filter.accepts(&path, root, meta);
                    (kind, size, protected, selected)
                }
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    // Deleted in the meantime. For anything but a directory,
                    // this call would skip the remaining siblings.
                    if walks_into {
                        walk.skip_current_dir();
                    }
                    continue;
                }
                Err(error) => {
                    self.warnings
                        .push(format!("cannot access '{}': {error}", path.display()));
                    let protected = Some(&*path) == trash_root || filter.excludes(&path, root);
                    (walked_kind, 0, protected, !protected && !active)
                }
            };
            let replaced = kind == Kind::Dir && !walks_into;
            if replaced {
                self.warnings
                    .push(format!("'{}' changed while scanning", path.display()));
            }
            if walks_into {
                if protected || kind != Kind::Dir {
                    walk.skip_current_dir();
                }
                parents.push(self.entries.len());
            }
            self.entries.push(Entry {
                path,
                kind,
                size,
                parent,
                selected: selected && !replaced,
            });
        }

        if filter.size.is_some() {
            self.deselect_empty_dirs(start);
        }
        self.narrowed |= active;
        self.settle_from(start);
        Ok(())
    }

    /// Records that a directory could not be read (completely). Without a
    /// filter everything in it is to be deleted anyway; otherwise it may hold
    /// something that the filter would have kept.
    fn incomplete(&mut self, error: &walkdir::Error, parents: &[usize], filtered: bool) {
        let reason = error
            .io_error()
            .map_or_else(|| error.to_string(), ToString::to_string);
        let path = error.path();
        self.warnings.push(match path {
            Some(path) => format!("cannot read '{}': {reason}", path.display()),
            None => format!("cannot read a directory: {reason}"),
        });
        if !filtered {
            return;
        }
        match parents
            .iter()
            .rposition(|&i| Some(&*self.entries[i].path) == path)
        {
            Some(at) => self.entries[parents[at]].selected = false,
            None => parents
                .iter()
                .for_each(|&i| self.entries[i].selected = false),
        }
    }

    /// An empty directory has no size to compare, so `--size` does not ask for
    /// it to go.
    fn deselect_empty_dirs(&mut self, start: usize) {
        for i in start..self.entries.len() {
            // The first child, if any, comes right after its directory.
            let has_child = self
                .entries
                .get(i + 1)
                .is_some_and(|next| next.parent == Some(i));
            if self.entries[i].kind == Kind::Dir && !has_child {
                self.entries[i].selected = false;
            }
        }
    }

    /// Deselects every entry for which `keep` is true, and everything below it.
    /// Returns the paths for which that made a difference.
    pub fn protect(&mut self, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
        // For each entry, the topmost protected one it is in. Entries that are
        // not selected count too: a filter may have passed over a protected
        // directory but picked something inside it.
        let mut protector: Vec<Option<usize>> = Vec::with_capacity(self.entries.len());
        let mut spared = vec![false; self.entries.len()];
        for (index, entry) in self.entries.iter_mut().enumerate() {
            let top = entry
                .parent
                .and_then(|parent| protector[parent])
                .or_else(|| keep(&entry.path).then_some(index));
            if let Some(top) = top {
                spared[top] |= entry.selected;
                entry.selected = false;
            }
            protector.push(top);
        }
        let kept: Vec<_> = (self.entries.iter().zip(spared))
            .filter(|(_, spared)| *spared)
            .map(|(entry, _)| entry.path.clone())
            .collect();
        if !kept.is_empty() {
            self.narrowed = true;
            self.settle();
        }
        kept
    }

    /// Re-establishes the invariant after entries were deselected.
    pub fn settle(&mut self) {
        self.settle_from(0);
    }

    /// Parents precede their children, so one backward pass reaches them all.
    fn settle_from(&mut self, start: usize) {
        for i in (start..self.entries.len()).rev() {
            if let Entry {
                selected: false,
                parent: Some(parent),
                ..
            } = self.entries[i]
            {
                self.entries[parent].selected = false;
            }
        }
    }

    pub fn selected(&self) -> impl Iterator<Item = &Entry> {
        self.entries.iter().filter(|e| e.selected)
    }

    /// Indices of selected entries, deepest first, then by path: children
    /// always come before their directory.
    pub fn deletion_order(&self) -> Vec<usize> {
        let mut depths: Vec<usize> = Vec::with_capacity(self.entries.len());
        for entry in &self.entries {
            depths.push(match entry.parent {
                Some(parent) => depths[parent] + 1,
                None => entry.path.components().count(),
            });
        }
        let mut order: Vec<usize> = (0..self.entries.len())
            .filter(|&i| self.entries[i].selected)
            .collect();
        order.sort_by_key(|&i| (Reverse(depths[i]), self.entries[i].path.as_os_str()));
        order
    }
}

impl Kind {
    fn new(is_dir: bool, is_file: bool) -> Self {
        match (is_dir, is_file) {
            (true, _) => Self::Dir,
            (_, true) => Self::File,
            _ => Self::Other,
        }
    }
}

fn is_empty_dir(path: &Path) -> io::Result<bool> {
    fs::read_dir(path)?
        .next()
        .transpose()
        .map(|entry| entry.is_none())
}

/// Recognises the trash directory under any name: through a symlink, a bind
/// mount, or different case on macOS.
struct TrashRoot<'a> {
    path: Option<&'a Path>,
    /// Device and inode of the path itself and, for a symlink, of its target.
    ids: Vec<(u64, u64)>,
}

impl<'a> TrashRoot<'a> {
    fn new(path: Option<&'a Path>) -> Self {
        let metas = path.map(|p| [fs::symlink_metadata(p), fs::metadata(p)]);
        let ids = metas
            .into_iter()
            .flatten()
            .flatten()
            .map(|m| (m.dev(), m.ino()))
            .collect();
        Self { path, ids }
    }

    fn is(&self, path: &Path, meta: &Metadata) -> bool {
        Some(path) == self.path || self.ids.contains(&(meta.dev(), meta.ino()))
    }

    /// True if `path` is the trash or something in it.
    fn contains(&self, path: &Path, meta: &Metadata) -> bool {
        self.path.is_some_and(|trash| path.starts_with(trash))
            || self.is(path, meta)
            || (!self.ids.is_empty()
                && paths::resolve_parent(path)
                    .ancestors()
                    .skip(1)
                    .any(|dir| fs::metadata(dir).is_ok_and(|meta| self.is(dir, &meta))))
    }
}

#[cfg(test)]
mod tests {
    use std::{os::unix::fs::symlink, time::Instant};

    use super::*;
    use crate::{paths::compile_glob, units::SizeFilter};

    /// Files with their contents; a name ending in `/` is a directory.
    fn tree(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let guard = tempfile::tempdir().unwrap();
        let dir = guard.path().canonicalize().unwrap();
        for (name, content) in files {
            let path = dir.join(name);
            if name.ends_with('/') {
                fs::create_dir_all(path).unwrap();
            } else {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(path, content).unwrap();
            }
        }
        (guard, dir)
    }

    fn scan(root: &Path, filter: &Filter, trash: Option<&Path>) -> Selection {
        let mut selection = Selection::default();
        selection.add(root, true, filter, trash).unwrap();
        check(&selection);
        selection
    }

    /// The documented invariants.
    fn check(selection: &Selection) {
        for (i, entry) in selection.entries.iter().enumerate() {
            if let Some(parent) = entry.parent {
                let dir = &selection.entries[parent];
                assert!(parent < i && dir.kind == Kind::Dir);
                assert_eq!(entry.path.parent(), Some(&*dir.path));
                assert!(entry.selected || !dir.selected, "{}", dir.path.display());
            }
        }
        let order = selection.deletion_order();
        assert_eq!(order.len(), selection.selected().count());
        let mut position = vec![usize::MAX; selection.entries.len()];
        for (at, &i) in order.iter().enumerate() {
            position[i] = at;
        }
        for &i in &order {
            if let Some(parent) = selection.entries[i].parent {
                assert!(position[i] < position[parent]);
            }
        }
    }

    fn names(dir: &Path, selection: &Selection, selected: bool) -> Vec<String> {
        let mut names: Vec<_> = selection
            .entries
            .iter()
            .filter(|e| e.selected == selected)
            .map(|e| {
                e.path
                    .strip_prefix(dir)
                    .unwrap()
                    .to_str()
                    .unwrap()
                    .to_owned()
            })
            .collect();
        names.sort();
        names
    }

    fn excluding(pattern: &str) -> Filter {
        Filter {
            exclude: vec![compile_glob(pattern).unwrap()],
            ..Filter::default()
        }
    }

    fn error(root: &Path, recursive: bool, trash: Option<&Path>) -> Error {
        let mut selection = Selection::default();
        let error = selection
            .add(root, recursive, &excluding("x"), trash)
            .unwrap_err();
        assert!(selection.entries.is_empty() && selection.warnings.is_empty());
        assert!(!selection.narrowed);
        error
    }

    #[test]
    fn whole_tree() {
        let (_guard, dir) = tree(&[("t/a", "123"), ("t/sub/b", "4"), ("t/empty/", "")]);
        symlink("a", dir.join("t/link")).unwrap();
        let selection = scan(&dir.join("t"), &Filter::default(), None);

        let all = ["t", "t/a", "t/empty", "t/link", "t/sub", "t/sub/b"];
        assert_eq!(names(&dir, &selection, true), all);
        assert!(!selection.narrowed && selection.warnings.is_empty());
        let get = |name: &str| {
            let entry = selection
                .entries
                .iter()
                .find(|e| e.path == dir.join(name))
                .unwrap();
            (entry.kind, entry.size)
        };
        assert_eq!(get("t"), (Kind::Dir, 0));
        assert_eq!(get("t/a"), (Kind::File, 3));
        assert_eq!(get("t/link"), (Kind::Other, 1));
        assert_eq!(selection.entries[0].parent, None);

        let order: Vec<_> = selection
            .deletion_order()
            .into_iter()
            .map(|i| {
                selection.entries[i]
                    .path
                    .strip_prefix(&dir)
                    .unwrap()
                    .to_str()
                    .unwrap()
            })
            .collect();
        assert_eq!(order, ["t/sub/b", "t/a", "t/empty", "t/link", "t/sub", "t"]);
    }

    #[test]
    fn symlinks_are_not_followed() {
        let (_guard, dir) = tree(&[("real/a", "1"), ("t/", "")]);
        symlink("../real", dir.join("t/link")).unwrap();
        symlink("t", dir.join("top")).unwrap();
        symlink("nowhere", dir.join("dangling")).unwrap();

        let inner = scan(&dir.join("t"), &Filter::default(), None);
        assert_eq!(names(&dir, &inner, true), ["t", "t/link"]);
        for name in ["top", "dangling"] {
            let mut selection = Selection::default();
            selection
                .add(&dir.join(name), false, &Filter::default(), None)
                .unwrap();
            assert_eq!(names(&dir, &selection, true), [name]);
            assert_eq!(selection.entries[0].kind, Kind::Other);
        }
    }

    #[test]
    fn missing_path_keeps_the_io_error() {
        let (_guard, dir) = tree(&[]);
        let error = error(&dir.join("missing"), true, None);
        let cause = error.root_cause().downcast_ref::<io::Error>().unwrap();
        assert_eq!(cause.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn directory_needs_recursive_unless_empty() {
        let (_guard, dir) = tree(&[("full/a", "1"), ("empty/", "")]);
        assert!(
            error(&dir.join("full"), false, None)
                .to_string()
                .contains("-r")
        );

        let mut selection = Selection::default();
        selection
            .add(&dir.join("empty"), false, &Filter::default(), None)
            .unwrap();
        assert_eq!(names(&dir, &selection, true), ["empty"]);
    }

    #[test]
    fn excluded_file_keeps_its_ancestors() {
        let (_guard, dir) = tree(&[("t/a/b/keep", "1"), ("t/a/x", "1"), ("t/c/y", "1")]);
        let selection = scan(&dir.join("t"), &excluding("keep"), None);
        assert!(selection.narrowed);
        assert_eq!(names(&dir, &selection, true), ["t/a/x", "t/c", "t/c/y"]);
        assert_eq!(
            names(&dir, &selection, false),
            ["t", "t/a", "t/a/b", "t/a/b/keep"]
        );
    }

    #[test]
    fn excluded_directory_protects_its_contents() {
        let (_guard, dir) = tree(&[("t/keep/sub/a", "1"), ("t/b", "1"), ("t/z/c", "1")]);
        for pattern in ["keep", "keep/", "t/keep", "keep/**"] {
            let selection = scan(&dir.join("t"), &excluding(pattern), None);
            assert_eq!(
                names(&dir, &selection, true),
                ["t/b", "t/z", "t/z/c"],
                "{pattern}"
            );
        }
        let selection = scan(&dir.join("t"), &excluding("t"), None);
        assert_eq!(names(&dir, &selection, false), ["t"]);
        assert_eq!(selection.entries.len(), 1);
    }

    #[test]
    fn size_filter_and_directories() {
        let files = [
            ("t/big/a", "12345"),
            ("t/mixed/a", "12345"),
            ("t/mixed/b", "1"),
            ("t/e/f/", ""),
        ];
        let (_guard, dir) = tree(&files);
        let filter = Filter {
            size: Some(SizeFilter::LargerThan(2)),
            ..Filter::default()
        };
        let selection = scan(&dir.join("t"), &filter, None);
        assert_eq!(
            names(&dir, &selection, true),
            ["t/big", "t/big/a", "t/mixed/a"]
        );

        let mut selection = Selection::default();
        selection
            .add(&dir.join("t/e/f"), false, &filter, None)
            .unwrap();
        assert_eq!(selection.selected().count(), 0);
    }

    #[test]
    fn directories_have_to_match_too() {
        let (_guard, dir) = tree(&[("t/x.log", "1"), ("t/d.log/y.log", "1"), ("t/z", "1")]);
        let filter = Filter {
            include: vec![compile_glob("*.log").unwrap()],
            ..Filter::default()
        };
        let selection = scan(&dir.join("t"), &filter, None);
        assert_eq!(
            names(&dir, &selection, true),
            ["t/d.log", "t/d.log/y.log", "t/x.log"]
        );
    }

    #[test]
    fn trash_is_skipped() {
        let (_guard, dir) = tree(&[("h/trash/files/a", "1"), ("h/b", "1"), ("h/z/c", "1")]);
        let trash = dir.join("h/trash");
        let selection = scan(&dir.join("h"), &Filter::default(), Some(&trash));
        assert_eq!(names(&dir, &selection, true), ["h/b", "h/z", "h/z/c"]);
        assert_eq!(names(&dir, &selection, false), ["h", "h/trash"]);

        symlink("h", dir.join("alias")).unwrap();
        for target in [
            "h/trash",
            "h/trash/files",
            "h/trash/files/a",
            "alias/trash/files/a",
        ] {
            let error = error(&dir.join(target), true, Some(&trash)).to_string();
            assert!(error.contains("--empty-trash"), "{error}");
        }
        // Only unlinks the link.
        symlink("h/trash", dir.join("shortcut")).unwrap();
        let link = scan(&dir.join("shortcut"), &Filter::default(), Some(&trash));
        assert_eq!(link.selected().count(), 1);
    }

    #[test]
    fn symlinked_trash_is_skipped() {
        let (_guard, dir) = tree(&[("big/trash/files/a", "1"), ("big/b", "1"), ("h/c", "1")]);
        let trash = dir.join("h/trash");
        symlink(dir.join("big/trash"), &trash).unwrap();

        let big = scan(&dir.join("big"), &Filter::default(), Some(&trash));
        assert_eq!(names(&dir, &big, true), ["big/b"]);
        let home = scan(&dir.join("h"), &Filter::default(), Some(&trash));
        assert_eq!(names(&dir, &home, true), ["h/c"]);
        for target in ["h/trash", "big/trash", "big/trash/files/a"] {
            error(&dir.join(target), true, Some(&trash));
        }
    }

    #[test]
    fn several_targets() {
        let (_guard, dir) = tree(&[("a/x", "1"), ("b/keep", "1"), ("b/y", "1")]);
        let mut selection = Selection::default();
        selection
            .add(&dir.join("a"), true, &Filter::default(), None)
            .unwrap();
        assert!(
            selection
                .add(&dir.join("missing"), true, &Filter::default(), None)
                .is_err()
        );
        assert_eq!(selection.entries.len(), 2);
        selection
            .add(&dir.join("b"), true, &excluding("keep"), None)
            .unwrap();
        check(&selection);
        assert!(selection.narrowed);
        assert_eq!(names(&dir, &selection, true), ["a", "a/x", "b/y"]);
        assert_eq!(selection.entries[2].parent, None);
        assert_eq!(selection.entries[3].parent, Some(2));
    }

    #[test]
    fn settle_after_deselecting() {
        let (_guard, dir) = tree(&[("t/a/b/c", "1"), ("t/d/e", "1")]);
        let mut selection = scan(&dir.join("t"), &Filter::default(), None);
        let entry = selection
            .entries
            .iter_mut()
            .find(|e| e.path.ends_with("c"))
            .unwrap();
        entry.selected = false;
        selection.settle();
        check(&selection);
        assert_eq!(names(&dir, &selection, true), ["t/d", "t/d/e"]);
    }

    #[test]
    fn unreadable_directory() {
        use std::os::unix::fs::PermissionsExt;

        let (_guard, dir) = tree(&[("t/locked/a", "1"), ("t/z/b", "1")]);
        let locked = dir.join("t/locked");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::read_dir(&locked).is_ok() {
            return; // root can read everything
        }
        let plain = scan(&dir.join("t"), &Filter::default(), None);
        let filtered = scan(&dir.join("t"), &excluding("nothing"), None);
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(names(&dir, &plain, true), ["t", "t/locked", "t/z", "t/z/b"]);
        assert_eq!(names(&dir, &filtered, true), ["t/z", "t/z/b"]);
        for selection in [plain, filtered] {
            assert_eq!(selection.warnings.len(), 1);
            assert!(
                selection.warnings[0].contains("t/locked"),
                "{}",
                selection.warnings[0]
            );
        }
    }

    #[test]
    fn deep_tree() {
        let (_guard, dir) = tree(&[]);
        let depth = 4 * MAX_OPEN_DIRS;
        fs::create_dir_all(dir.join("d/".repeat(depth))).unwrap();
        let selection = scan(&dir.join("d"), &Filter::default(), None);
        assert_eq!(selection.selected().count(), depth);
        assert!(selection.warnings.is_empty());
    }

    #[test]
    fn many_targets_take_linear_time() {
        let (_guard, dir) = tree(&[("a", "1")]);
        let mut selection = Selection::default();
        let start = Instant::now();
        for _ in 0..50_000 {
            selection
                .add(&dir.join("a"), false, &Filter::default(), None)
                .unwrap();
        }
        assert_eq!(selection.entries.len(), 50_000);
        // A pass over all entries for each target would take far longer.
        assert!(start.elapsed().as_secs() < 30);
    }
}
