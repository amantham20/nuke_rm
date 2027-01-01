//! Carries out a [`Selection`]: move to trash, unlink, or shred.

use std::{
    fs::{self, OpenOptions},
    num::NonZeroUsize,
    os::unix::fs::{FileExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
};

use anyhow::{Context, Result, bail, ensure};
use walkdir::WalkDir;

use crate::{
    scan::{Entry, Kind, Selection},
    trash::Trash,
};

#[derive(Debug, Clone, Copy)]
pub enum Mode<'a> {
    Trash(&'a Trash),
    /// Unlink permanently.
    Permanent,
    /// Overwrite regular files, then unlink.
    Shred,
}

#[derive(Debug, Default)]
pub struct Report {
    /// Number of entries removed (each file and directory counts as one).
    pub deleted: usize,
    /// Entries that could not be removed, with the reason.
    pub failures: Vec<(PathBuf, anyhow::Error)>,
}

/// Deletes the selected entries with up to `workers` threads. `progress` gets
/// the number of entries just dealt with, whether or not they succeeded; over
/// the whole run it adds up to the number of selected entries.
pub fn delete(
    selection: &Selection,
    mode: Mode<'_>,
    workers: NonZeroUsize,
    progress: &(dyn Fn(u64) + Sync),
) -> Report {
    match mode {
        Mode::Trash(trash) => move_to_trash(selection, trash, workers, progress),
        Mode::Permanent => remove(selection, unlink, workers, progress),
        Mode::Shred => remove(selection, shred_and_unlink, workers, progress),
    }
}

/// A selected entry whose parent stays: it moves to the trash in one piece.
#[derive(Debug)]
struct Unit {
    /// Index of the entry in the selection.
    top: usize,
    /// Number of entries in the subtree, including the top itself.
    count: usize,
    size: u64,
    /// Something inside is not selected, so it must not be moved as a whole.
    incomplete: bool,
}

fn units(entries: &[Entry]) -> Vec<Unit> {
    let mut units: Vec<Unit> = Vec::new();
    // For each selected entry, the unit it belongs to. Parents come first, so
    // one pass is enough.
    let mut unit_of: Vec<Option<usize>> = Vec::with_capacity(entries.len());
    for (index, entry) in entries.iter().enumerate() {
        let parent_unit = entry.parent.and_then(|parent| unit_of[parent]);
        unit_of.push(match (entry.selected, parent_unit) {
            (true, Some(unit)) => {
                units[unit].count += 1;
                units[unit].size = units[unit].size.saturating_add(entry.size);
                Some(unit)
            }
            (true, None) => {
                units.push(Unit {
                    top: index,
                    count: 1,
                    size: entry.size,
                    incomplete: false,
                });
                Some(units.len() - 1)
            }
            (false, Some(unit)) => {
                units[unit].incomplete = true;
                None
            }
            (false, None) => None,
        });
    }
    units
}

fn move_to_trash(
    selection: &Selection,
    trash: &Trash,
    workers: NonZeroUsize,
    progress: &(dyn Fn(u64) + Sync),
) -> Report {
    let units = units(&selection.entries);
    let outcome = Outcome::default();
    in_parallel(&units, workers, |unit| {
        let entry = &selection.entries[unit.top];
        let result = move_unit(entry, unit, selection.narrowed, trash);
        outcome.record(unit.top, unit.count, result);
        progress(unit.count as u64);
    });
    outcome.into_report(&selection.entries)
}

fn move_unit(entry: &Entry, unit: &Unit, narrowed: bool, trash: &Trash) -> Result<()> {
    ensure!(
        !unit.incomplete,
        "it contains something that was not selected"
    );
    if narrowed && entry.kind == Kind::Dir {
        // A newcomer was never held against the filter or shown to the user.
        let mut found = 0;
        for inside in WalkDir::new(&entry.path)
            .follow_root_links(false)
            .max_open(16) // for each worker; macOS allows 256 in total
            .into_iter()
            .take(unit.count + 1)
        {
            inside.context("could not check its contents")?;
            found += 1;
        }
        ensure!(found == unit.count, "changed since it was scanned");
    }
    trash.put(&entry.path, unit.size)
}

/// Removes every non-directory with `remove_file`, then the directories.
fn remove(
    selection: &Selection,
    remove_file: fn(&Entry) -> Result<()>,
    workers: NonZeroUsize,
    progress: &(dyn Fn(u64) + Sync),
) -> Report {
    let entries = &selection.entries;
    let (dirs, files): (Vec<usize>, Vec<usize>) = (0..entries.len())
        .filter(|&index| entries[index].selected)
        .partition(|&index| entries[index].kind == Kind::Dir);

    let outcome = Outcome::default();
    in_parallel(&files, workers, |&index| {
        outcome.record(index, 1, remove_file(&entries[index]));
        progress(1);
    });

    // Directories whose contents are known to be still there.
    let mut occupied = vec![false; entries.len()];
    for (index, _) in outcome.failures().iter() {
        if let Some(parent) = entries[*index].parent {
            occupied[parent] = true;
        }
    }
    // Parents come before children, so backwards is deepest first. `remove_dir`
    // refuses a directory that something was added to in the meantime.
    for &index in dirs.iter().rev() {
        let result = if occupied[index] {
            Err(anyhow::anyhow!("something inside could not be deleted"))
        } else {
            fs::remove_dir(&entries[index].path).map_err(Into::into)
        };
        if let (Err(_), Some(parent)) = (&result, entries[index].parent) {
            occupied[parent] = true;
        }
        outcome.record(index, 1, result);
        progress(1);
    }
    outcome.into_report(entries)
}

fn unlink(entry: &Entry) -> Result<()> {
    Ok(fs::remove_file(&entry.path)?)
}

fn shred_and_unlink(entry: &Entry) -> Result<()> {
    if entry.kind == Kind::File {
        shred(&entry.path).context("could not overwrite it, so it was not deleted")?;
    }
    unlink(entry)
}

const SHRED_BUFFER: usize = 64 * 1024;

/// Overwrites a regular file in place: random data, zeros, random data.
fn shred(path: &Path) -> Result<()> {
    // The path may have been replaced since the scan: never write through a
    // symlink, and never block on (or write to) a fifo or device.
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("not a regular file any more");
    }

    let mut buffer = vec![0u8; SHRED_BUFFER];
    for random in [true, false, true] {
        if !random {
            buffer.fill(0);
        }
        let mut offset = 0;
        while offset < meta.len() {
            let left = usize::try_from(meta.len() - offset).unwrap_or(usize::MAX);
            let chunk = &mut buffer[..left.min(SHRED_BUFFER)];
            if random {
                getrandom::fill(chunk)?;
            }
            file.write_all_at(chunk, offset)?;
            offset += chunk.len() as u64;
        }
        // Without this only the last pass would ever reach the disk.
        file.sync_all()?;
    }
    Ok(())
}

