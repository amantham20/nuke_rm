//! Configuration file and protected-path rules.

use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::paths;

#[derive(Debug)]
pub struct Config {
    pub trash_retention_days: u32,
    pub trash_max_size_mb: u64,
    pub auto_cleanup_enabled: bool,
    pub protected: Protected,
}

/// What may not be deleted without `--force`.
#[derive(Debug, Default)]
pub struct Protected {
    /// Protected themselves, while their contents may be deleted (`/var`).
    pub exact: Vec<PathBuf>,
    /// Protected along with everything below them (`/etc`).
    pub trees: Vec<PathBuf>,
    /// Like `trees`, for globs and relative names (`.git`, `*.critical`).
    pub patterns: Vec<glob::Pattern>,
    /// The user's own patterns. Unlike the built-in ones (`.git` goes along
    /// with its project) these also hold for entries found inside a target.
    pub user_patterns: Vec<glob::Pattern>,
}

const EXACT: &[&str] = &[
    "/",
    "/usr",
    "/usr/local",
    "/var",
    "/run",
    "/tmp",
    "/dev",
    "/proc",
    "/sys",
    "/opt",
    // macOS
    "/Library",
    "/Applications",
    "/private",
    "/cores",
    "~/Library",
    "~/.config",
    "~/.local/share",
];

const TREES: &[&str] = &[
    "/bin",
    "/sbin",
    "/lib",
    "/lib64",
    "/etc",
    "/boot",
    "/usr/bin",
    "/usr/sbin",
    "/usr/lib",
    "/usr/etc",
    "/usr/local/bin",
    "/usr/local/sbin",
    "/usr/local/lib",
    "/usr/local/etc",
    "/var/lib",
    // macOS
    "/System",
    "/private/etc",
    "~/.ssh",
    "~/.gnupg",
];

const PATTERNS: &[&str] = &[".git", "node_modules"];

/// The file as written. `null` means the same as leaving the key out.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct File {
    protected_paths: Option<Vec<String>>,
    trash_retention_days: Option<u32>,
    trash_max_size_mb: Option<u64>,
    auto_cleanup_enabled: Option<bool>,
}

impl Config {
    /// Loads `~/.config/nuke/config.yaml` over the defaults. A missing file is
    /// fine; an unreadable or invalid one is an error, because ignoring it
    /// would silently drop the user's protected paths.
    pub fn load(home: Option<&Path>) -> Result<Self> {
        // Protected paths are compared with absolute ones.
        let home = home.and_then(|home| paths::absolute(home).ok());
        let home = home.as_deref();

        let mut config = Self {
            trash_retention_days: 30,
            trash_max_size_mb: 5000,
            auto_cleanup_enabled: true,
            protected: Protected::defaults(home)?,
        };
        if let Some(home) = home {
            let path = home.join(".config/nuke/config.yaml");
            if let Some(text) = read_if_exists(&path)? {
                config
                    .apply(&text, home)
                    .with_context(|| format!("invalid config file '{}'", path.display()))?;
            }
        }
        Ok(config)
    }

    fn apply(&mut self, text: &str, home: &Path) -> Result<()> {
        // YAML reads a bare `- ~` as null, but it can only mean the home
        // directory here.
        let options = serde_saphyr::options! { null_as_string: true };
        // An empty document is null, hence the `Option`.
        let file: Option<File> = serde_saphyr::from_str_with_options(text, options)?;
        let file = file.unwrap_or_default();

        if let Some(days) = file.trash_retention_days {
            self.trash_retention_days = days;
        }
        if let Some(mb) = file.trash_max_size_mb {
            ensure!(mb <= u64::MAX >> 20, "trash_max_size_mb: {mb} is too large");
            self.trash_max_size_mb = mb;
        }
        if let Some(enabled) = file.auto_cleanup_enabled {
            self.auto_cleanup_enabled = enabled;
        }
        for entry in file.protected_paths.unwrap_or_default() {
            self.protected
                .add_entry(&entry, home)
                .with_context(|| format!("protected_paths: \"{entry}\""))?;
        }
        Ok(())
    }
}

fn read_if_exists(path: &Path) -> Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        // A dangling link is not the same as having no configuration.
        Err(e) if e.kind() == io::ErrorKind::NotFound && !path.is_symlink() => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read config file '{}'", path.display())),
    }
}

impl Protected {
    /// True if `path` (absolute) is protected, or is an ancestor of a
    /// protected path and so would take it along.
    pub fn covers(&self, path: &Path) -> bool {
        self.exact
            .iter()
            .chain(&self.trees)
            .any(|p| p.starts_with(path))
            || self.trees.iter().any(|tree| path.starts_with(tree))
            || path
                .ancestors()
                .any(|p| matches_any(&self.patterns, p) || self.keeps(p))
    }

    /// True if an entry met while scanning a target must be kept because of
    /// one of the user's patterns. Looks at the entry itself, not its parents.
    pub fn keeps(&self, path: &Path) -> bool {
        matches_any(&self.user_patterns, path)
    }

