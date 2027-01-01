//! The trash: `~/.nuke-trash/files/<name>` plus `~/.nuke-trash/meta/<name>.json`.
//!
//! The layout and metadata are those of the Go releases (1.x), so trash made
//! by them can still be listed, restored and cleaned up.

use std::{
    collections::{BTreeMap, HashSet},
    ffi::{OsStr, OsString},
    fmt::Display,
    fs::{self, DirBuilder, File, FileTimes, Metadata, OpenOptions, Permissions},
    io::{self, ErrorKind, Write},
    os::unix::{
        ffi::{OsStrExt, OsStringExt},
        fs::{
            DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt, fchown,
            lchown, symlink,
        },
    },
    path::{Component, Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use walkdir::WalkDir;

/// Longest file name that every common filesystem accepts, in bytes.
const NAME_MAX: usize = 255;
/// How many paths or errors a message lists before it is cut short.
const LIST_MAX: usize = 10;

#[derive(Debug)]
pub struct Trash {
    /// With symlinks resolved.
    root: PathBuf,
    files: PathBuf,
    meta: PathBuf,
    /// Device and inode of the root and of everything above it: moving any of
    /// these would take the trash along.
    above: HashSet<(u64, u64)>,
}

/// One trashed file or directory tree.
#[derive(Debug, Clone)]
pub struct Item {
    pub original_path: PathBuf,
    /// Where the data is now, inside the trash.
    pub trash_path: PathBuf,
    pub deleted_at: Timestamp,
    /// Bytes, counting everything inside a directory.
    pub size: u64,
    pub is_dir: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Cleaned {
    pub items: usize,
    pub bytes: u64,
}

/// The JSON metadata file. Field names are fixed by the Go releases.
#[derive(Debug, Serialize, Deserialize)]
struct Meta {
    original_path: String,
    /// Written for the Go releases, but never trusted when reading.
    trash_path: String,
    deleted_at: Timestamp,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    is_dir: bool,
    /// The exact path, present only if it is not valid UTF-8.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    original_path_bytes: Option<Vec<u8>>,
}

/// Metadata together with the data it was found to describe.
#[derive(Debug)]
struct Record {
    original: PathBuf,
    deleted_at: Timestamp,
    size: u64,
    is_dir: bool,
    data: PathBuf,
    meta: PathBuf,
}

/// Something that a restore query matched.
#[derive(Debug)]
struct Match<'a> {
    record: &'a Record,
    /// Where it is, inside the trash: `record.data` or something below it.
    source: PathBuf,
}

impl Trash {
    /// Where the trash lives for this home directory.
    pub fn root_for(home: &Path) -> PathBuf {
        home.join(".nuke-trash")
    }

    /// Opens the trash at `root`, creating it (private to the user) if needed.
    pub fn open(root: &Path) -> Result<Self> {
        let given = std::path::absolute(root)?;
        if let Some(parent) = given.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("could not create {}", parent.display()))?;
        }
        private_dir(&given)?;
        let root = given
            .canonicalize()
            .with_context(|| format!("could not resolve {}", given.display()))?;
        let (files, meta) = (root.join("files"), root.join("meta"));
        for dir in [&files, &meta] {
            // A link could make --empty-trash delete things somewhere else.
            ensure!(
                !fs::symlink_metadata(dir).is_ok_and(|m| m.is_symlink()),
                "{} is a symlink, not a directory",
                dir.display()
            );
            private_dir(dir)?;
        }

        // Both spellings, because moving a symlink on the way to the trash
        // would lose it just as well.
        let mut above = HashSet::new();
        for path in given.ancestors().chain(root.ancestors()) {
            let meta = fs::symlink_metadata(path)
                .with_context(|| format!("could not access {}", path.display()))?;
            above.insert((meta.dev(), meta.ino()));
        }
        Ok(Self {
            root,
            files,
            meta,
            above,
        })
    }

    /// Moves a file, symlink or whole directory tree into the trash. Safe to
    /// call from several threads at once.
    pub fn put(&self, path: &Path, size: u64) -> Result<()> {
        self.put_with(path, size, |from, to| fs::rename(from, to))
    }

    fn put_with(
        &self,
        path: &Path,
        size: u64,
        rename: impl Fn(&Path, &Path) -> io::Result<()>,
    ) -> Result<()> {
        // Collecting the components drops a trailing slash, which would make
        // the kernel follow a symlink.
        let path: PathBuf = std::path::absolute(path)?.components().collect();
        let name = path
            .file_name()
            .with_context(|| format!("cannot move {} to the trash", path.display()))?;
        let info = fs::symlink_metadata(&path)?;
        self.check_outside(&path, &info)?;

        // Metadata first: a crash in between leaves a note without data, which
        // is harmless, rather than data that nobody can put back.
        let (data, meta) = self.reserve(&path, name, size, info.is_dir())?;
        let moved = match rename(&path, &data) {
            Ok(()) => return Ok(()),
            Err(e) if e.kind() == ErrorKind::CrossesDevices => self.copy_in(&path, &data),
            Err(e) => Err(e.into()),
        };
        if let Err(error) = moved {
            // If this fails too, the note is ignored for lack of data.
            let _ = fs::remove_file(&meta);
            return Err(error.context("could not move it to the trash"));
        }
        remove_copied(&path, &data).with_context(|| {
            format!(
                "it was copied to the trash ({}), but the original could not be removed completely",
                data.display()
            )
        })
    }

    fn check_outside(&self, path: &Path, info: &Metadata) -> Result<()> {
        ensure!(
            !self.above.contains(&(info.dev(), info.ino())),
            "{} is or contains the trash",
            path.display()
        );
        let parent = path.parent().unwrap_or(path).canonicalize()?;
        ensure!(
            !parent.starts_with(&self.root),
            "{} is already in the trash",
            path.display()
        );
        Ok(())
    }

    /// Writes the metadata for `path` under a name nobody else uses. Returns
    /// where the data belongs and where the metadata is.
    fn reserve(
        &self,
        path: &Path,
        name: &OsStr,
        size: u64,
        is_dir: bool,
    ) -> Result<(PathBuf, PathBuf)> {
        let now = Timestamp::now();
        let mut nanos = now.as_nanosecond();
        loop {
            let stem = trash_name(nanos, name);
            nanos += 1;
            let data = self.files.join(&stem);
            let meta = self.meta.join(format!("{stem}.json"));
            let mut file = match OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&meta)
            {
                Ok(file) => file,
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(e).with_context(|| format!("could not create {}", meta.display()));
                }
            };
            // Data that lost its metadata must not be overwritten either.
            if exists(&data)? {
                fs::remove_file(&meta)?;
                continue;
            }
            let content = Meta {
                original_path: path.to_string_lossy().into_owned(),
                trash_path: data.to_string_lossy().into_owned(),
                deleted_at: now,
                size,
                is_dir,
                original_path_bytes: path
                    .to_str()
                    .is_none()
                    .then(|| path.as_os_str().as_bytes().to_vec()),
            };
            let written = serde_json::to_vec_pretty(&content)
                .map_err(io::Error::from)
                .and_then(|json| file.write_all(&json));
            if let Err(e) = written {
                let _ = fs::remove_file(&meta);
                return Err(e).with_context(|| format!("could not write {}", meta.display()));
            }
            return Ok((data, meta));
        }
    }

    /// Copies `path` to `data` in the trash. An interrupted copy stays under a
    /// hidden name without metadata, so it can't be mistaken for the real one.
    fn copy_in(&self, path: &Path, data: &Path) -> Result<()> {
        let mut hidden = OsString::from(".");
        hidden.push(data.file_name().unwrap_or_default());
        let partial = self.files.join(hidden);
        copy_tree(path, &partial)?;
        if let Err(e) = fs::rename(&partial, data) {
            let _ = force_remove(&partial);
            return Err(e.into());
        }
        Ok(())
    }

    /// Everything in the trash, oldest first.
    pub fn list(&self) -> Result<Vec<Item>> {
        let items = self.records()?.into_iter().map(|record| Item {
            size: record.size(),
            original_path: record.original,
            trash_path: record.data,
            deleted_at: record.deleted_at,
            is_dir: record.is_dir,
        });
        Ok(items.collect())
    }

    /// True if nothing at all is stored, not even data without metadata.
    pub fn is_empty(&self) -> Result<bool> {
        for dir in [&self.files, &self.meta] {
            let mut entries =
                fs::read_dir(dir).with_context(|| format!("could not read {}", dir.display()))?;
            if entries.next().transpose()?.is_some() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    /// All metadata that has its data, oldest first.
    fn records(&self) -> Result<Vec<Record>> {
        let mut records = Vec::new();
        let read = || format!("could not read {}", self.meta.display());
        for entry in fs::read_dir(&self.meta).with_context(read)? {
            let meta = entry.with_context(read)?.path();
            if meta.extension() != Some(OsStr::new("json")) {
                continue;
            }
            match self.record(&meta) {
                Ok(Some(record)) => records.push(record),
                Ok(None) => {}
                // One damaged file must not make the rest inaccessible.
                Err(e) => crate::ui::complain!("Warning: ignoring {}: {e:#}", meta.display()),
            }
        }
        records.sort_by(|a, b| (a.deleted_at, &a.data).cmp(&(b.deleted_at, &b.data)));
        Ok(records)
    }

    /// Where the data for a metadata file belongs. It goes by the name, not by
    /// the recorded path, so that a moved home directory works and a doctored
    /// path can't point elsewhere.
    fn data_for(&self, meta: &Path) -> Option<PathBuf> {
        if meta.extension() != Some(OsStr::new("json")) {
            return None;
        }
        // `...json` would stand for the trash itself.
        match Path::new(meta.file_stem()?).components().next()? {
            Component::Normal(stem) => Some(self.files.join(stem)),
            _ => None,
        }
    }

    /// Reads one metadata file; `None` if there is no data to go with it.
    fn record(&self, meta: &Path) -> Result<Option<Record>> {
        let data = self.data_for(meta).context("invalid name")?;
        let info = match fs::symlink_metadata(&data) {
            Ok(info) => info,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let json = match fs::read(meta) {
            Ok(json) => json,
            // Restored or cleaned up by another process just now.
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        let content: Meta = serde_json::from_slice(&json)?;
        let original = match content.original_path_bytes {
            Some(bytes) => OsString::from_vec(bytes).into(),
            None => PathBuf::from(content.original_path),
        };
        Ok(Some(Record {
            original,
            deleted_at: content.deleted_at,
            size: content.size,
            is_dir: info.is_dir(),
            data,
            meta: meta.to_owned(),
        }))
    }

    /// Puts an item back and returns the path it was restored to.
    ///
    /// `query` is a path or its last components, naming an item or something
    /// inside a trashed directory; failing that, any part of an item's path.
    pub fn restore(&self, query: &Path) -> Result<PathBuf> {
        self.restore_with(query, |from, to| fs::rename(from, to))
    }

    fn restore_with(
        &self,
        query: &Path,
        rename: impl Fn(&Path, &Path) -> io::Result<()>,
    ) -> Result<PathBuf> {
        let records = self.records()?;
        let (target, found) = find(&records, query)?;
        let Match { record, source } = found;
        ensure!(
            target.is_absolute(),
            "the trash does not know where {} came from",
            target.display()
        );
        ensure!(
            !exists(&target)?,
            "original location already exists: {}",
            target.display()
        );

        let parent = target.parent().unwrap_or(&target);
        let mut missing = Vec::new();
        for dir in parent.ancestors() {
            if exists(dir)? {
                break;
            }
            missing.push(dir);
        }
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", parent.display()))?;

        match rename_out(&source, &target, rename) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::CrossesDevices => {
                copy_tree(&source, &target)
                    .with_context(|| format!("could not restore {}", target.display()))?;
                remove_out(&source).with_context(|| {
                    format!(
                        "restored {}, but could not remove it from the trash",
                        target.display()
                    )
                })?;
            }
            Err(e) => {
                return Err(e).with_context(|| format!("could not restore {}", target.display()));
            }
        }

        if source == record.data {
            // Without data a leftover note is ignored, so this can't hurt.
            let _ = fs::remove_file(&record.meta);
        }
        // Parents that are still in the trash themselves get their modes back,
        // so that a private directory doesn't return as a public one.
        for dir in missing {
            if let Ok(inside) = dir.strip_prefix(&record.original)
                && let Ok(info) = fs::symlink_metadata(record.data.join(inside))
            {
                fs::set_permissions(dir, mode_of(&info)).with_context(|| {
                    format!(
                        "restored {}, but could not set the mode of {}",
                        target.display(),
                        dir.display()
                    )
                })?;
            }
        }
        Ok(target)
    }

    /// Permanently deletes everything in the trash.
    pub fn empty(&self) -> Result<()> {
        let mut errors = Vec::new();
        for entry in fs::read_dir(&self.files)
            .with_context(|| format!("could not read {}", self.files.display()))?
        {
            let path = entry?.path();
            if let Err(e) = force_remove(&path) {
                errors.push(format!("{}: {e}", path.display()));
            }
        }
        for entry in fs::read_dir(&self.meta)
            .with_context(|| format!("could not read {}", self.meta.display()))?
        {
            let path = entry?.path();
            // Whatever is still there has to stay restorable.
            if let Some(data) = self.data_for(&path)
                && exists(&data)?
            {
                continue;
            }
            if let Err(e) = force_remove(&path) {
                errors.push(format!("{}: {e}", path.display()));
            }
        }
        if !errors.is_empty() {
            bail!("could not delete everything:{}", bullets(&errors));
        }
        Ok(())
    }

    /// Drops items older than `retention`, then the oldest ones until the rest
    /// fits in `max_bytes`.
    pub fn cleanup(&self, retention: Duration, max_bytes: u64) -> Result<Cleaned> {
        let items: Vec<(Record, u64)> = self
            .records()?
            .into_iter()
            .map(|record| {
                let size = record.size();
                (record, size)
            })
            .collect();
        let now = Timestamp::now().as_nanosecond();
        let retention = i128::try_from(retention.as_nanos()).unwrap_or(i128::MAX);
        let mut total: u128 = items.iter().map(|(_, size)| u128::from(*size)).sum();

        let mut cleaned = Cleaned::default();
        let mut errors = Vec::new();
        // Oldest first, so the expired ones come before any that have to go
        // for their size.
        for (record, size) in &items {
            let expired = now - record.deleted_at.as_nanosecond() > retention;
            if !expired && total <= u128::from(max_bytes) {
                break;
            }
            // Also if it can't be removed: newer items must not pay for it.
            total -= u128::from(*size);
            if let Err(e) = force_remove(&record.data) {
                errors.push(format!("{}: {e}", record.data.display()));
                continue;
            }
            cleaned.items += 1;
            cleaned.bytes = cleaned.bytes.saturating_add(*size);
            if let Err(e) = fs::remove_file(&record.meta) {
                errors.push(format!("{}: {e}", record.meta.display()));
            }
        }
        if !errors.is_empty() {
            bail!(
                "{} item(s) removed from the trash, but some could not be:{}",
                cleaned.items,
                bullets(&errors)
            );
        }
        Ok(cleaned)
    }
}

impl Record {
    /// Current size. For directories the Go releases recorded that of the
    /// directory itself, and parts may have been restored since.
    fn size(&self) -> u64 {
        if !self.is_dir {
            return self.size;
        }
        let mut complete = true;
        let mut total = 0u64;
        for entry in walk(&self.data) {
            match entry.and_then(|e| e.metadata()) {
                Ok(info) if info.is_dir() => {}
                Ok(info) => total = total.saturating_add(info.len()),
                Err(_) => complete = false,
            }
        }
        if complete {
            total
        } else {
            total.max(self.size)
        }
    }
}

/// Finds what `query` refers to, and the path to restore it to.
fn find<'a>(records: &'a [Record], query: &Path) -> Result<(PathBuf, Match<'a>)> {
    let wanted: PathBuf = query
        .components()
        .filter(|c| *c != Component::CurDir)
        .collect();
    let not_found = || anyhow!("file not found in trash: {}", query.display());
    // Everything "ends with" an empty path.
    if wanted.as_os_str().is_empty() {
        return Err(not_found());
    }

    let items = |matches: &dyn Fn(&Path) -> bool| -> BTreeMap<PathBuf, Match<'a>> {
        // Oldest first, so the most recent of equal paths remains.
        records
            .iter()
            .filter(|record| matches(&record.original))
            .map(|record| {
                let source = record.data.clone();
                (record.original.clone(), Match { record, source })
            })
            .collect()
    };

    let found = items(&|original| original.ends_with(&wanted));
    if let Some(one) = single(query, found)? {
        return Ok(one);
    }

    let mut found = BTreeMap::new();
    let mut unreadable = 0;
    for record in records.iter().filter(|record| record.is_dir) {
        for entry in walk(&record.data).min_depth(1) {
            let Ok(entry) = entry else {
                unreadable += 1;
                continue;
            };
            let original = record.original.join(entry.relative_path());
            if original.ends_with(&wanted) {
                let source = entry.into_path();
                found.insert(original, Match { record, source });
            }
        }
    }
    if let Some(one) = single(query, found)? {
        return Ok(one);
    }

    // A full path names one thing; settling for a longer path that happens to
    // contain it would restore something else.
    let part = query.as_os_str().as_bytes();
    let found = items(&|original| {
        let original = original.as_os_str().as_bytes();
        query.is_relative() && original.windows(part.len()).any(|window| window == part)
    });
    match single(query, found)? {
        Some(one) => Ok(one),
        None if unreadable > 0 => Err(anyhow!(
            "{} ({unreadable} directories in the trash could not be searched)",
            not_found()
        )),
        None => Err(not_found()),
    }
}

