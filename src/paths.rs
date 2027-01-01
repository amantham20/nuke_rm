//! Path normalisation and expansion of command-line targets.

use std::{
    env, fs, io,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Error, Result};

/// The user's home directory (falls back to the passwd entry without `$HOME`).
pub fn home_dir() -> Option<PathBuf> {
    env::home_dir().filter(|p| !p.as_os_str().is_empty())
}

/// Expands a leading `~` or `~/` to `home`.
pub fn expand_tilde(path: &str, home: Option<&Path>) -> PathBuf {
    match (path.strip_prefix('~'), home) {
        (Some(""), Some(home)) => home.to_owned(),
        // `join` with an absolute path would discard `home`, hence the trim.
        (Some(rest), Some(home)) if rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    }
}

/// Absolute path without `.` components or a trailing slash. A symlink in the
/// final position is never followed. `..` is resolved through the filesystem,
/// so `link/..` means what the kernel thinks it means.
pub fn absolute(path: &Path) -> Result<PathBuf> {
    if path.as_os_str().is_empty() {
        // Joining it to the current directory would name that directory.
        return Err(io::Error::new(io::ErrorKind::NotFound, "empty path").into());
    }
    let mut out = if path.is_absolute() {
        PathBuf::new()
    } else {
        env::current_dir().context("cannot determine the current directory")?
    };
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out = real_dir(&out)
                    .with_context(|| format!("cannot resolve '{}'", path.display()))?;
                out.pop();
            }
            other => out.push(other),
        }
    }
    Ok(out)
}

fn real_dir(path: &Path) -> io::Result<PathBuf> {
    let real = fs::canonicalize(path)?;
    if fs::metadata(&real)?.is_dir() {
        Ok(real)
    } else {
        Err(io::ErrorKind::NotADirectory.into())
    }
}

/// Like [`absolute`], with symlinks in the parent resolved too (the final
/// component is still not followed). Falls back to `path` if that fails.
pub fn resolve_parent(path: &Path) -> PathBuf {
    let resolve = || {
        let path = absolute(path).ok()?;
        match (path.parent(), path.file_name()) {
            (Some(parent), Some(name)) => Some(fs::canonicalize(parent).ok()?.join(name)),
            _ => Some(path),
        }
    };
    resolve().unwrap_or_else(|| path.to_owned())
}

/// Compiles a glob. `[^a]` is accepted as well as `[!a]`.
pub fn compile_glob(pattern: &str) -> Result<glob::Pattern> {
    glob::Pattern::new(&normalize_classes(pattern))
        .with_context(|| format!("invalid glob pattern \"{pattern}\""))
}

/// Rewrites `[^...]` to `[!...]`, leaving a `^` elsewhere alone.
fn normalize_classes(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        out.push(c);
        if c != '[' {
            continue;
        }
        if chars.next_if(|&c| c == '^' || c == '!').is_some() {
            out.push('!');
        }
        // The first character belongs to the class even if it is a `]`.
        out.extend(chars.next());
        for c in chars.by_ref() {
            out.push(c);
            if c == ']' {
                break;
            }
        }
    }
    out
}

/// True if `s` would be treated as a glob rather than a plain name.
pub fn has_glob_chars(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// Match options shared by every glob in the program: case-sensitive, `*` and
/// `?` do not cross `/`, and they do match a leading dot.
pub const GLOB_OPTIONS: glob::MatchOptions = glob::MatchOptions {
    case_sensitive: true,
    require_literal_separator: true,
    require_literal_leading_dot: false,
};

/// Expands one command-line target. A path that exists is always taken
/// literally, even if its name contains glob characters; otherwise it is tried
/// as a glob. Returns an empty vector if nothing matches.
///
/// Globs never match `.` or `..`, and `**` does not pass through symlinks.
pub fn expand_target(target: &Path) -> Result<Vec<PathBuf>> {
    let error = match fs::symlink_metadata(target) {
        Ok(_) => return Ok(vec![target.to_owned()]),
        Err(error) => error,
    };
    let Some(pattern) = target.to_str().filter(|s| has_glob_chars(s)) else {
        return match error.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Ok(vec![]),
            // It may well exist, so do not report it as missing.
            _ => Err(Error::new(error).context(format!("cannot access '{}'", target.display()))),
        };
    };

    compile_glob(pattern)?;
    let paths = glob::glob_with(&normalize_classes(pattern), GLOB_OPTIONS)
        .with_context(|| format!("invalid glob pattern \"{pattern}\""))?;

    let mut links = LinkCheck::new(pattern);
    let mut matches = Vec::new();
    let mut first_error = None;
    for path in paths {
        match path {
            // `.*` matches `.` and `..` here: nobody means to delete those.
            Ok(path) if dot_components(&path) > dot_components(target) => {}
            Ok(path) if links.passes_through_link(&path) => {}
            Ok(path) => matches.push(path),
            Err(error) => {
                first_error.get_or_insert(error);
            }
        }
    }
    match first_error {
        Some(error) if matches.is_empty() => {
            let context = format!("cannot read '{}'", error.path().display());
            Err(Error::new(io::Error::from(error)).context(context))
        }
        _ => Ok(matches),
    }
}