/// Results gathered from all threads.
#[derive(Default)]
struct Outcome {
    deleted: AtomicUsize,
    /// By index of the entry.
    failures: Mutex<Vec<(usize, anyhow::Error)>>,
}

impl Outcome {
    fn record(&self, index: usize, count: usize, result: Result<()>) {
        match result {
            Ok(()) => {
                self.deleted.fetch_add(count, Ordering::Relaxed);
            }
            Err(error) => self.failures().push((index, error)),
        }
    }

    fn failures(&self) -> std::sync::MutexGuard<'_, Vec<(usize, anyhow::Error)>> {
        self.failures.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn into_report(self, entries: &[Entry]) -> Report {
        let mut failures = self
            .failures
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        failures.sort_by_key(|(index, _)| *index);
        Report {
            deleted: self.deleted.into_inner(),
            failures: failures
                .into_iter()
                .map(|(index, error)| (entries[index].path.clone(), error))
                .collect(),
        }
    }
}

/// Calls `work` once for each item, on up to `workers` threads.
fn in_parallel<T: Sync>(items: &[T], workers: NonZeroUsize, work: impl Fn(&T) + Sync) {
    let next = AtomicUsize::new(0);
    let run = || {
        while let Some(item) = items.get(next.fetch_add(1, Ordering::Relaxed)) {
            work(item);
        }
    };
    thread::scope(|scope| {
        // This thread works too. If the system refuses more threads, those
        // already running do the job.
        for _ in 1..workers.get().min(items.len()) {
            if thread::Builder::new().spawn_scoped(scope, run).is_err() {
                break;
            }
        }
        run();
    });
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashSet,
        os::unix::fs::{MetadataExt, symlink},
        sync::atomic::AtomicU64,
        time::{Duration, Instant},
    };

    use tempfile::TempDir;

    use super::*;

    fn workers(n: usize) -> NonZeroUsize {
        NonZeroUsize::new(n).unwrap()
    }

    /// Scans by hand, selecting everything.
    fn select(roots: &[&Path]) -> Selection {
        let mut selection = Selection::default();
        for root in roots {
            add(&mut selection.entries, root, None);
        }
        selection
    }

    fn add(entries: &mut Vec<Entry>, path: &Path, parent: Option<usize>) {
        let meta = fs::symlink_metadata(path).unwrap();
        let kind = if meta.is_dir() {
            Kind::Dir
        } else if meta.is_file() {
            Kind::File
        } else {
            Kind::Other
        };
        let index = entries.len();
        entries.push(Entry {
            path: path.to_owned(),
            kind,
            size: if meta.is_dir() { 0 } else { meta.len() },
            parent,
            selected: true,
        });
        if meta.is_dir() {
            for child in fs::read_dir(path).unwrap() {
                add(entries, &child.unwrap().path(), Some(index));
            }
        }
    }

    fn deselect(selection: &mut Selection, path: &Path) {
        let entry = selection.entries.iter_mut().find(|e| e.path == path);
        entry.unwrap().selected = false;
        selection.narrowed = true;
    }

    /// Runs and checks that progress adds up.
    fn run(selection: &Selection, mode: Mode<'_>) -> Report {
        let done = AtomicU64::new(0);
        let report = delete(selection, mode, workers(4), &|n| {
            done.fetch_add(n, Ordering::Relaxed);
        });
        let selected = selection.entries.iter().filter(|e| e.selected).count();
        assert_eq!(done.into_inner(), selected as u64);
        report
    }

    fn exists(path: &Path) -> bool {
        fs::symlink_metadata(path).is_ok()
    }

    fn tree(dir: &TempDir) -> PathBuf {
        let root = dir.path().join("tree");
        fs::create_dir_all(root.join("a/b")).unwrap();
        fs::create_dir(root.join("empty")).unwrap();
        fs::write(root.join("one"), "1").unwrap();
        fs::write(root.join("a/two"), "22").unwrap();
        fs::write(root.join("a/b/three"), "333").unwrap();
        root
    }

    fn trash(dir: &TempDir) -> Trash {
        Trash::open(&dir.path().join("trash")).unwrap()
    }

    #[test]
    fn a_directory_moves_as_one_item() {
        let dir = TempDir::new().unwrap();
        let (root, trash) = (tree(&dir), trash(&dir));
        let report = run(&select(&[&root]), Mode::Trash(&trash));
        assert_eq!(report.deleted, 7);
        assert!(report.failures.is_empty());
        assert!(!exists(&root));
        let items = trash.list().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].original_path, root);
        assert_eq!(items[0].size, 6);
    }

    #[test]
    fn a_partly_selected_tree_moves_in_pieces() {
        let dir = TempDir::new().unwrap();
        let (root, trash) = (tree(&dir), trash(&dir));
        let mut selection = select(&[&root]);
        deselect(&mut selection, &root.join("a/two"));
        deselect(&mut selection, &root.join("a"));
        deselect(&mut selection, &root);
        let report = run(&selection, Mode::Trash(&trash));
        assert_eq!(report.deleted, 4);
        assert!(report.failures.is_empty());
        assert_eq!(fs::read(root.join("a/two")).unwrap(), b"22");
        let originals: HashSet<_> = trash
            .list()
            .unwrap()
            .into_iter()
            .map(|i| i.original_path)
            .collect();
        let expected = ["one", "empty", "a/b"].map(|p| root.join(p));
        assert_eq!(originals, HashSet::from(expected));
    }

    #[test]
    fn newcomers_stop_a_narrowed_move() {
        let dir = TempDir::new().unwrap();
        let (root, trash) = (tree(&dir), trash(&dir));
        let mut selection = select(&[&root]);
        fs::write(root.join("a/new"), "").unwrap();

        selection.narrowed = true;
        let report = run(&selection, Mode::Trash(&trash));
        assert_eq!(report.deleted, 0);
        assert_eq!(report.failures.len(), 1);
        assert_eq!(report.failures[0].0, root);
        let message = report.failures[0].1.to_string();
        assert!(message.contains("changed since it was scanned"));
        assert!(exists(&root.join("a/b/three")));
        assert!(trash.is_empty().unwrap());

        fs::remove_file(root.join("a/new")).unwrap();
        fs::remove_file(root.join("one")).unwrap();
        assert_eq!(run(&selection, Mode::Trash(&trash)).failures.len(), 1);

        selection.narrowed = false;
        assert_eq!(run(&selection, Mode::Trash(&trash)).deleted, 7);
    }

    #[test]
    fn an_unsettled_selection_takes_nothing_extra() {
        let dir = TempDir::new().unwrap();
        let (root, trash) = (tree(&dir), trash(&dir));
        let mut selection = select(&[&root]);
        deselect(&mut selection, &root.join("a/b/three"));

        let report = run(&selection, Mode::Trash(&trash));
        assert_eq!((report.deleted, report.failures.len()), (0, 1));
        assert!(exists(&root.join("one")));

        let report = run(&selection, Mode::Permanent);
        assert_eq!(report.deleted, 3);
        let failed: Vec<_> = report.failures.iter().map(|f| f.0.clone()).collect();
        assert_eq!(failed.len(), 3);
        assert_eq!(failed[0], root);
        assert!(exists(&root.join("a/b/three")));
    }

    #[test]
    fn permanent_removes_everything_selected() {
        let dir = TempDir::new().unwrap();
        let root = tree(&dir);
        let other = dir.path().join("outside");
        fs::write(&other, "keep").unwrap();
        symlink(&other, root.join("link")).unwrap();
        symlink("nowhere", root.join("dangling")).unwrap();
        let report = run(&select(&[&root]), Mode::Permanent);
        assert_eq!(report.deleted, 9);
        assert!(report.failures.is_empty());
        assert!(!exists(&root));
        assert_eq!(fs::read(&other).unwrap(), b"keep");
    }

    #[test]
    fn permanent_never_removes_newcomers() {
        let dir = TempDir::new().unwrap();
        let root = tree(&dir);
        let selection = select(&[&root]);
        let new = root.join("a/new");
        fs::write(&new, "new").unwrap();
        let report = run(&selection, Mode::Permanent);
        assert_eq!(report.deleted, 5);
        let failed: Vec<_> = report.failures.iter().map(|f| f.0.clone()).collect();
        assert_eq!(failed, [root.clone(), root.join("a")]);
        assert!(exists(&new));
    }

    #[test]
    fn a_vanished_file_is_one_failure() {
        let dir = TempDir::new().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        fs::write(&a, "").unwrap();
        fs::write(&b, "").unwrap();
        let selection = select(&[&a, &b]);
        fs::remove_file(&a).unwrap();
        let trash = trash(&dir);
        for mode in [Mode::Trash(&trash), Mode::Permanent, Mode::Shred] {
            fs::write(&b, "").unwrap();
            let report = run(&selection, mode);
            assert_eq!(report.deleted, 1);
            assert_eq!(report.failures.len(), 1);
            assert_eq!(report.failures[0].0, a);
        }
    }

    #[test]
    fn shred_overwrites_the_data() {
        let dir = TempDir::new().unwrap();
        let (path, witness) = (dir.path().join("secret"), dir.path().join("witness"));
        let secret = b"secret! ".repeat(SHRED_BUFFER / 8 * 2 + 1);
        fs::write(&path, &secret).unwrap();
        // A second name for the same inode shows what happened to the data.
        fs::hard_link(&path, &witness).unwrap();
        let report = run(&select(&[&path]), Mode::Shred);
        assert_eq!(report.deleted, 1);
        assert!(!exists(&path));
        let after = fs::read(&witness).unwrap();
        assert_eq!(after.len(), secret.len());
        assert!(!after.windows(8).any(|w| w == b"secret! "));
        assert!(after[after.len() - 8..].iter().any(|&b| b != 0));
    }

    #[test]
    fn shred_never_follows_symlinks() {
        let dir = TempDir::new().unwrap();
        let (target, link) = (dir.path().join("target"), dir.path().join("link"));
        fs::write(&target, "precious").unwrap();
        symlink(&target, &link).unwrap();

        // Even if the link took the place of a regular file after the scan.
        let mut selection = select(&[&link]);
        selection.entries[0].kind = Kind::File;
        let report = run(&selection, Mode::Shred);
        assert_eq!(report.failures.len(), 1);
        assert!(exists(&link));

        let report = run(&select(&[&link]), Mode::Shred);
        assert_eq!(report.deleted, 1);
        assert!(!exists(&link));
        assert_eq!(fs::read(&target).unwrap(), b"precious");
    }

    #[test]
    fn shred_refuses_what_is_not_a_regular_file() {
        // Opens fine for writing, so only the check on the handle stops it.
        let error = shred(Path::new("/dev/null")).unwrap_err();
        assert!(error.to_string().contains("not a regular file"));
    }

    #[test]
    fn shred_handles_an_empty_file() {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("empty");
        fs::write(&path, "").unwrap();
        assert_eq!(run(&select(&[&path]), Mode::Shred).deleted, 1);
        assert!(!exists(&path));
    }

    #[test]
    fn failures_bubble_up_to_the_directories() {
        let dir = TempDir::new().unwrap();
        let root = tree(&dir);
        let locked = root.join("a");
        let selection = select(&[&root]);
        if fs::metadata(&root).unwrap().uid() == 0 {
            return; // root ignores permissions
        }
        fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o500)).unwrap();
        let report = run(&selection, Mode::Permanent);
        fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        let failed: HashSet<_> = report.failures.iter().map(|f| f.0.clone()).collect();
        let expected = ["", "a", "a/b", "a/two"].map(|p| root.join(p));
        assert_eq!(failed, HashSet::from(expected));
        assert_eq!(report.deleted, 3);
    }

    #[test]
    fn every_item_is_worked_on_once() {
        for (items, threads) in [(0, 8), (1, 8), (3, 1000), (5000, 7)] {
            let hits: Vec<_> = (0..items).map(|_| AtomicUsize::new(0)).collect();
            let used = Mutex::new(HashSet::new());
            in_parallel(&hits, workers(threads), |hit| {
                hit.fetch_add(1, Ordering::Relaxed);
                used.lock().unwrap().insert(thread::current().id());
            });
            assert!(hits.iter().all(|h| h.load(Ordering::Relaxed) == 1));
            assert!(used.into_inner().unwrap().len() <= threads.min(items));
        }
    }

    #[test]
    fn many_entries_take_linear_time() {
        let entry = |path: PathBuf, kind, parent| Entry {
            path,
            kind,
            size: 1,
            parent,
            selected: true,
        };
        // A long chain of directories, each with one file.
        let mut entries = vec![entry("/no/such/root".into(), Kind::Dir, None)];
        for n in 0..100_000 {
            let parent = Some(entries.len().saturating_sub(2));
            entries.push(entry(format!("/no/such/f{n}").into(), Kind::File, parent));
            entries.push(entry(format!("/no/such/d{n}").into(), Kind::Dir, parent));
        }
        let start = Instant::now();
        let all = units(&entries);
        assert_eq!((all.len(), all[0].count), (1, 200_001));
        let selection = Selection {
            entries,
            ..Selection::default()
        };
        assert_eq!(run(&selection, Mode::Permanent).failures.len(), 200_001);
        assert!(start.elapsed() < Duration::from_secs(20));
    }
}