/// The only match, if any; several are an error, since guessing could restore
/// the wrong file.
fn single<'a>(
    query: &Path,
    mut found: BTreeMap<PathBuf, Match<'a>>,
) -> Result<Option<(PathBuf, Match<'a>)>> {
    if found.len() > 1 {
        let paths: Vec<_> = found.keys().map(|path| path.display()).collect();
        bail!(
            "several items in the trash match {}; give the full path of one of them:{}",
            query.display(),
            bullets(&paths)
        );
    }
    Ok(found.pop_first())
}

/// One indented line for each, up to [`LIST_MAX`].
fn bullets(lines: &[impl Display]) -> String {
    let mut text = String::new();
    for line in lines.iter().take(LIST_MAX) {
        text.push_str(&format!("\n  {line}"));
    }
    if lines.len() > LIST_MAX {
        text.push_str(&format!("\n  ... and {} more", lines.len() - LIST_MAX));
    }
    text
}

/// `<unixnanos>_<basename>`, short enough to get `.json` appended.
fn trash_name(nanos: i128, name: &OsStr) -> String {
    let mut stem = format!("{nanos}_{}", name.to_string_lossy());
    let mut end = stem.len().min(NAME_MAX - ".json".len());
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    stem.truncate(end);
    stem
}

/// Like `Path::try_exists`, but a dangling symlink exists too.
fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e).with_context(|| format!("could not access {}", path.display())),
    }
}