    fn defaults(home: Option<&Path>) -> Result<Self> {
        let mut protected = Self::default();
        let expand = |list: &[&str]| -> Vec<PathBuf> {
            list.iter()
                .map(|p| paths::expand_tilde(p, home))
                .filter(|p| p.is_absolute())
                .collect()
        };
        for path in expand(EXACT) {
            push_with_targets(&mut protected.exact, path);
        }
        for path in expand(TREES) {
            push_with_targets(&mut protected.trees, path);
        }
        for name in PATTERNS {
            protected
                .patterns
                .push(paths::compile_glob(&format!("**/{name}"))?);
        }
        Ok(protected)
    }

    /// Adds one line of the user's `protected_paths`.
    fn add_entry(&mut self, entry: &str, home: &Path) -> Result<()> {
        let entry = entry.trim();
        if entry.is_empty() {
            return Ok(());
        }
        let path = paths::expand_tilde(entry, Some(home));
        // These could never match, leaving the path silently unprotected.
        if path.components().any(|c| c == Component::ParentDir) {
            bail!("\"..\" is not supported");
        }
        // Drops `.` components and a trailing slash.
        let path: PathBuf = path
            .components()
            .filter(|c| *c != Component::CurDir)
            .collect();
        let Some(text) = path.to_str().filter(|s| !s.is_empty()) else {
            bail!("not a valid path");
        };

        let is_glob = paths::has_glob_chars(text);
        if path.is_absolute() {
            if is_glob {
                self.user_patterns.push(paths::compile_glob(text)?);
            }
            // Also for globs: the name may be meant literally (`/data/[old]`),
            // and it makes `covers` refuse the directory the glob looks in.
            push_with_targets(&mut self.trees, path);
        } else {
            self.user_patterns
                .push(paths::compile_glob(&format!("**/{text}"))?);
            if is_glob {
                let literal = glob::Pattern::escape(text);
                self.user_patterns
                    .push(paths::compile_glob(&format!("**/{literal}"))?);
            }
        }
        Ok(())
    }
}

fn matches_any(patterns: &[glob::Pattern], path: &Path) -> bool {
    if patterns.is_empty() {
        return false;
    }
    let path = path.to_string_lossy();
    patterns
        .iter()
        .any(|p| p.matches_with(&path, paths::GLOB_OPTIONS))
}