fn dot_components(path: &Path) -> usize {
    // `Path::components` would hide the `.` ones.
    path.as_os_str()
        .as_encoded_bytes()
        .split(|&b| b == b'/')
        .filter(|c| matches!(c, [b'.'] | [b'.', b'.']))
        .count()
}

/// The glob crate lets `**` descend into symlinked directories, which would
/// reach files outside of the tree the user is looking at.
struct LinkCheck {
    /// Number of leading components that come before the first `**`.
    literal: Option<usize>,
    /// The last directory checked: matches arrive grouped by directory.
    last: Option<(PathBuf, bool)>,
}

impl LinkCheck {
    fn new(pattern: &str) -> Self {
        let literal = Path::new(pattern)
            .components()
            .position(|c| c.as_os_str() == "**");
        Self {
            literal,
            last: None,
        }
    }

    fn passes_through_link(&mut self, path: &Path) -> bool {
        let (Some(literal), Some(parent)) = (self.literal, path.parent()) else {
            return false;
        };
        if let Some((dir, linked)) = &self.last
            && dir == parent
        {
            return *linked;
        }
        let depth = parent.components().count();
        let linked = parent
            .ancestors()
            .take(depth.saturating_sub(literal))
            .any(Path::is_symlink);
        self.last = Some((parent.to_owned(), linked));
        linked
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    /// A temporary directory with its real path (`/var` is a link on macOS).
    fn tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().canonicalize().unwrap();
        (dir, path)
    }