/// Walks something in the trash. Tree depth is not limited by the number of
/// files that may be open, which is as low as 256 on macOS.
fn walk(path: &Path) -> WalkDir {
    WalkDir::new(path).follow_root_links(false).max_open(64)
}

/// Makes sure that `path` is a directory only its owner can use.
fn private_dir(path: &Path) -> Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("could not create {}", path.display()));
        }
        _ => {}
    }
    let info =
        fs::metadata(path).with_context(|| format!("could not access {}", path.display()))?;
    ensure!(info.is_dir(), "{} is not a directory", path.display());
    if info.mode() & 0o777 != 0o700 {
        fs::set_permissions(path, Permissions::from_mode(0o700))
            .with_context(|| format!("could not make {} private", path.display()))?;
    }
    Ok(())
}

fn mode_of(info: &Metadata) -> Permissions {
    Permissions::from_mode(info.mode() & 0o7777)
}

/// Gives the owner full access to a directory. Returns the previous mode if it
/// had to be changed.
fn unlock(dir: &Path) -> io::Result<Option<Permissions>> {
    let info = fs::symlink_metadata(dir)?;
    if !info.is_dir() || info.mode() & 0o700 == 0o700 {
        return Ok(None);
    }
    let before = mode_of(&info);
    fs::set_permissions(dir, Permissions::from_mode(before.mode() | 0o700))?;
    Ok(Some(before))
}