/// Adds `path` and, if symlinks are involved (`/etc` on macOS, `/bin` on most
/// Linux systems), the place it really is.
fn push_with_targets(list: &mut Vec<PathBuf>, path: PathBuf) {
    let parent_resolved = paths::resolve_parent(&path);
    let resolved = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
    for path in [path, parent_resolved, resolved] {
        if !list.contains(&path) {
            list.push(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::symlink;

    use super::*;

    struct Home {
        _guard: tempfile::TempDir,
        path: PathBuf,
    }

    impl Home {
        fn new() -> Self {
            let guard = tempfile::tempdir().unwrap();
            let path = guard.path().canonicalize().unwrap();
            fs::create_dir_all(path.join(".config/nuke")).unwrap();
            Self {
                _guard: guard,
                path,
            }
        }

        fn load(&self, yaml: &str) -> Result<Config> {
            fs::write(self.path.join(".config/nuke/config.yaml"), yaml).unwrap();
            Config::load(Some(&self.path))
        }

        fn error(&self, yaml: &str) -> String {
            format!("{:#}", self.load(yaml).unwrap_err())
        }
    }

    fn assert_defaults(config: &Config) {
        assert_eq!(config.trash_retention_days, 30);
        assert_eq!(config.trash_max_size_mb, 5000);
        assert!(config.auto_cleanup_enabled);
        assert_eq!(config.protected.patterns.len(), PATTERNS.len());
    }

    #[test]
    fn defaults_without_a_file() {
        let home = Home::new();
        assert_defaults(&Config::load(Some(&home.path)).unwrap());
        assert_defaults(&Config::load(None).unwrap());
    }

    #[test]
    fn defaults_for_empty_files_and_nulls() {
        let home = Home::new();
        for yaml in [
            "",
            "\n\n",
            "# nothing\n  # here\n",
            "---\n",
            "{}",
            "protected_paths:\ntrash_retention_days:\ntrash_max_size_mb: ~\nauto_cleanup_enabled: null\n",
            "protected_paths: []\n",
            "protected_paths:\n  # - /data\n",
        ] {
            assert_defaults(
                &home
                    .load(yaml)
                    .unwrap_or_else(|e| panic!("{yaml:?}: {e:#}")),
            );
        }
    }

    #[test]
    fn example_file_parses() {
        let example = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/config.example.yaml"));
        assert_defaults(&Home::new().load(example).unwrap());
    }

    #[test]
    fn reads_every_key() {
        let config = Home::new()
            .load("protected_paths: [/data]\ntrash_retention_days: 7\ntrash_max_size_mb: 100\nauto_cleanup_enabled: false\n")
            .unwrap();
        assert_eq!(config.trash_retention_days, 7);
        assert_eq!(config.trash_max_size_mb, 100);
        assert!(!config.auto_cleanup_enabled);
        assert!(config.protected.covers(Path::new("/data/x")));
    }

    #[test]
    fn invalid_files_are_errors_naming_the_file() {
        let home = Home::new();
        for yaml in [
            "protected_path: [/data]",
            "trash_retention_days: -1",
            "trash_max_size_mb: -5",
            "trash_max_size_mb: 18446744073709551615",
            "trash_retention_days: soon",
            "trash_retention_days: 99999999999",
            "auto_cleanup_enabled: 3",
            "protected_paths: /data",
            "protected_paths: [",
            "protected_paths:\n  - *.critical\n",
            "protected_paths: ['a[']",
            "protected_paths: ['../x']",
            "protected_paths: ['.']",
            "trash_retention_days: 1\ntrash_retention_days: 2\n",
            "just text",
        ] {
            let error = home.error(yaml);
            assert!(
                error.contains(".config/nuke/config.yaml"),
                "{yaml:?}: {error}"
            );
        }
        assert!(home.error("protected_paths: ['a[']").contains("\"a[\""));
    }

    #[test]
    fn unreadable_files_are_errors() {
        let home = Home::new();
        let file = home.path.join(".config/nuke/config.yaml");
        symlink("nowhere", &file).unwrap();
        assert!(Config::load(Some(&home.path)).is_err());

        fs::remove_file(&file).unwrap();
        fs::create_dir(&file).unwrap();
        let error = format!("{:#}", Config::load(Some(&home.path)).unwrap_err());
        assert!(error.contains("config.yaml"), "{error}");
    }

    #[test]
    fn default_rules() {
        let home = Home::new();
        let protected = Config::load(Some(&home.path)).unwrap().protected;
        let covers = |p: &str| protected.covers(&paths::expand_tilde(p, Some(&home.path)));

        for path in [
            "/",
            "/usr",
            "/usr/local",
            "/usr/bin/env",
            "/etc",
            "/etc/passwd",
            "/bin/sh",
            "/var",
            "/var/lib/dpkg",
            "/tmp",
            "/home",
            "/System/x",
            "~",
            "~/.ssh",
            "~/.ssh/id_rsa",
            "~/.config",
            "~/.local",
            "~/.local/share",
            "/w/repo/.git",
            "/w/repo/.git/HEAD",
            "/w/node_modules",
            "/w/node_modules/a/b",
        ] {
            if path != "/home" || home.path.starts_with("/home") {
                assert!(covers(path), "{path}");
            }
        }
        for path in [
            "/var/log/x",
            "/tmp/x",
            "/usr/share/x",
            "/opt/x",
            "/etcetera",
            "~/.config/app",
            "~/.local/share/app",
            "~/.sshx",
            "~/project",
            "/w/repo/.github",
            "/w/x.git",
        ] {
            assert!(!covers(path), "{path}");
        }
        assert!(
            protected.covers(home.path.parent().unwrap()),
            "contains the home directory"
        );
    }

    #[test]
    fn user_rules() {
        let home = Home::new();
        let yaml = r#"
protected_paths:
  - ~/important/
  - "/data/./backups"
  - "*.critical"
  - secrets/prod
  - ./notes.txt
  - "/srv/*/keep"
  - "/data/[old]"
  - "[2024] photos"
  - ""
"#;
        let protected = home.load(yaml).unwrap().protected;
        let covers = |p: &str| protected.covers(&paths::expand_tilde(p, Some(&home.path)));
        for path in [
            "~/important",
            "~/important/a/b",
            "/data",
            "/data/backups/x",
            "/w/db.critical",
            "/w/db.critical/inner",
            "/db.critical",
            "/w/secrets/prod/key",
            "/w/notes.txt",
            "/srv/a/keep",
            "/srv/a/keep/x",
            "/srv",
            "/data/[old]/x",
            "/data/o",
            "/w/[2024] photos",
        ] {
            assert!(covers(path), "{path}");
        }
        for path in [
            "~/other",
            "/data/other",
            "/w/critical",
            "/w/secrets",
            "/w/secrets/dev",
            "/srv/a/other",
            "/srv/a/b/keep",
            "/w/notes.txt.bak",
        ] {
            assert!(!covers(path), "{path}");
        }
    }

    #[test]
    fn bare_tilde_means_home() {
        let home = Home::new();
        let protected = home.load("protected_paths:\n  - ~\n").unwrap().protected;
        assert!(protected.covers(&home.path.join("anything")));
        assert!(!protected.covers(Path::new("/w/x")));
    }

    #[test]
    fn symlinked_locations_are_protected_too() {
        let home = Home::new();
        let dotfiles = home.path.join("dotfiles/ssh");
        fs::create_dir_all(&dotfiles).unwrap();
        symlink(&dotfiles, home.path.join(".ssh")).unwrap();
        let alias = home.path.join("alias");
        symlink(&home.path, &alias).unwrap();

        let protected = Config::load(Some(&alias)).unwrap().protected;
        for path in [
            alias.join(".ssh/id"),
            home.path.join(".gnupg/x"),
            dotfiles.join("id"),
        ] {
            assert!(protected.covers(&path), "{}", path.display());
        }
    }
}
