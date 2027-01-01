//! The `--older-than`, `--size`, `--include`, ... criteria.

use std::{borrow::Cow, fs::Metadata, path::Path, time::SystemTime};

use crate::{paths::GLOB_OPTIONS, units::SizeFilter};

#[derive(Debug, Default)]
pub struct Filter {
    pub modified_before: Option<SystemTime>,
    pub modified_after: Option<SystemTime>,
    pub size: Option<SizeFilter>,
    pub include: Vec<glob::Pattern>,
    pub exclude: Vec<glob::Pattern>,
    pub regex: Option<regex::Regex>,
}

impl Filter {
    /// True if any criterion is set.
    pub fn is_active(&self) -> bool {
        self.modified_before.is_some()
            || self.modified_after.is_some()
            || self.size.is_some()
            || !self.include.is_empty()
            || !self.exclude.is_empty()
            || self.regex.is_some()
    }

    /// True if `--exclude` covers this path. `root` is the scanned target;
    /// patterns are tried on the file name, the absolute path, and the path
    /// relative to `root` and to each directory above it, so that
    /// `a/b/keep` works for the target `a/b` as well as for `b`.
    pub fn excludes(&self, path: &Path, root: &Path) -> bool {
        if self.exclude.is_empty() {
            return false;
        }
        let names = Names::new(path, root);
        // `dir/` is meant for directories, but the type is not known here:
        // rather keep a file of that name as well.
        self.exclude.iter().any(|p| names.matches(p, true))
    }

    /// True if every criterion other than `exclude` accepts the entry. The
    /// size criterion applies to non-directories only.
    pub fn accepts(&self, path: &Path, root: &Path, meta: &Metadata) -> bool {
        // An unknown modification time never qualifies.
        if let Some(limit) = self.modified_before
            && !meta.modified().is_ok_and(|time| time <= limit)
        {
            return false;
        }
        if let Some(limit) = self.modified_after
            && !meta.modified().is_ok_and(|time| time >= limit)
        {
            return false;
        }
        if !meta.is_dir() {
            match self.size {
                Some(SizeFilter::LargerThan(limit)) if meta.len() <= limit => return false,
                Some(SizeFilter::SmallerThan(limit)) if meta.len() >= limit => return false,
                _ => {}
            }
        }
        if self.include.is_empty() && self.regex.is_none() {
            return true;
        }
        let names = Names::new(path, root);
        let included =
            self.include.is_empty() || self.include.iter().any(|p| names.matches(p, meta.is_dir()));
        included
            && self
                .regex
                .as_ref()
                .is_none_or(|r| r.is_match(&names.full) || r.is_match(names.file_name()))
    }
}

/// The spellings of a path that a user may have had in mind.
struct Names<'a> {
    full: Cow<'a, str>,
    /// Length of the part of `full` that is the scanned target.
    root_len: usize,
}

impl<'a> Names<'a> {
    fn new(path: &'a Path, root: &Path) -> Self {
        Self {
            full: path.to_string_lossy(),
            root_len: root.to_string_lossy().len(),
        }
    }

    fn file_name(&self) -> &str {
        match self.full.rsplit_once('/') {
            Some((_, name)) if !name.is_empty() => name,
            _ => &self.full,
        }
    }

    /// Paths relative to the target and to each directory above it.
    fn relative(&self) -> impl Iterator<Item = &str> {
        self.full
            .match_indices('/')
            .take_while(|&(i, _)| i <= self.root_len)
            .map(|(i, _)| &self.full[i + 1..])
            .filter(|s| !s.is_empty())
    }

    /// `dir_slash`: whether a pattern ending in `/` may match.
    fn matches(&self, pattern: &glob::Pattern, dir_slash: bool) -> bool {
        let text = pattern.as_str();
        let prefix = if text.starts_with("./") { "./" } else { "" };
        let suffix = if dir_slash && text.ends_with('/') {
            "/"
        } else {
            ""
        };
        let plain = prefix.is_empty() && suffix.is_empty();

        [self.file_name(), &self.full]
            .into_iter()
            .chain(self.relative())
            .any(|name| {
                if plain {
                    pattern.matches_with(name, GLOB_OPTIONS)
                } else {
                    pattern.matches_with(&format!("{prefix}{name}{suffix}"), GLOB_OPTIONS)
                }
            })
    }
}

#[cfg(test)]
mod tests {
    use std::{ffi::OsStr, fs, os::unix::ffi::OsStrExt, time::Duration};

    use super::*;
    use crate::paths::compile_glob;

    fn excluding(pattern: &str) -> Filter {
        Filter {
            exclude: vec![compile_glob(pattern).unwrap()],
            ..Filter::default()
        }
    }

    fn including(pattern: &str) -> Filter {
        Filter {
            include: vec![compile_glob(pattern).unwrap()],
            ..Filter::default()
        }
    }