fn relock(dir: &Path, before: Option<Permissions>) -> io::Result<()> {
    before.map_or(Ok(()), |mode| fs::set_permissions(dir, mode))
}

/// Deletes a file or tree in the trash, including read-only directories.
fn force_remove(path: &Path) -> io::Result<()> {
    if !fs::symlink_metadata(path)?.is_dir() {
        return fs::remove_file(path);
    }
    match fs::remove_dir_all(path) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {}
        result => return result,
    }
    let mut dirs = vec![path.to_owned()];
    while let Some(dir) = dirs.pop() {
        unlock(&dir)?;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                dirs.push(entry.path());
            }
        }
    }
    fs::remove_dir_all(path)
}

/// Like [`force_remove`], for something that may be inside a read-only
/// directory of an item that stays.
fn remove_out(source: &Path) -> io::Result<()> {
    let parent = source.parent().unwrap_or(source);
    let before = unlock(parent)?;
    let result = force_remove(source);
    relock(parent, before)?;
    result
}

/// Renames something out of the trash. Taking it out of a read-only directory,
/// or moving a read-only directory itself, needs write access for a moment.
fn rename_out(
    source: &Path,
    target: &Path,
    rename: impl Fn(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    match rename(source, target) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {}
        result => return result,
    }
    let parent = source.parent().unwrap_or(source);
    let parent_before = unlock(parent)?;
    let result = unlock(source).and_then(|before| {
        let result = rename(source, target);
        relock(if result.is_ok() { target } else { source }, before)?;
        result
    });
    relock(parent, parent_before)?;
    result
}

/// Copies a file, symlink or tree to `target`, which must not exist. Symlinks
/// are copied as such. Nothing is left behind on failure.
fn copy_tree(source: &Path, target: &Path) -> Result<()> {
    let info = fs::symlink_metadata(source)
        .with_context(|| format!("could not access {}", source.display()))?;
    copy_one(source, &info, target)?;
    if !info.is_dir() {
        return Ok(());
    }
    copy_contents(source, info, target).map_err(|error| match force_remove(target) {
        Ok(()) => error,
        Err(e) => error.context(format!(
            "an incomplete copy is left in {} ({e})",
            target.display()
        )),
    })
}

fn copy_contents(source: &Path, info: Metadata, target: &Path) -> Result<()> {
    let mut dirs = vec![(source.to_owned(), info, target.to_owned())];
    let mut next = 0;
    while let Some((source, _, target)) = dirs.get(next) {
        let (source, target) = (source.clone(), target.clone());
        next += 1;
        let read = || format!("could not read {}", source.display());
        for entry in fs::read_dir(&source).with_context(read)? {
            let entry = entry.with_context(read)?;
            let (from, to) = (entry.path(), target.join(entry.file_name()));
            let info = entry
                .metadata()
                .with_context(|| format!("could not access {}", from.display()))?;
            copy_one(&from, &info, &to)?;
            if info.is_dir() {
                dirs.push((from, info, to));
            }
        }
    }
    // Last, and children first: filling a directory changes its mtime, and
    // may not be possible at all with its final mode.
    for (_, info, target) in dirs.iter().rev() {
        let dir =
            File::open(target).with_context(|| format!("could not open {}", target.display()))?;
        copy_attributes(&dir, info);
    }
    Ok(())
}

/// Copies one entry; a directory is only created, without its contents.
fn copy_one(source: &Path, info: &Metadata, target: &Path) -> Result<()> {
    let kind = info.file_type();
    let copied = if kind.is_dir() {
        DirBuilder::new().mode(0o700).create(target)
    } else if kind.is_symlink() {
        fs::read_link(source)
            .and_then(|link| symlink(link, target))
            .map(|()| {
                let _ = lchown(target, Some(info.uid()), Some(info.gid()));
            })
    } else if kind.is_file() {
        copy_file(source, target)
    } else {
        let kind = if kind.is_socket() {
            "a socket"
        } else if kind.is_fifo() {
            "a named pipe"
        } else {
            "a device"
        };
        bail!(
            "{} is {kind}, which cannot be moved to another filesystem",
            source.display()
        );
    };
    copied.with_context(|| {
        format!(
            "could not copy {} to {}",
            source.display(),
            target.display()
        )
    })
}

fn copy_file(source: &Path, target: &Path) -> io::Result<()> {
    // It may have been replaced: don't follow a link or wait for a pipe.
    let mut from = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(source)?;
    let info = from.metadata()?;
    if !info.is_file() {
        return Err(io::Error::other("not a regular file any more"));
    }
    let mut to = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(target)?;
    let copied = io::copy(&mut from, &mut to).and_then(|_| {
        copy_attributes(&to, &info);
        // The original goes next, and some filesystems report a full disk or
        // exceeded quota only now.
        to.sync_all()
    });
    if copied.is_err() {
        let _ = fs::remove_file(target);
    }
    copied
}

/// Ownership, mode and times, as far as the user and filesystem allow (FAT has
/// none of them, which is no reason not to restore a file to it).
fn copy_attributes(to: &File, info: &Metadata) {
    let mut mode = info.mode() & 0o7777;
    let same_owner = to
        .metadata()
        .is_ok_and(|now| (now.uid(), now.gid()) == (info.uid(), info.gid()));
    if !same_owner && fchown(to, Some(info.uid()), Some(info.gid())).is_err() {
        let _ = fchown(to, None, Some(info.gid()));
        // Set-id bits were meant for the original owner.
        mode &= 0o1777;
    }
    let mut times = FileTimes::new();
    if let Ok(time) = info.accessed() {
        times = times.set_accessed(time);
    }
    if let Ok(time) = info.modified() {
        times = times.set_modified(time);
    }
    let _ = to.set_times(times);
    let _ = to.set_permissions(Permissions::from_mode(mode));
}