    fn touch(path: PathBuf) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "x").unwrap();
    }

    fn expand(target: PathBuf) -> Vec<PathBuf> {
        let mut paths = expand_target(&target).unwrap();
        paths.sort();
        paths
    }

    #[test]
    fn expands_tilde() {
        let home = Some(Path::new("/home/u"));
        for (input, expected) in [
            ("~", "/home/u"),
            ("~/", "/home/u"),
            ("~/a/b", "/home/u/a/b"),
            ("~//a", "/home/u/a"),
            ("~other/a", "~other/a"),
            ("/a/~", "/a/~"),
            ("a", "a"),
        ] {
            assert_eq!(expand_tilde(input, home), Path::new(expected), "{input}");
        }
        assert_eq!(expand_tilde("~/a", None), Path::new("~/a"));
    }

    #[test]
    fn absolute_normalizes() {
        let cwd = env::current_dir().unwrap();
        for (input, expected) in [
            ("/", PathBuf::from("/")),
            ("/..", PathBuf::from("/")),
            ("/a//b/./c/", PathBuf::from("/a/b/c")),
            ("/a/b/.", PathBuf::from("/a/b")),
            (".", cwd.clone()),
            ("./x", cwd.join("x")),
            ("x/", cwd.join("x")),
            ("..", cwd.parent().unwrap_or(Path::new("/")).to_owned()),
        ] {
            assert_eq!(absolute(Path::new(input)).unwrap(), expected, "{input}");
            assert_eq!(
                absolute(Path::new(input)).unwrap().as_os_str(),
                expected.as_os_str()
            );
        }
        assert!(absolute(Path::new("")).is_err());
    }

    #[test]
    fn absolute_resolves_dotdot_like_the_kernel() {
        let (_guard, dir) = tempdir();
        fs::create_dir_all(dir.join("real/sub")).unwrap();
        touch(dir.join("file"));
        symlink(dir.join("real/sub"), dir.join("link")).unwrap();

        assert_eq!(
            absolute(&dir.join("link/../x")).unwrap(),
            dir.join("real/x")
        );
        assert_eq!(absolute(&dir.join("link")).unwrap(), dir.join("link"));
        assert_eq!(absolute(&dir.join("link/")).unwrap(), dir.join("link"));

        let error = absolute(&dir.join("missing/../file")).unwrap_err();
        let kind = error
            .root_cause()
            .downcast_ref::<io::Error>()
            .unwrap()
            .kind();
        assert_eq!(kind, io::ErrorKind::NotFound);
        assert!(absolute(&dir.join("file/../file")).is_err());
    }

    #[test]
    fn resolves_only_the_parent() {
        let (_guard, dir) = tempdir();
        fs::create_dir(dir.join("real")).unwrap();
        symlink("real", dir.join("link")).unwrap();
        symlink("nowhere", dir.join("real/dangling")).unwrap();

        let resolved = resolve_parent(&dir.join("link/dangling"));
        assert_eq!(resolved, dir.join("real/dangling"));
        assert_eq!(resolve_parent(&dir.join("link")), dir.join("link"));
        assert_eq!(resolve_parent(&dir.join("no/such")), dir.join("no/such"));
        assert_eq!(resolve_parent(Path::new("/")), Path::new("/"));
    }

    #[test]
    fn compiles_globs() {
        let matches = |pattern: &str, name: &str| {
            compile_glob(pattern)
                .unwrap()
                .matches_with(name, GLOB_OPTIONS)
        };
        assert!(matches("[^a]x", "bx") && !matches("[^a]x", "ax"));
        assert!(matches("[!a]x", "bx") && !matches("[!a]x", "ax"));
        assert!(matches("[a^]", "^") && !matches("[a^]", "b"));
        assert!(matches("[[^]", "^") && matches("[[^]", "["));
        assert!(matches("[]^]", "^") && matches("[]^]", "]"));
        assert!(matches("[^]]", "a") && !matches("[^]]", "]"));
        assert!(matches("^a", "^a"));
        assert!(matches("*", ".hidden"));
        assert!(!matches("*", "a/b") && !matches("a?b", "a/b") && !matches("*.log", "a.LOG"));

        for bad in ["[", "a[b", "[^]", "***", "a**"] {
            let error = compile_glob(bad).unwrap_err().to_string();
            assert!(error.contains(&format!("\"{bad}\"")), "{error}");
        }
    }

    #[test]
    fn existing_targets_are_literal() {
        let (_guard, dir) = tempdir();
        touch(dir.join("a[1].txt"));
        touch(dir.join("a1.txt"));
        touch(dir.join("*"));
        symlink("nowhere", dir.join("dangling")).unwrap();

        for name in ["a[1].txt", "*", "dangling"] {
            assert_eq!(expand(dir.join(name)), [dir.join(name)]);
        }
        fs::remove_file(dir.join("a[1].txt")).unwrap();
        assert_eq!(expand(dir.join("a[1].txt")), [dir.join("a1.txt")]);
    }

    #[test]
    fn expands_globs() {
        let (_guard, dir) = tempdir();
        for name in ["a.log", "b.log", "c.txt", ".d.log", "sub/e.log"] {
            touch(dir.join(name));
        }
        let all = [dir.join(".d.log"), dir.join("a.log"), dir.join("b.log")];
        assert_eq!(expand(dir.join("*.log")), all);
        assert_eq!(expand(dir.join("[^a].log")), [dir.join("b.log")]);
        assert_eq!(expand(dir.join("**/e.log")), [dir.join("sub/e.log")]);
        assert!(expand(dir.join("*.zip")).is_empty());
        assert!(expand(dir.join("missing")).is_empty());
        assert!(expand(dir.join("a.log/x")).is_empty());
        assert!(expand(PathBuf::new()).is_empty());
        assert!(expand_target(&dir.join("x[")).is_err());
    }

    #[test]
    fn globs_never_match_dot_and_dotdot() {
        let (_guard, dir) = tempdir();
        touch(dir.join("sub/.hidden"));
        touch(dir.join("sub/x"));
        touch(dir.join("x"));

        assert_eq!(expand(dir.join("sub/.*")), [dir.join("sub/.hidden")]);
        assert!(expand(dir.join("sub/.*/x")).is_empty());
        assert_eq!(expand(dir.join("sub/../[x]")), [dir.join("sub/../x")]);
    }

    #[test]
    fn recursive_globs_do_not_follow_links() {
        let (_guard, dir) = tempdir();
        touch(dir.join("outside/x.tmp"));
        touch(dir.join("tree/sub/x.tmp"));
        symlink("../outside", dir.join("tree/link")).unwrap();
        symlink("tree", dir.join("alias")).unwrap();

        assert_eq!(
            expand(dir.join("tree/**/*.tmp")),
            [dir.join("tree/sub/x.tmp")]
        );
        // A link the user typed is fine.
        assert_eq!(
            expand(dir.join("alias/**/*.tmp")),
            [dir.join("alias/sub/x.tmp")]
        );
        assert_eq!(expand(dir.join("tree/**/link")), [dir.join("tree/link")]);
    }

    #[test]
    fn unreadable_directory_does_not_hide_matches() {
        use std::os::unix::fs::PermissionsExt;

        let (_guard, dir) = tempdir();
        touch(dir.join("a/x"));
        fs::create_dir(dir.join("b")).unwrap();
        fs::set_permissions(dir.join("b"), fs::Permissions::from_mode(0o000)).unwrap();
        let is_root = fs::read_dir(dir.join("b")).is_ok();

        let found = expand_target(&dir.join("*/x*"));
        let failed = expand_target(&dir.join("b/x*"));
        fs::set_permissions(dir.join("b"), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(found.unwrap(), [dir.join("a/x")]);
        assert_eq!(failed.is_err(), !is_root);
    }
}