    #[test]
    fn active_if_any_criterion_is_set() {
        assert!(!Filter::default().is_active());
        assert!(excluding("x").is_active());
        assert!(including("x").is_active());
        for filter in [
            Filter {
                modified_before: Some(SystemTime::now()),
                ..Filter::default()
            },
            Filter {
                modified_after: Some(SystemTime::now()),
                ..Filter::default()
            },
            Filter {
                size: Some(SizeFilter::LargerThan(0)),
                ..Filter::default()
            },
            Filter {
                regex: Some(regex::Regex::new("x").unwrap()),
                ..Filter::default()
            },
        ] {
            assert!(filter.is_active());
        }
    }

    #[test]
    fn exclude_spellings() {
        let root = Path::new("/w/src/gen");
        let path = Path::new("/w/src/gen/sub/keep.cfg");
        for pattern in [
            "keep.cfg",
            "*.cfg",
            "sub/keep.cfg",
            "sub/*",
            "gen/sub/*.cfg",
            "src/gen/sub/keep.cfg",
            "./src/gen/sub/keep.cfg",
            "./sub/keep.cfg",
            "/w/src/gen/sub/keep.cfg",
            "/w/**/*.cfg",
            "**/sub/*",
            "sub/**",
            "keep.cfg/",
            "sub/keep.cfg/",
        ] {
            assert!(excluding(pattern).excludes(path, root), "{pattern}");
        }
        for pattern in [
            "keep",
            "*.CFG",
            "gen/*",
            "sub",
            "other/keep.cfg",
            "/keep.cfg",
            "/",
        ] {
            assert!(!excluding(pattern).excludes(path, root), "{pattern}");
        }
        assert!(excluding("gen").excludes(root, root));
        assert!(excluding("gen/").excludes(root, root));
        assert!(!Filter::default().excludes(path, root));
        assert!(excluding("etc").excludes(Path::new("/etc"), Path::new("/")));
    }

    #[test]
    fn non_utf8_names_can_be_excluded() {
        let path = Path::new(OsStr::from_bytes(b"/w/\xff\xfe/caf\xe9.txt"));
        let root = Path::new(OsStr::from_bytes(b"/w/\xff\xfe"));
        for pattern in ["*.txt", "caf?.txt", "*/caf*", "/w/*/*.txt"] {
            assert!(excluding(pattern).excludes(path, root), "{pattern}");
        }
    }

    #[test]
    fn criteria() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("build");
        fs::write(&file, "12345").unwrap();
        let now = SystemTime::now();
        let mtime = now - Duration::from_secs(1000);
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_modified(mtime)
            .unwrap();
        let mtime = fs::metadata(&file).unwrap().modified().unwrap();

        let accepts = |filter: &Filter, path: &Path| {
            filter.accepts(path, dir.path(), &fs::symlink_metadata(path).unwrap())
        };
        let before = |t| Filter {
            modified_before: Some(t),
            ..Filter::default()
        };
        let after = |t| Filter {
            modified_after: Some(t),
            ..Filter::default()
        };
        let second = Duration::from_secs(1);
        assert!(accepts(&Filter::default(), &file));
        assert!(accepts(&before(mtime), &file) && !accepts(&before(mtime - second), &file));
        assert!(accepts(&after(mtime), &file) && !accepts(&after(mtime + second), &file));

        use SizeFilter::{LargerThan, SmallerThan};
        for (size, expected) in [
            (LargerThan(4), true),
            (LargerThan(5), false),
            (LargerThan(0), true),
            (SmallerThan(6), true),
            (SmallerThan(5), false),
            (SmallerThan(0), false),
        ] {
            let filter = Filter {
                size: Some(size),
                ..Filter::default()
            };
            assert_eq!(accepts(&filter, &file), expected, "{size:?}");
            assert!(accepts(&filter, dir.path()), "directories have no size");
        }

        assert!(accepts(&including("bu*"), &file) && !accepts(&including("x*"), &file));
        assert!(!accepts(&including("build/"), &file), "not a directory");
        fs::create_dir(dir.path().join("out")).unwrap();
        assert!(accepts(&including("out/"), &dir.path().join("out")));

        let regex = |r| Filter {
            regex: Some(regex::Regex::new(r).unwrap()),
            ..Filter::default()
        };
        assert!(accepts(&regex("^build$"), &file), "file name");
        assert!(accepts(&regex("^/.*/build$"), &file), "full path");
        assert!(!accepts(&regex("^uild"), &file));
        // Every criterion has to agree.
        assert!(!accepts(
            &Filter {
                regex: regex("x$").regex,
                ..including("build")
            },
            &file
        ));
        // `exclude` is not this function's business.
        assert!(accepts(&excluding("build"), &file));
    }
}