/// Removes `source` after it was copied to `copy`: exactly what the copy
/// contains, so anything added in the meantime survives.
fn remove_copied(source: &Path, copy: &Path) -> Result<()> {
    for entry in walk(copy).contents_first(true) {
        let entry = entry?;
        let inside = entry.relative_path();
        let original = if inside.as_os_str().is_empty() {
            source.to_owned()
        } else {
            source.join(inside)
        };
        let removed = if entry.file_type().is_dir() {
            fs::remove_dir(&original)
        } else {
            if entry.file_type().is_file()
                && fs::symlink_metadata(&original)
                    .is_ok_and(|info| entry.metadata().is_ok_and(|copy| copy.len() != info.len()))
            {
                bail!("{} changed while it was copied", original.display());
            }
            fs::remove_file(&original)
        };
        match removed {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("{}", original.display()));
            }
            _ => {}
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{os::unix::net::UnixListener, thread, time::SystemTime};

    use tempfile::TempDir;

    use super::*;

    struct Fixture {
        dir: TempDir,
        trash: Trash,
    }

    impl Fixture {
        fn new() -> Self {
            let dir = TempDir::new().unwrap();
            let trash = Trash::open(&dir.path().join("home/.nuke-trash")).unwrap();
            fs::create_dir(dir.path().join("w")).unwrap();
            Self { dir, trash }
        }

        fn path(&self, relative: &str) -> PathBuf {
            self.dir.path().join("w").join(relative)
        }

        fn write(&self, relative: &str, content: &str) -> PathBuf {
            let path = self.path(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, content).unwrap();
            path
        }

        /// Creates a file and moves it to the trash.
        fn trashed(&self, relative: &str, content: &str) -> PathBuf {
            let path = self.write(relative, content);
            self.trash.put(&path, content.len() as u64).unwrap();
            path
        }

        fn restore(&self, query: &str) -> Result<PathBuf> {
            self.trash.restore(Path::new(query))
        }

        /// Stores data with metadata as Go 1.x wrote it.
        fn go_item(&self, stem: &str, original: &str, deleted_at: &str, content: &str) {
            fs::write(self.trash.files.join(stem), content).unwrap();
            let json = format!(
                r#"{{
  "original_path": "{original}",
  "trash_path": "/old/home/.nuke-trash/files/{stem}",
  "deleted_at": "{deleted_at}",
  "size": {},
  "is_dir": false
}}"#,
                content.len()
            );
            fs::write(self.trash.meta.join(format!("{stem}.json")), json).unwrap();
        }
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().mode() & 0o7777
    }

    fn chmod(path: &Path, mode: u32) {
        fs::set_permissions(path, Permissions::from_mode(mode)).unwrap();
    }

    fn is_root() -> bool {
        TempDir::new().unwrap().path().metadata().unwrap().uid() == 0
    }

    fn names(dir: &Path) -> Vec<String> {
        let entries = fs::read_dir(dir).unwrap();
        entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// Stands in for `rename` between two filesystems.
    fn crosses_devices(_: &Path, _: &Path) -> io::Result<()> {
        Err(ErrorKind::CrossesDevices.into())
    }

    const YEAR: Duration = Duration::from_secs(365 * 24 * 60 * 60);

    #[test]
    fn open_is_private_and_tightens() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("t");
        fs::create_dir_all(root.join("files")).unwrap();
        chmod(&root, 0o755);
        chmod(&root.join("files"), 0o755);
        let trash = Trash::open(&root).unwrap();
        for path in [&root, &trash.files, &trash.meta] {
            assert_eq!(mode(path), 0o700);
        }
        assert!(trash.is_empty().unwrap());
        assert!(trash.list().unwrap().is_empty());
    }

    #[test]
    fn open_refuses_redirected_storage() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("t");
        fs::create_dir(&root).unwrap();
        symlink(dir.path(), root.join("files")).unwrap();
        assert!(Trash::open(&root).is_err());
    }

    #[test]
    fn put_writes_go_metadata() {
        let f = Fixture::new();
        let path = f.trashed("a <b>.txt", "hello");
        assert!(!exists(&path).unwrap());
        let item = &f.trash.list().unwrap()[0];
        assert_eq!(item.original_path, path);
        assert_eq!(item.size, 5);
        assert!(!item.is_dir);

        let stem = item.trash_path.file_name().unwrap().to_str().unwrap();
        let (nanos, name) = stem.split_once('_').unwrap();
        assert!(nanos.parse::<i64>().is_ok());
        assert_eq!(name, "a <b>.txt");
        let meta = f.trash.meta.join(format!("{stem}.json"));
        let json: serde_json::Value = serde_json::from_slice(&fs::read(meta).unwrap()).unwrap();
        let object = json.as_object().unwrap();
        assert_eq!(object.len(), 5);
        assert_eq!(object["original_path"], path.to_str().unwrap());
        assert_eq!(object["trash_path"], item.trash_path.to_str().unwrap());
        assert_eq!(object["size"], 5);
        assert_eq!(object["is_dir"], false);
        let time = object["deleted_at"].as_str().unwrap();
        assert!(time.ends_with('Z') && time.as_bytes()[10] == b'T', "{time}");
    }

    #[test]
    fn reads_go_metadata() {
        let f = Fixture::new();
        let original = f.path(r"sub\u0026dir/note.txt");
        f.go_item(
            "1714559696123456789_note.txt",
            original.to_str().unwrap(),
            "2024-05-01T12:34:56.123456789+02:00",
            "from go",
        );
        let items = f.trash.list().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].original_path, f.path("sub&dir/note.txt"));
        assert_eq!(
            items[0].deleted_at,
            "2024-05-01T10:34:56.123456789Z".parse().unwrap()
        );
        assert!(items[0].trash_path.starts_with(&f.trash.files));
        let restored = f.restore("note.txt").unwrap();
        assert_eq!(fs::read(restored).unwrap(), b"from go");
        assert!(f.trash.is_empty().unwrap());
    }

    #[test]
    fn go_directories_are_measured() {
        let f = Fixture::new();
        f.go_item("1_d", "/x/d", "2024-05-01T12:34:56Z", "");
        let data = f.trash.files.join("1_d");
        fs::remove_file(&data).unwrap();
        fs::create_dir(&data).unwrap();
        fs::write(data.join("a"), "12345").unwrap();
        let item = &f.trash.list().unwrap()[0];
        assert_eq!((item.size, item.is_dir), (5, true));
    }

    #[test]
    fn damaged_metadata_is_skipped_and_kept() {
        let f = Fixture::new();
        f.trashed("good", "1");
        fs::write(f.trash.files.join("1_bad"), "data").unwrap();
        fs::write(f.trash.meta.join("1_bad.json"), "{").unwrap();
        // Would stand for the trash itself.
        let json = r#"{"original_path":"/x","trash_path":"","deleted_at":"2000-01-01T00:00:00Z"}"#;
        fs::write(f.trash.meta.join("...json"), json).unwrap();
        assert_eq!(f.trash.list().unwrap().len(), 1);
        assert_eq!(f.trash.cleanup(YEAR, u64::MAX).unwrap().items, 0);
        f.restore("good").unwrap();
        assert!(f.trash.list().unwrap().is_empty());
        assert!(!f.trash.is_empty().unwrap());
        f.trash.empty().unwrap();
        assert!(f.trash.is_empty().unwrap());
    }

    #[test]
    fn concurrent_puts_never_collide() {
        let f = Fixture::new();
        thread::scope(|scope| {
            for t in 0..8 {
                let f = &f;
                scope.spawn(move || {
                    for n in 0..50 {
                        f.trashed(&format!("{t}/{n}/same"), &format!("{t}-{n}"));
                    }
                });
            }
        });
        let items = f.trash.list().unwrap();
        assert_eq!(items.len(), 400);
        for item in items {
            let inside = item.original_path.strip_prefix(f.path("")).unwrap();
            let mut parts = inside.iter().map(|p| p.to_str().unwrap());
            let expected = format!("{}-{}", parts.next().unwrap(), parts.next().unwrap());
            assert_eq!(fs::read_to_string(&item.trash_path).unwrap(), expected);
        }
    }

    #[test]
    fn names_fit_and_stay_valid() {
        let name = trash_name(1_714_559_696_123_456_789, OsStr::new(&"é".repeat(127)));
        assert!(name.len() <= 250 && name.len() > 247);
        assert_eq!(trash_name(5, OsStr::from_bytes(b"a\xffb")), "5_a\u{fffd}b");

        let f = Fixture::new();
        let long = "x".repeat(255);
        let path = f.trashed(&long, "long");
        assert_eq!(f.restore(&long).unwrap(), path);
        assert_eq!(fs::read(path).unwrap(), b"long");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn paths_that_are_not_utf8_come_back_exactly() {
        let f = Fixture::new();
        let path = f.path("").join(OsStr::from_bytes(b"caf\xe9.txt"));
        fs::write(&path, "latin1").unwrap();
        f.trash.put(&path, 6).unwrap();
        assert_eq!(f.trash.list().unwrap()[0].original_path, path);
        assert_eq!(f.trash.restore(&path).unwrap(), path);
        assert_eq!(fs::read(&path).unwrap(), b"latin1");
    }

    #[test]
    fn refuses_to_swallow_itself() {
        let f = Fixture::new();
        let home = f.dir.path().join("home");
        let root = home.join(".nuke-trash");
        let inside = root.join("files/x");
        fs::write(&inside, "").unwrap();
        let link = f.path("link");
        symlink(&root, &link).unwrap();
        for path in [
            &home,
            &root,
            &root.join("files"),
            &inside,
            &link.join("meta"),
        ] {
            assert!(f.trash.put(path, 0).is_err(), "{}", path.display());
            assert!(exists(path).unwrap());
        }
        assert!(names(&f.trash.meta).is_empty());
        // The link itself is an ordinary symlink, even with a slash at the end.
        f.trash.put(&link.join(""), 0).unwrap();
        assert!(!exists(&link).unwrap());
        assert!(root.is_dir());
    }

    #[test]
    fn refuses_a_symlink_that_leads_to_the_trash() {
        let dir = TempDir::new().unwrap();
        fs::create_dir(dir.path().join("real")).unwrap();
        let home = dir.path().join("home");
        symlink("real", &home).unwrap();
        let trash = Trash::open(&home.join("t")).unwrap();
        assert!(trash.put(&home, 0).is_err());
        assert!(exists(&home).unwrap());
    }

    #[test]
    fn failed_put_leaves_no_trace() {
        let f = Fixture::new();
        let path = f.write("a", "1");
        assert!(f.trash.put(&f.path("missing"), 0).is_err());
        let denied = |_: &Path, _: &Path| Err(ErrorKind::PermissionDenied.into());
        assert!(f.trash.put_with(&path, 1, denied).is_err());
        assert!(f.trash.is_empty().unwrap());
        assert_eq!(fs::read(path).unwrap(), b"1");
    }

    #[test]
    fn dangling_symlinks_survive_the_round_trip() {
        let f = Fixture::new();
        for cross in [false, true] {
            let link = f.path("link");
            symlink("nowhere", &link).unwrap();
            if cross {
                f.trash.put_with(&link, 7, crosses_devices).unwrap();
            } else {
                f.trash.put(&link, 7).unwrap();
            }
            assert!(!exists(&link).unwrap());
            assert_eq!(f.trash.list().unwrap().len(), 1);
            f.restore("link").unwrap();
            assert_eq!(fs::read_link(&link).unwrap(), Path::new("nowhere"));
            // It also counts as being in the way.
            f.write("x/link", "");
            f.trash.put(&link, 7).unwrap();
            symlink("elsewhere", &link).unwrap();
            assert!(f.restore("link").is_err());
            fs::remove_file(&link).unwrap();
            f.trash.empty().unwrap();
        }
    }

    #[test]
    fn restores_by_path_or_last_components() {
        let f = Fixture::new();
        let (a, b) = (f.trashed("a/f.txt", "a"), f.trashed("b/f.txt", "b"));
        f.trashed("c/myf.txt", "c");

        let error = f.restore("f.txt").unwrap_err().to_string();
        assert!(error.contains("full path"), "{error}");
        assert!(error.contains(a.to_str().unwrap()) && error.contains(b.to_str().unwrap()));
        assert!(!error.contains("myf.txt"));

        fs::remove_dir(f.path("a")).unwrap();
        assert_eq!(f.restore("./a/f.txt").unwrap(), a);
        assert_eq!(fs::read(&a).unwrap(), b"a");
        assert_eq!(f.restore(b.to_str().unwrap()).unwrap(), b);
        assert_eq!(f.restore("yf.t").unwrap(), f.path("c/myf.txt"));
        assert!(f.trash.is_empty().unwrap());
    }

    #[test]
    fn nothing_found() {
        let f = Fixture::new();
        f.trashed("a", "");
        for query in ["zzz", "", ".", "/zzz/a"] {
            let error = f.restore(query).unwrap_err().to_string();
            assert_eq!(error, format!("file not found in trash: {query}"));
        }
    }

    #[test]
    fn long_lists_are_cut_short() {
        let f = Fixture::new();
        for n in 0..13 {
            f.trashed(&format!("{n}/same"), "");
        }
        let error = f.restore("same").unwrap_err().to_string();
        assert_eq!(error.lines().count(), 1 + LIST_MAX + 1);
        assert!(error.ends_with("... and 3 more"));
    }

    #[test]
    fn the_most_recent_version_wins() {
        let f = Fixture::new();
        for version in ["1", "2", "3"] {
            f.trashed("f", version);
        }
        let path = f.restore("f").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"3");
        let error = f.restore("f").unwrap_err().to_string();
        assert!(error.contains("already exists"));
        assert_eq!(f.trash.list().unwrap().len(), 2);
        fs::remove_file(&path).unwrap();
        f.restore("f").unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"2");
    }

    #[test]
    fn restores_one_entry_of_a_directory() {
        let f = Fixture::new();
        f.write("d/sub/one", "1");
        f.write("d/sub/two", "22");
        chmod(&f.path("d"), 0o750);
        chmod(&f.path("d/sub"), 0o700);
        f.trash.put(&f.path("d"), 3).unwrap();

        assert_eq!(f.restore("sub/one").unwrap(), f.path("d/sub/one"));
        assert_eq!(fs::read(f.path("d/sub/one")).unwrap(), b"1");
        assert!(!exists(&f.path("d/sub/two")).unwrap());
        assert_eq!(mode(&f.path("d")), 0o750);
        assert_eq!(mode(&f.path("d/sub")), 0o700);
        let items = f.trash.list().unwrap();
        assert_eq!((items.len(), items[0].size), (1, 2));

        // The rest can't go over what is there, but piecewise.
        assert!(f.restore("d").is_err());
        f.restore(f.path("d/sub/two").to_str().unwrap()).unwrap();
        assert_eq!(fs::read(f.path("d/sub/two")).unwrap(), b"22");
    }

    #[test]
    fn restores_from_read_only_directories() {
        let f = Fixture::new();
        for (name, rename) in [
            ("one", None),
            ("two", Some(crosses_devices as fn(&Path, &Path) -> _)),
        ] {
            f.write("d/ro/sub/file", name);
            f.trash.put(&f.path("d"), 3).unwrap();
            let ro = f.trash.list().unwrap()[0].trash_path.join("ro");
            chmod(&ro.join("sub"), 0o555);
            chmod(&ro, 0o555);
            match rename {
                None => f.restore("ro/sub").unwrap(),
                Some(rename) => f.trash.restore_with(Path::new("ro/sub"), rename).unwrap(),
            };
            assert_eq!(mode(&ro), 0o555);
            assert!(names(&ro).is_empty());
            assert_eq!(mode(&f.path("d/ro")), 0o555);
            assert_eq!(mode(&f.path("d/ro/sub")), 0o555);
            assert_eq!(fs::read(f.path("d/ro/sub/file")).unwrap(), name.as_bytes());
            force_remove(&f.path("d")).unwrap();
            f.trash.empty().unwrap();
        }
    }

    /// A tree with everything that a copy has to get right.
    fn rich_tree(f: &Fixture) -> PathBuf {
        let root = f.path("rich");
        f.write("rich/sub/script", "#!/bin/sh");
        f.write("rich/big", &"0123456789".repeat(20_000));
        fs::create_dir(root.join("empty")).unwrap();
        symlink("sub", root.join("dirlink")).unwrap();
        symlink("/no/such/file", root.join("dangling")).unwrap();
        chmod(&root.join("sub/script"), 0o751);
        chmod(&root.join("big"), 0o400);
        let old = SystemTime::UNIX_EPOCH + Duration::new(1_000_000_000, 123_000_000);
        for path in ["sub/script", "sub", ""] {
            let file = File::open(root.join(path)).unwrap();
            file.set_modified(old).unwrap();
        }
        chmod(&root.join("sub"), 0o555);
        root
    }

    /// Path, mode, mtime of everything but symlinks, and content.
    fn snapshot(root: &Path) -> Vec<(PathBuf, u32, Option<SystemTime>, Vec<u8>)> {
        let walk = WalkDir::new(root).sort_by_file_name();
        walk.into_iter()
            .map(|entry| {
                let entry = entry.unwrap();
                let (path, info) = (entry.path(), fs::symlink_metadata(entry.path()).unwrap());
                let (time, content) = if info.is_symlink() {
                    let link = fs::read_link(path).unwrap();
                    (None, link.into_os_string().into_vec())
                } else if info.is_dir() {
                    (info.modified().ok(), Vec::new())
                } else {
                    (info.modified().ok(), fs::read(path).unwrap())
                };
                let inside = path.strip_prefix(root).unwrap().to_owned();
                (inside, info.mode(), time, content)
            })
            .collect()
    }

    #[test]
    fn copies_are_faithful() {
        let f = Fixture::new();
        let root = rich_tree(&f);
        let copy = f.path("copy");
        copy_tree(&root, &copy).unwrap();
        assert_eq!(snapshot(&root), snapshot(&copy));
        // An existing target is neither overwritten nor cleaned away.
        assert!(copy_tree(&root, &copy).is_err());
        assert!(copy_tree(&root.join("big"), &copy.join("big")).is_err());
        assert_eq!(snapshot(&root), snapshot(&copy));
        for path in [root, copy] {
            force_remove(&path).unwrap();
        }
    }

    #[test]
    fn cross_device_round_trip() {
        let f = Fixture::new();
        let root = rich_tree(&f);
        chmod(&root.join("sub"), 0o755); // or only root could remove it
        let before = snapshot(&root);
        f.trash.put_with(&root, 1, crosses_devices).unwrap();
        assert!(!exists(&root).unwrap());
        assert_eq!(names(&f.trash.files).len(), 1);
        let query = Path::new("rich");
        f.trash.restore_with(query, crosses_devices).unwrap();
        assert_eq!(snapshot(&root), before);
        assert!(f.trash.is_empty().unwrap());
    }

    #[test]
    fn real_cross_device_round_trip() {
        let f = Fixture::new();
        let Ok(other) = TempDir::new_in("/dev/shm") else {
            return;
        };
        let device = |path: &Path| fs::metadata(path).unwrap().dev();
        if device(other.path()) == device(f.dir.path()) {
            return;
        }
        let path = other.path().join("d");
        fs::create_dir(&path).unwrap();
        fs::write(path.join("f"), "data").unwrap();
        symlink("f", path.join("l")).unwrap();
        let before = snapshot(&path);
        f.trash.put(&path, 4).unwrap();
        assert!(!exists(&path).unwrap());
        f.restore("d/f").unwrap();
        assert_eq!(fs::read(path.join("f")).unwrap(), b"data");
        assert_eq!(names(&path), ["f"]);
        force_remove(&path).unwrap();
        fs::write(other.path().join("d"), "").unwrap();
        assert!(f.restore("d").is_err());
        fs::remove_file(&path).unwrap();
        f.restore("d").unwrap();
        assert_eq!(snapshot(&path).len(), before.len() - 1);
        assert!(f.trash.is_empty().unwrap());
    }

    #[test]
    fn failed_copy_leaves_the_original_alone() {
        let f = Fixture::new();
        f.write("d/a", "1");
        f.write("d/z/b", "2");
        let _socket = UnixListener::bind(f.path("d/z/sock")).unwrap();
        let before = snapshot(&f.path("d/a"));
        let error = f
            .trash
            .put_with(&f.path("d"), 2, crosses_devices)
            .unwrap_err();
        assert!(format!("{error:#}").contains("is a socket"), "{error:#}");
        assert!(f.trash.is_empty().unwrap());
        assert_eq!(snapshot(&f.path("d/a")), before);
        assert!(exists(&f.path("d/z/b")).unwrap());
        assert!(exists(&f.path("d/z/sock")).unwrap());
    }

    #[test]
    fn only_what_was_copied_is_removed() {
        let f = Fixture::new();
        f.write("d/a", "1");
        f.write("d/sub/b", "2");
        let copy = f.path("copy");
        copy_tree(&f.path("d"), &copy).unwrap();
        f.write("d/sub/new", "new");
        assert!(remove_copied(&f.path("d"), &copy).is_err());
        assert_eq!(fs::read(f.path("d/sub/new")).unwrap(), b"new");
        assert_eq!(fs::read(copy.join("sub/b")).unwrap(), b"2");

        let file = f.write("log", "1");
        copy_tree(&file, &f.path("log2")).unwrap();
        fs::write(&file, "12").unwrap();
        assert!(remove_copied(&file, &f.path("log2")).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"12");
    }

    #[test]
    fn the_copy_is_kept_if_the_original_cannot_be_removed() {
        if is_root() {
            return;
        }
        let f = Fixture::new();
        f.write("d/a", "1");
        chmod(&f.path("d"), 0o555);
        let error = f
            .trash
            .put_with(&f.path("d"), 1, crosses_devices)
            .unwrap_err();
        chmod(&f.path("d"), 0o755);
        assert!(error.to_string().contains("was copied to the trash"));
        assert_eq!(fs::read(f.path("d/a")).unwrap(), b"1");
        let items = f.trash.list().unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(fs::read(items[0].trash_path.join("a")).unwrap(), b"1");
        f.trash.empty().unwrap(); // read-only, so TempDir could not
    }

    #[test]
    fn set_id_bits_need_the_same_owner() {
        let f = Fixture::new();
        let path = f.write("tool", "");
        chmod(&path, 0o4755);
        copy_tree(&path, &f.path("copy")).unwrap();
        let (from, to) = (path.metadata().unwrap(), f.path("copy").metadata().unwrap());
        assert_eq!((to.uid(), to.gid()), (from.uid(), from.gid()));
        assert_eq!(mode(&f.path("copy")), 0o4755);
    }

    #[test]
    fn empty_removes_everything_but_the_directories() {
        let f = Fixture::new();
        f.trashed("a", "1");
        f.write("mod/pkg/file", "2");
        f.trash.put(&f.path("mod"), 1).unwrap();
        let module = f.trash.list().unwrap()[1].trash_path.clone();
        chmod(&module.join("pkg"), 0o555);
        chmod(&module, 0o000);
        fs::write(f.trash.files.join("orphan"), "").unwrap();
        let outside = f.write("outside", "keep");
        symlink(&outside, f.trash.files.join("link")).unwrap();
        f.trash.empty().unwrap();
        assert!(f.trash.is_empty().unwrap());
        assert!(f.trash.files.is_dir() && f.trash.meta.is_dir());
        assert_eq!(fs::read(outside).unwrap(), b"keep");
        f.trashed("b", "");
    }

    #[test]
    fn cleanup_drops_expired_then_oldest() {
        let f = Fixture::new();
        f.go_item("1_old", "/x/old", "2001-01-01T00:00:00+01:00", "12345");
        for name in ["a", "b", "c"] {
            f.trashed(name, "1234567890");
        }
        let none = Cleaned::default();
        // Neither overflows nor panics.
        for retention in [Duration::MAX, YEAR * 100] {
            assert_eq!(f.trash.cleanup(retention, u64::MAX).unwrap(), none);
        }
        let cleaned = f.trash.cleanup(YEAR, 20).unwrap();
        assert_eq!((cleaned.items, cleaned.bytes), (2, 15));
        let left: Vec<_> = f.trash.list().unwrap();
        let left: Vec<_> = left.iter().map(|i| i.original_path.clone()).collect();
        assert_eq!(left, [f.path("b"), f.path("c")]);
        assert_eq!(f.trash.cleanup(YEAR, 20).unwrap(), none);
        assert_eq!(f.trash.cleanup(YEAR, 0).unwrap().items, 2);
        assert!(f.trash.is_empty().unwrap());

        // Deleted in the future, according to a clock that was wrong.
        f.go_item("2_f", "/x/f", "2999-01-01T00:00:00Z", "1");
        assert_eq!(f.trash.cleanup(Duration::ZERO, 1).unwrap(), none);
    }

    #[test]
    fn cleanup_keeps_what_it_cannot_remove() {
        if is_root() {
            return;
        }
        let f = Fixture::new();
        f.go_item("1_old", "/x/old", "2001-01-01T00:00:00Z", "12345");
        f.trashed("new", "1");
        chmod(&f.trash.files, 0o500);
        let error = f.trash.cleanup(YEAR, 1).unwrap_err().to_string();
        let emptied = f.trash.empty();
        chmod(&f.trash.files, 0o700);
        assert!(error.contains("1_old"), "{error}");
        assert!(!error.contains("_new"), "{error}");
        assert!(emptied.is_err());
        assert_eq!(f.trash.list().unwrap().len(), 2);
    }
}
