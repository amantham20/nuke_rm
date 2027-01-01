//! End-to-end tests: run the real binary in a temporary directory with a
//! temporary HOME and look at exit codes, output and what is left on disk.
//!
//! Dangerous-operation tests use the literal target `*` inside the temporary
//! directory. No test may pass a real system path together with `--force`.

use std::collections::BTreeMap;
use std::ffi::OsStr;
#[cfg(target_os = "linux")]
use std::ffi::OsString;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use tempfile::TempDir;

const NUKE: &str = env!("CARGO_BIN_EXE_nuke");
const TIMEOUT: Duration = Duration::from_secs(120);
const DAY: u64 = 24 * 60 * 60;

// ---------------------------------------------------------------------------
// Harness
// ---------------------------------------------------------------------------

struct Sandbox {
    _tmp: TempDir,
    base: PathBuf,
    home: PathBuf,
    work: PathBuf,
}

impl Sandbox {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        // On macOS the temporary directory is reached through a symlink.
        let base = tmp.path().canonicalize().unwrap();
        let home = base.join("home");
        let work = base.join("work");
        fs::create_dir(&home).unwrap();
        fs::create_dir(&work).unwrap();
        Self {
            _tmp: tmp,
            base,
            home,
            work,
        }
    }

    fn nuke<S: AsRef<OsStr>>(&self, args: impl IntoIterator<Item = S>) -> Run {
        let mut command = Command::new(NUKE);
        command
            .args(args)
            .current_dir(&self.work)
            .env("HOME", &self.home)
            .env_remove("NUKE_NO_TRASH")
            .env_remove("XDG_CONFIG_HOME");
        Run {
            command,
            stdin: Vec::new(),
        }
    }

    fn path(&self, name: impl AsRef<Path>) -> PathBuf {
        self.work.join(name)
    }

    /// Writes a file, creating its parent directories.
    fn file(&self, name: impl AsRef<Path>, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.path(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, content).unwrap();
        path
    }

    fn files(&self, names: &[&str]) {
        for name in names {
            self.file(name, *name);
        }
    }

    fn dir(&self, name: impl AsRef<Path>) -> PathBuf {
        let path = self.path(name);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn config(&self, yaml: &str) {
        let dir = self.home.join(".config/nuke");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("config.yaml"), yaml).unwrap();
    }

    #[track_caller]
    fn assert_exists(&self, names: &[&str]) {
        for name in names {
            assert!(exists(&self.path(name)), "{name} should still exist");
        }
    }

    #[track_caller]
    fn assert_gone(&self, names: &[&str]) {
        for name in names {
            assert!(!exists(&self.path(name)), "{name} should be gone");
        }
    }

    fn trash(&self) -> PathBuf {
        self.home.join(".nuke-trash")
    }

    /// Number of entries in the trash, checking that data and metadata agree.
    #[track_caller]
    fn trashed(&self) -> usize {
        let count = |dir: &str| fs::read_dir(self.trash().join(dir)).map_or(0, Iterator::count);
        let (data, meta) = (count("files"), count("meta"));
        assert_eq!(data, meta, "files/ and meta/ disagree");
        data
    }

    /// Puts a file into the trash the way the Go releases did.
    fn plant(&self, name: &str, content: &[u8], original: &Path, deleted_at: &str) -> PathBuf {
        let data = self.trash().join("files").join(name);
        fs::create_dir_all(data.parent().unwrap()).unwrap();
        fs::write(&data, content).unwrap();
        self.plant_meta(name, &data, original, deleted_at, content.len(), false);
        data
    }

    fn plant_meta(
        &self,
        name: &str,
        data: &Path,
        original: &Path,
        deleted_at: &str,
        size: usize,
        is_dir: bool,
    ) {
        let meta = self.trash().join("meta");
        fs::create_dir_all(&meta).unwrap();
        let json = format!(
            "{{\n  \"original_path\": \"{}\",\n  \"trash_path\": \"{}\",\n  \
             \"deleted_at\": \"{deleted_at}\",\n  \"size\": {size},\n  \"is_dir\": {is_dir}\n}}",
            original.display(),
            data.display(),
        );
        fs::write(meta.join(format!("{name}.json")), json).unwrap();
    }
}

struct Run {
    command: Command,
    stdin: Vec<u8>,
}

impl Run {
    fn stdin(mut self, input: &str) -> Self {
        self.stdin = input.into();
        self
    }

    fn env(mut self, key: &str, value: impl AsRef<OsStr>) -> Self {
        self.command.env(key, value);
        self
    }

    fn cwd(mut self, dir: &Path) -> Self {
        self.command.current_dir(dir);
        self
    }

    fn spawn(&mut self) -> Child {
        self.command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[track_caller]
    fn run(mut self) -> Output {
        let child = self.spawn();
        self.finish(child)
    }

    #[track_caller]
    fn finish(self, mut child: Child) -> Output {
        let start = Instant::now();
        // The child may exit without reading its input, so EPIPE is fine.
        let _ = child.stdin.take().unwrap().write_all(&self.stdin);
        let stdout = child.stdout.take().map(read_all);
        let stderr = child.stderr.take().map(read_all);
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break Some(status);
            }
            if start.elapsed() > TIMEOUT {
                child.kill().unwrap();
                child.wait().unwrap();
                break None;
            }
            thread::sleep(Duration::from_millis(5));
        };
        let output = Output {
            command: format!("{:?}", self.command),
            code: status.and_then(|s| s.code()),
            stdout: stdout.map_or_else(String::new, |t| t.join().unwrap()),
            stderr: stderr.map_or_else(String::new, |t| t.join().unwrap()),
            elapsed: start.elapsed(),
        };
        assert!(status.is_some(), "timed out\n{output}");
        assert!(!output.stderr.contains("panicked"), "panicked\n{output}");
        output
    }
}

fn read_all(mut pipe: impl Read + Send + 'static) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes).unwrap();
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

struct Output {
    command: String,
    /// `None` if the process was killed by a signal.
    code: Option<i32>,
    stdout: String,
    stderr: String,
    elapsed: Duration,
}

impl std::fmt::Display for Output {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "command: {}\nexit code: {:?} after {:?}\n--- stdout\n{}\n--- stderr\n{}\n---",
            self.command, self.code, self.elapsed, self.stdout, self.stderr
        )
    }
}

impl Output {
    #[track_caller]
    fn code(&self, expected: i32) -> &Self {
        assert_eq!(self.code, Some(expected), "wrong exit code\n{self}");
        self
    }

    #[track_caller]
    fn ok(&self) -> &Self {
        self.code(0)
    }

    #[track_caller]
    fn out(&self, needle: impl AsRef<str>) -> &Self {
        let needle = needle.as_ref();
        assert!(
            self.stdout.contains(needle),
            "{needle:?} not on stdout\n{self}"
        );
        self
    }

    #[track_caller]
    fn err(&self, needle: impl AsRef<str>) -> &Self {
        let needle = needle.as_ref();
        assert!(
            self.stderr.contains(needle),
            "{needle:?} not on stderr\n{self}"
        );
        self
    }

    fn all(&self) -> String {
        format!("{}\n{}", self.stdout, self.stderr)
    }

    /// For text whose stream is not laid down.
    #[track_caller]
    fn either(&self, needle: impl AsRef<str>) -> &Self {
        let needle = needle.as_ref();
        assert!(
            self.all().contains(needle),
            "{needle:?} not in the output\n{self}"
        );
        self
    }

    #[track_caller]
    fn without(&self, needle: impl AsRef<str>) -> &Self {
        let needle = needle.as_ref();
        assert!(
            !self.all().contains(needle),
            "{needle:?} should not be in the output\n{self}"
        );
        self
    }

    /// Checks the number of selected entries, directories included.
    #[track_caller]
    fn selected(&self, count: usize) -> &Self {
        let found = self.stdout.lines().find_map(|line| {
            let rest = line.trim().strip_prefix("Files to delete: ")?;
            rest.split_whitespace().next()
        });
        assert_eq!(
            found,
            Some(count.to_string().as_str()),
            "wrong count\n{self}"
        );
        self
    }
}

/// Also true for a dangling symlink.
fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn age(path: &Path, seconds: u64) {
    fs::File::open(path)
        .unwrap()
        .set_modified(SystemTime::now() - Duration::from_secs(seconds))
        .unwrap();
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// Everything below `root`: type and mode, mtime of files, content or link target.
fn snapshot(root: &Path) -> BTreeMap<PathBuf, (u32, i64, Vec<u8>)> {
    let mut found = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(path) = pending.pop() {
        let meta = path.symlink_metadata().unwrap();
        let (mtime, content) = if meta.is_dir() {
            pending.extend(fs::read_dir(&path).unwrap().map(|e| e.unwrap().path()));
            (0, Vec::new())
        } else if meta.is_symlink() {
            let target = fs::read_link(&path).unwrap();
            (0, target.into_os_string().as_bytes().to_vec())
        } else {
            (meta.mtime(), fs::read(&path).unwrap())
        };
        let name = path.strip_prefix(root).unwrap().to_path_buf();
        found.insert(name, (meta.mode(), mtime, content));
    }
    found
}

/// A directory with a bit of everything in it.
fn varied_tree(sandbox: &Sandbox, name: &str) -> PathBuf {
    let dir = sandbox.dir(name);
    let script = sandbox.file(format!("{name}/bin/run.sh"), "#!/bin/sh\n");
    chmod(&script, 0o750);
    let secret = sandbox.file(format!("{name}/secret"), "s3cret");
    chmod(&secret, 0o600);
    age(&secret, 400 * DAY);
    sandbox.file(format!("{name}/empty.txt"), "");
    sandbox.file(format!("{name}/.hidden"), "dot");
    sandbox.file(format!("{name}/data.bin"), [0u8, 159, 146, 150, 255]);
    sandbox.dir(format!("{name}/void/deeper"));
    symlink("bin/run.sh", dir.join("relative-link")).unwrap();
    symlink("/nonexistent/target", dir.join("dangling-link")).unwrap();
    symlink("bin", dir.join("dir-link")).unwrap();
    chmod(&dir.join("bin"), 0o711);
    dir
}

// ---------------------------------------------------------------------------
// Help, version, usage errors
// ---------------------------------------------------------------------------

#[test]
fn help_lists_every_option() {
    let s = Sandbox::new();
    for flag in ["--help", "-h"] {
        let out = s.nuke([flag]).run();
        out.ok();
        assert!(out.stderr.is_empty(), "{out}");
        assert!(out.stdout.to_lowercase().contains("usage"), "{out}");
        for option in [
            "--recursive",
            "--force",
            "--interactive",
            "--verbose",
            "--dry-run",
            "--shred",
            "--no-countdown",
            "--workers",
            "--empty-trash",
            "--cleanup-trash",
            "--show-trash",
            "--restore",
            "--older-than",
            "--newer-than",
            "--size",
            "--exclude",
            "--include",
            "--regex",
            "--version",
        ] {
            out.out(option);
        }
    }
    s.nuke(["--help"]).run().out("NUKE_NO_TRASH");
}

#[test]
fn no_arguments_prints_help() {
    let s = Sandbox::new();
    let out = s.nuke([""; 0]).run();
    out.ok().out("--recursive");
    assert!(!s.trash().exists());
}

#[test]
fn version_in_all_spellings() {
    let s = Sandbox::new();
    for arg in ["--version", "-V", "version"] {
        let out = s.nuke([arg]).run();
        out.ok()
            .out(env!("CARGO_PKG_VERSION"))
            .out("commit")
            .out("github.com/amantham20/nuke_rm");
        assert!(out.stderr.is_empty(), "{out}");
    }
}

#[test]
fn file_called_version_can_be_deleted() {
    let s = Sandbox::new();
    s.files(&["version"]);
    s.nuke(["version"]).run().ok();
    s.assert_exists(&["version"]);
    s.nuke(["-f", "version"]).run().ok();
    s.assert_gone(&["version"]);
}

#[test]
fn usage_errors_exit_with_2_and_delete_nothing() {
    let s = Sandbox::new();
    s.files(&["a.txt"]);
    for bad in [
        "--no-such-option",
        "-Z",
        "--size=big",
        "--size=",
        "--size=+",
        "--older-than=soon",
        "--older-than=5 parsecs",
        "--newer-than=",
        "--newer-than=-1d",
        "--regex=(",
        "--include=[",
        "--exclude=[",
        "--workers=0",
        "--workers=1025",
        "--workers=many",
        "--workers=-1",
    ] {
        let out = s.nuke(["-f", bad, "a.txt"]).run();
        out.code(2);
        assert!(out.stdout.is_empty(), "errors belong on stderr\n{out}");
        assert!(!out.stderr.trim().is_empty(), "no explanation\n{out}");
        s.assert_exists(&["a.txt"]);
    }
}

#[test]
fn actions_are_exclusive_and_take_no_targets() {
    let s = Sandbox::new();
    s.files(&["a.txt", "b.txt"]);
    s.nuke(["-f", "b.txt"]).run().ok();
    let actions = [
        "--empty-trash",
        "--cleanup-trash",
        "--show-trash",
        "--restore=b.txt",
    ];
    for (i, action) in actions.iter().enumerate() {
        s.nuke(["-f", action, "a.txt"]).run().code(2);
        for other in &actions[i + 1..] {
            s.nuke(["-f", action, other]).run().code(2);
        }
    }
    s.assert_exists(&["a.txt"]);
    s.assert_gone(&["b.txt"]);
    assert_eq!(s.trashed(), 1);
}

#[test]
fn short_flags_combine_and_options_may_follow_targets() {
    let s = Sandbox::new();
    s.files(&["d/a", "e/b", "f"]);
    s.nuke(["-rf", "d"]).run().ok();
    s.nuke(["e", "--recursive", "--force"]).run().ok();
    s.nuke(["-vrf", "f"]).run().ok();
    s.assert_gone(&["d", "e", "f"]);
}

#[test]
fn option_values_may_be_separate_and_the_last_one_wins() {
    let s = Sandbox::new();
    let big = s.file("big", vec![1; 4096]);
    let small = s.file("small", "x");
    age(&big, 10 * DAY);
    s.nuke(["-f", "--size", "+1K", "--older-than", "1d", "big", "small"])
        .run()
        .ok()
        .selected(1);
    s.assert_gone(&["big"]);
    s.assert_exists(&["small"]);

    // A value that starts with a dash.
    s.file("big", vec![1; 4096]);
    s.nuke(["-f", "--size", "-1K", "big", "small"]).run().ok();
    assert!(!exists(&small));
    s.assert_exists(&["big"]);

    s.nuke(["-f", "--size=+1M", "--size=+1K", "big"]).run().ok();
    s.assert_gone(&["big"]);
}

// ---------------------------------------------------------------------------
// Deleting files and directories
// ---------------------------------------------------------------------------

#[test]
fn file_goes_to_the_trash() {
    let s = Sandbox::new();
    s.files(&["a.txt", "b.txt"]);
    s.nuke(["-f", "a.txt"])
        .run()
        .ok()
        .selected(1)
        .out("Successfully processed: 1 files");
    s.assert_gone(&["a.txt"]);
    s.assert_exists(&["b.txt"]);
    assert_eq!(s.trashed(), 1);
}

#[test]
fn several_targets_and_relative_paths() {
    let s = Sandbox::new();
    s.files(&["a", "sub/b", "c", "keep"]);
    let absolute = s.path("c");
    s.nuke([
        OsStr::new("-f"),
        OsStr::new("./a"),
        OsStr::new("sub/../sub/b"),
        absolute.as_os_str(),
    ])
    .run()
    .ok()
    .selected(3);
    s.assert_gone(&["a", "sub/b", "c"]);
    s.assert_exists(&["sub", "keep"]);
}

#[test]
fn directory_needs_recursive_unless_empty() {
    let s = Sandbox::new();
    s.files(&["full/a.txt", "other.txt"]);
    s.dir("empty");
    s.nuke(["-f", "full", "empty", "other.txt"])
        .run()
        .code(1)
        .err("full")
        .err("-r");
    s.assert_exists(&["full/a.txt"]);
    s.assert_gone(&["empty", "other.txt"]);
}

#[test]
fn recursive_directory_is_one_trash_entry() {
    let s = Sandbox::new();
    s.files(&["d/a", "d/b", "d/sub/c", "d/sub/deep/e"]);
    // Seven entries: four files and three directories.
    s.nuke(["-rf", "--no-countdown", "d"])
        .run()
        .ok()
        .selected(7)
        .out("Successfully processed: 7 files");
    s.assert_gone(&["d"]);
    assert_eq!(s.trashed(), 1);
}

#[test]
fn trailing_slash_on_a_directory() {
    let s = Sandbox::new();
    s.files(&["d/a"]);
    s.nuke(["-rf", "d/"]).run().ok();
    s.assert_gone(&["d"]);
    s.nuke(["--restore=d"]).run().ok();
    s.assert_exists(&["d/a"]);
}

#[test]
fn missing_target_is_an_error_without_force() {
    let s = Sandbox::new();
    s.files(&["a.txt"]);
    let out = s.nuke(["ghost.txt"]).run();
    out.code(1).err("ghost.txt");
    assert!(!out.stdout.contains("ghost.txt"), "{out}");

    // The others are still processed.
    s.nuke(["ghost.txt", "a.txt"])
        .stdin("y\n")
        .run()
        .code(1)
        .err("ghost.txt");
    s.assert_gone(&["a.txt"]);
}

#[test]
fn missing_target_is_a_warning_with_force() {
    let s = Sandbox::new();
    s.files(&["a.txt"]);
    s.nuke(["-f", "ghost.txt"]).run().ok().err("ghost.txt");
    s.nuke(["-f", "ghost.txt", "a.txt"])
        .run()
        .ok()
        .err("ghost.txt");
    s.assert_gone(&["a.txt"]);
    s.nuke(["-f", "*.nothing"]).run().ok();
}

#[test]
fn deletion_failure_is_reported_and_the_rest_goes_on() {
    let s = Sandbox::new();
    s.files(&["locked/a", "b"]);
    chmod(&s.path("locked"), 0o555);
    // Permissions do not stop root.
    if fs::write(s.path("locked/probe"), "").is_ok() {
        return;
    }
    let out = s.nuke(["-f", "locked/a", "b"]).run();
    chmod(&s.path("locked"), 0o755);
    out.code(1).err("locked/a");
    s.assert_exists(&["locked/a"]);
    s.assert_gone(&["b"]);
    assert_eq!(s.trashed(), 1);
}

#[test]
fn verbose_lists_the_files() {
    let s = Sandbox::new();
    s.files(&["a.txt", "b.txt"]);
    let (a, b) = (s.path("a.txt"), s.path("b.txt"));
    s.nuke(["-vf", "a.txt", "b.txt"])
        .run()
        .ok()
        .out(a.to_str().unwrap())
        .out(b.to_str().unwrap());
}

#[test]
fn summary_shows_the_total_size() {
    let s = Sandbox::new();
    s.file("a", vec![0; 1024]);
    s.file("b", vec![0; 512]);
    s.nuke(["-f", "a", "b"]).run().ok().out("1.50 KB");
}

#[test]
fn overlapping_and_duplicate_targets() {
    for targets in [
        &["d", "d/a"][..],
        &["d/a", "d"],
        &["d", "d"],
        &["d", "./d/", "d/sub/b", "d/sub"],
    ] {
        let s = Sandbox::new();
        s.files(&["d/a", "d/sub/b"]);
        let args = ["-rf", "--no-countdown"].iter().chain(targets);
        s.nuke(args)
            .run()
            .ok()
            .selected(4)
            .out("Successfully processed: 4 files");
        s.assert_gone(&["d"]);
        assert!(s.trashed() >= 1);
    }
    let s = Sandbox::new();
    s.files(&["a"]);
    s.nuke(["-f", "a", "./a", "a"]).run().ok().selected(1);
    assert_eq!(s.trashed(), 1);
}

#[test]
fn workers_option() {
    for workers in ["1", "3", "1024"] {
        let s = Sandbox::new();
        let names: Vec<String> = (0..40).map(|i| format!("f{i}")).collect();
        for name in &names {
            s.file(name, name);
        }
        let workers = format!("--workers={workers}");
        let args = ["-f", "--no-countdown", &workers]
            .into_iter()
            .chain(names.iter().map(String::as_str));
        s.nuke(args).run().ok().selected(40);
        assert_eq!(fs::read_dir(&s.work).unwrap().count(), 0);
        assert_eq!(s.trashed(), 40);
    }
}

#[test]
fn fifo_is_unlinked_without_being_opened() {
    let s = Sandbox::new();
    for args in [&["-f", "pipe"][..], &["-f", "--shred", "pipe"]] {
        let made = Command::new("mkfifo").arg(s.path("pipe")).status();
        assert!(made.unwrap().success());
        s.nuke(args).run().ok();
        s.assert_gone(&["pipe"]);
    }
}

// ---------------------------------------------------------------------------
// Dry run, prompts, countdown
// ---------------------------------------------------------------------------

#[test]
fn dry_run_changes_nothing_and_does_not_ask() {
    let s = Sandbox::new();
    varied_tree(&s, "d");
    s.files(&["a.txt"]);
    let before = snapshot(&s.base);
    for extra in [&[][..], &["-f"], &["--shred"], &["-i"]] {
        let args = ["--dry-run", "-r", "d", "a.txt"].iter().chain(extra);
        s.nuke(args)
            .run()
            .ok()
            .out("DRY RUN - The following would be deleted:")
            .out(s.path("a.txt").to_str().unwrap())
            .out(s.path("d/bin/run.sh").to_str().unwrap())
            .out("Dry run complete. No files were modified.")
            .without("Proceed with deletion?")
            .without("Delete? [y/n/a/q]")
            .without("Starting in");
        assert_eq!(before, snapshot(&s.base));
    }
}

#[test]
fn dry_run_lists_only_what_would_go() {
    let s = Sandbox::new();
    s.files(&["d/a.txt", "d/b.cfg"]);
    let out = s.nuke(["--dry-run", "-r", "--exclude=*.cfg", "d"]).run();
    out.ok().selected(1).out("a.txt").without("b.cfg");
}

#[test]
fn prompt_accepts_only_yes() {
    for (input, deleted) in [
        ("y\n", true),
        ("yes\n", true),
        ("Y\n", true),
        ("YES\n", true),
        (" y \n", true),
        ("n\n", false),
        ("no\n", false),
        ("\n", false),
        ("", false),
        ("yep\n", false),
        ("maybe\ny\n", false),
    ] {
        let s = Sandbox::new();
        s.files(&["a.txt"]);
        let out = s.nuke(["a.txt"]).stdin(input).run();
        out.ok().either("Proceed with deletion? [y/N]:");
        assert_eq!(!exists(&s.path("a.txt")), deleted, "{input:?}\n{out}");
        if !deleted {
            out.out("Operation cancelled.");
            assert_eq!(s.trashed(), 0);
        }
    }
}

#[test]
fn force_skips_the_prompt() {
    let s = Sandbox::new();
    s.files(&["a.txt"]);
    s.nuke(["-f", "a.txt"])
        .stdin("n\n")
        .run()
        .ok()
        .without("Proceed with deletion?");
    s.assert_gone(&["a.txt"]);
}

const SURE: &str = "yes I am sure";

#[test]
fn wildcard_only_target_needs_typed_confirmation() {
    for target in ["*", "./*"] {
        for input in ["", "y\n", "yes\n", "yes i am sure\n"] {
            for force in [false, true] {
                let s = Sandbox::new();
                s.files(&["a", "b"]);
                let args = [target, "-f"].into_iter().take(1 + usize::from(force));
                s.nuke(args)
                    .stdin(input)
                    .run()
                    .code(1)
                    .either("DANGEROUS OPERATION DETECTED!")
                    .either("To proceed, type 'yes I am sure':");
                s.assert_exists(&["a", "b"]);
            }
        }
    }
}

#[test]
fn typed_confirmation_then_prompt_from_the_same_pipe() {
    for (answer, deleted) in [("y\n", true), ("n\n", false), ("", false)] {
        let s = Sandbox::new();
        s.files(&["a", "b"]);
        let out = s.nuke(["*"]).stdin(&format!("{SURE}\n{answer}")).run();
        out.ok().either("Proceed with deletion?");
        assert_eq!(!exists(&s.path("a")), deleted, "{out}");
        assert_eq!(!exists(&s.path("b")), deleted, "{out}");
    }
    let s = Sandbox::new();
    s.files(&["a", "b"]);
    s.nuke(["-f", "./*"])
        .stdin(&format!("{SURE}\n"))
        .run()
        .ok()
        .without("Proceed with deletion?");
    s.assert_gone(&["a", "b"]);
}

#[test]
fn typed_confirmation_then_interactive() {
    let s = Sandbox::new();
    s.files(&["a", "b"]);
    s.nuke(["-i", "*"])
        .stdin(&format!("{SURE}\ny\nn\n"))
        .run()
        .ok();
    s.assert_gone(&["a"]);
    s.assert_exists(&["b"]);
}

#[test]
fn dry_run_of_a_dangerous_target_does_not_ask() {
    let s = Sandbox::new();
    s.files(&["a", "b"]);
    s.nuke(["--dry-run", "*"])
        .run()
        .ok()
        .selected(2)
        .without("To proceed, type");
    s.assert_exists(&["a", "b"]);
}

#[test]
fn countdown_for_more_than_five_entries_even_with_force() {
    let s = Sandbox::new();
    let names = ["1", "2", "3", "4", "5", "6"];
    s.files(&names);
    let out = s.nuke(["-f"].iter().chain(&names)).run();
    out.ok();
    assert!(out.elapsed >= Duration::from_secs(4), "{out}");
    s.assert_gone(&names);
}

#[test]
fn no_countdown_up_to_five_entries_or_when_switched_off() {
    let s = Sandbox::new();
    let names = ["1", "2", "3", "4", "5", "6"];
    s.files(&names);
    let out = s.nuke(["-f"].iter().chain(&names[..5])).run();
    out.ok().selected(5);
    assert!(out.elapsed < Duration::from_secs(4), "{out}");

    s.files(&names);
    let out = s.nuke(["-f", "--no-countdown"].iter().chain(&names)).run();
    out.ok().selected(6);
    assert!(out.elapsed < Duration::from_secs(4), "{out}");

    // Every single one was confirmed already.
    s.files(&names);
    let out = s.nuke(["-i"].iter().chain(&names)).stdin("a\n").run();
    out.ok();
    assert!(out.elapsed < Duration::from_secs(4), "{out}");
    s.assert_gone(&names);
}

#[test]
fn ctrl_c_during_the_countdown_deletes_nothing() {
    // SIGINT stays ignored in children of a shell background job.
    let probe = Command::new("sh")
        .args(["-c", "kill -INT $$; echo ignored"])
        .output()
        .unwrap();
    if !probe.stdout.is_empty() {
        eprintln!("skipped: SIGINT is ignored here");
        return;
    }
    let s = Sandbox::new();
    let names = ["1", "2", "3", "4", "5", "6"];
    s.files(&names);
    let mut run = s.nuke(["-f"].iter().chain(&names));
    let child = run.spawn();
    thread::sleep(Duration::from_secs(1));
    let killed = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    assert!(killed.unwrap().success());
    let out = run.finish(child);
    assert!(out.elapsed < Duration::from_secs(3), "{out}");
    out.without("Successfully processed");
    s.assert_exists(&names);
    assert_eq!(s.trashed(), 0);
}

// ---------------------------------------------------------------------------
// Interactive mode
// ---------------------------------------------------------------------------

#[test]
fn interactive_yes_and_no() {
    let s = Sandbox::new();
    s.files(&["a", "b", "c"]);
    s.nuke(["-i", "a", "b", "c"])
        .stdin("y\nn\nyes\n")
        .run()
        .ok()
        .either("Delete? [y/n/a/q] (yes/no/all/quit):")
        .without("Proceed with deletion?");
    s.assert_gone(&["a", "c"]);
    s.assert_exists(&["b"]);
}

#[test]
fn interactive_all_takes_the_rest() {
    let s = Sandbox::new();
    s.files(&["a", "b", "c", "d"]);
    s.nuke(["-i", "a", "b", "c", "d"])
        .stdin("n\na\n")
        .run()
        .ok();
    s.assert_exists(&["a"]);
    s.assert_gone(&["b", "c", "d"]);
}

#[test]
fn interactive_quit() {
    // Nothing marked yet.
    let s = Sandbox::new();
    s.files(&["a", "b", "c"]);
    s.nuke(["-i", "a", "b", "c"])
        .stdin("n\nq\n")
        .run()
        .ok()
        .out("Operation cancelled.");
    s.assert_exists(&["a", "b", "c"]);

    // With something marked it asks what to do about that.
    for (answer, deleted) in [("n\n", false), ("", false), ("y\n", true)] {
        let s = Sandbox::new();
        s.files(&["a", "b", "c"]);
        let out = s
            .nuke(["-i", "a", "b", "c"])
            .stdin(&format!("y\nq\n{answer}"))
            .run();
        out.ok();
        assert_eq!(!exists(&s.path("a")), deleted, "{out}");
        s.assert_exists(&["b", "c"]);
    }
}

#[test]
fn interactive_end_of_input_declines() {
    let s = Sandbox::new();
    s.files(&["a", "b"]);
    s.nuke(["-i", "a", "b"]).run().ok();
    s.assert_exists(&["a", "b"]);
    s.nuke(["-i", "a", "b"]).stdin("n\n").run().ok();
    s.assert_exists(&["a", "b"]);
}

#[test]
fn interactive_declined_child_keeps_its_directory() {
    let s = Sandbox::new();
    s.files(&["d/a", "d/sub/b"]);
    // b is declined; whatever else is asked is accepted.
    s.nuke(["-ri", "d"]).stdin("n\ny\ny\ny\ny\n").run().ok();
    s.assert_exists(&["d/sub/b"]);
    s.assert_gone(&["d/a"]);
}

#[test]
fn interactive_directory_goes_when_everything_was_accepted() {
    let s = Sandbox::new();
    s.files(&["d/a", "d/sub/b"]);
    s.nuke(["-ri", "d"]).stdin("y\ny\ny\ny\n").run().ok();
    s.assert_gone(&["d"]);
}

#[test]
fn interactive_declined_directory_stays() {
    let s = Sandbox::new();
    s.files(&["d/a"]);
    s.nuke(["-ri", "d"]).stdin("y\nn\n").run().ok();
    s.assert_exists(&["d"]);
    s.assert_gone(&["d/a"]);
}

// ---------------------------------------------------------------------------
// Filters
// ---------------------------------------------------------------------------

#[test]
fn filter_by_age() {
    let s = Sandbox::new();
    let fixture = || {
        for (name, days) in [("new", 0), ("week", 7), ("year", 365)] {
            age(&s.file(name, name), days * DAY);
        }
    };
    fixture();
    s.nuke(["-f", "--older-than=1d", "new", "week", "year"])
        .run()
        .ok()
        .selected(2);
    s.assert_exists(&["new"]);
    s.assert_gone(&["week", "year"]);

    fixture();
    s.nuke(["-f", "--newer-than=30d", "new", "week", "year"])
        .run()
        .ok()
        .selected(2);
    s.assert_exists(&["year"]);
    s.assert_gone(&["new", "week"]);

    fixture();
    s.nuke([
        "-f",
        "--older-than=24h",
        "--newer-than=1mo",
        "new",
        "week",
        "year",
    ])
    .run()
    .ok()
    .selected(1);
    s.assert_exists(&["new", "year"]);
    s.assert_gone(&["week"]);
}

#[test]
fn filter_by_size_is_exclusive_of_the_threshold() {
    let s = Sandbox::new();
    let fixture = || {
        s.file("less", vec![0; 1023]);
        s.file("exact", vec![0; 1024]);
        s.file("more", vec![0; 1025]);
    };
    for (size, gone, kept) in [
        ("+1K", &["more"][..], &["less", "exact"][..]),
        ("1k", &["more"], &["less", "exact"]),
        ("-1KB", &["less"], &["exact", "more"]),
        ("-1.5K", &["less", "exact", "more"], &[]),
    ] {
        fixture();
        let size = format!("--size={size}");
        s.nuke(["-f", &size, "less", "exact", "more"]).run().ok();
        s.assert_gone(gone);
        s.assert_exists(kept);
    }
}

#[test]
fn size_filter_keeps_directories_with_other_files() {
    let s = Sandbox::new();
    s.file("d/big", vec![0; 3000]);
    s.file("d/sub/big", vec![0; 3000]);
    s.files(&["d/small", "d/sub/small"]);
    s.nuke(["-rf", "--size=+1K", "d"]).run().ok().selected(2);
    s.assert_gone(&["d/big", "d/sub/big"]);
    s.assert_exists(&["d/small", "d/sub/small"]);
}

#[test]
fn exclude_keeps_the_file_and_its_directories() {
    let s = Sandbox::new();
    s.files(&["d/a.txt", "d/sub/x.cfg", "d/sub/b.txt", "d/plain/c.txt"]);
    s.nuke(["-rf", "--no-countdown", "--exclude=*.cfg", "d"])
        .run()
        .ok();
    s.assert_exists(&["d/sub/x.cfg"]);
    s.assert_gone(&["d/a.txt", "d/sub/b.txt", "d/plain"]);
    assert_eq!(
        fs::read_to_string(s.path("d/sub/x.cfg")).unwrap(),
        "d/sub/x.cfg"
    );
}

#[test]
fn exclude_on_a_directory_protects_its_contents() {
    let s = Sandbox::new();
    s.files(&["d/a.txt", "d/keep/b.txt", "d/keep/deep/c.txt"]);
    s.nuke(["-rf", "--exclude=keep", "d"]).run().ok();
    s.assert_gone(&["d/a.txt"]);
    s.assert_exists(&["d/keep/b.txt", "d/keep/deep/c.txt"]);
}

#[test]
fn exclude_is_repeatable_and_takes_paths() {
    let s = Sandbox::new();
    s.files(&[
        "d/a.txt",
        "d/b.cfg",
        "d/c.key",
        "d/sub/e.txt",
        "d/sub/f.log",
    ]);
    let absolute = format!("--exclude={}", s.path("d/sub/*.txt").display());
    s.nuke([
        "-rf",
        "--no-countdown",
        "--exclude=*.cfg",
        "--exclude=*.key",
        &absolute,
        "d",
    ])
    .run()
    .ok();
    s.assert_gone(&["d/a.txt", "d/sub/f.log"]);
    s.assert_exists(&["d/b.cfg", "d/c.key", "d/sub/e.txt"]);
}

#[test]
fn excluded_target_is_not_deleted() {
    let s = Sandbox::new();
    s.files(&["a.cfg"]);
    s.nuke(["--exclude=*.cfg", "a.cfg"])
        .run()
        .ok()
        .out("No files match the specified criteria.");
    s.assert_exists(&["a.cfg"]);
}

#[test]
fn include_is_repeatable() {
    let s = Sandbox::new();
    s.files(&["d/a.log", "d/b.tmp", "d/c.txt", "d/sub/e.log"]);
    s.nuke(["-rf", "--include=*.log", "--include=*.tmp", "d"])
        .run()
        .ok()
        .selected(3);
    s.assert_gone(&["d/a.log", "d/b.tmp", "d/sub/e.log"]);
    s.assert_exists(&["d/c.txt", "d/sub"]);
}

#[test]
fn regex_matches_the_path_or_the_name() {
    let s = Sandbox::new();
    s.files(&["d/apple.txt", "d/banana.txt", "d/sub/avocado.txt", "d/a.md"]);
    s.nuke(["-rf", r"--regex=^a.*\.txt$", "d"])
        .run()
        .ok()
        .selected(2);
    s.assert_gone(&["d/apple.txt", "d/sub/avocado.txt"]);
    s.assert_exists(&["d/banana.txt", "d/a.md", "d/sub"]);

    s.files(&["d/sub/other.txt"]);
    s.nuke(["-rf", r"--regex=/sub/.*\.txt$", "d"])
        .run()
        .ok()
        .selected(1);
    s.assert_gone(&["d/sub/other.txt"]);
    s.assert_exists(&["d/banana.txt"]);
}

#[test]
fn all_filters_combined() {
    let s = Sandbox::new();
    let old_big = |name: &str| age(&s.file(name, vec![0; 2048]), 10 * DAY);
    for name in ["d/hit-1.log", "d/sub/hit-2.log", "d/hit-skip.log"] {
        old_big(name);
    }
    old_big("d/hit-3.txt"); // not included
    old_big("d/miss.log"); // regex
    old_big("d/ancient/hit-4.log");
    age(&s.path("d/ancient/hit-4.log"), 400 * DAY); // newer-than
    s.file("d/hit-5.log", vec![0; 2048]); // older-than
    age(&s.file("d/hit-6.log", "small"), 10 * DAY); // size

    s.nuke([
        "-rf",
        "--older-than=1w",
        "--newer-than=1y",
        "--size=+1K",
        "--include=*.log",
        "--exclude=*skip*",
        "--regex=hit",
        "d",
    ])
    .run()
    .ok()
    .selected(2);
    s.assert_gone(&["d/hit-1.log", "d/sub/hit-2.log"]);
    s.assert_exists(&[
        "d/hit-skip.log",
        "d/hit-3.txt",
        "d/miss.log",
        "d/ancient/hit-4.log",
        "d/hit-5.log",
        "d/hit-6.log",
    ]);
}

#[test]
fn nothing_matched_is_a_success() {
    let s = Sandbox::new();
    s.files(&["d/a.txt"]);
    s.nuke(["-r", "--include=*.nope", "d"])
        .run()
        .ok()
        .out("No files match the specified criteria.")
        .without("Proceed with deletion?");
    s.assert_exists(&["d/a.txt"]);
}

// ---------------------------------------------------------------------------
// Names and globs
// ---------------------------------------------------------------------------

#[test]
fn glob_targets_are_expanded() {
    let s = Sandbox::new();
    s.files(&["a.log", "b.log", "c.txt", "sub/d.log"]);
    s.nuke(["-f", "*.log"]).run().ok().selected(2);
    s.assert_gone(&["a.log", "b.log"]);
    s.nuke(["-f", "*/?.log"]).run().ok().selected(1);
    s.assert_gone(&["sub/d.log"]);
    s.files(&["a1", "a2", "a3"]);
    s.nuke(["-f", "a[12]"]).run().ok().selected(2);
    s.assert_exists(&["a3", "c.txt"]);
}

#[test]
fn existing_name_with_glob_characters_is_literal() {
    for (literal, other) in [
        ("a[1].txt", "a1.txt"),
        ("b*.txt", "bcd.txt"),
        ("c?", "cc"),
        ("[", "x"),
        ("{a,b}", "a"),
    ] {
        let s = Sandbox::new();
        s.files(&[literal, other]);
        s.nuke(["-f", literal]).run().ok().selected(1);
        s.assert_gone(&[literal]);
        s.assert_exists(&[other]);
        s.nuke([format!("--restore={literal}")]).run().ok();
        s.assert_exists(&[literal]);
    }
}

#[test]
fn glob_characters_in_directories_found_by_a_glob() {
    let s = Sandbox::new();
    s.files(&["[x]/a*", "[x]/abc", "x/abc"]);
    s.nuke(["-rf", "?x?"]).run().ok();
    s.assert_gone(&["[x]"]);
    s.assert_exists(&["x/abc"]);
}

#[test]
fn unusual_names_survive_the_round_trip() {
    for name in [
        "with space",
        " leading and trailing ",
        "new\nline",
        "tab\tand\r",
        "quote\"s and 'more'",
        "back\\slash",
        "$(touch owned)",
        "~tilde",
        "naïve-文件-🗑",
        "-rf",
        "--force",
        "...",
    ] {
        let s = Sandbox::new();
        s.files(&[name, "bystander"]);
        s.nuke(["-f", "--", name]).run().ok().selected(1);
        s.assert_gone(&[name]);
        s.assert_exists(&["bystander"]);
        s.nuke(["--show-trash"])
            .run()
            .ok()
            .out("Trash contents (1 items");
        s.nuke([format!("--restore={name}")]).run().ok();
        assert_eq!(fs::read_to_string(s.path(name)).unwrap(), name);
        assert_eq!(s.trashed(), 0);
    }
}

#[test]
fn literal_tilde_is_not_the_home_directory() {
    let s = Sandbox::new();
    fs::write(s.home.join("document"), "x").unwrap();
    s.nuke(["-rf", "~"]).run().ok().err("~");
    s.files(&["~"]);
    s.nuke(["-rf", "~"]).run().ok().selected(1);
    s.assert_gone(&["~"]);
    assert!(s.home.join("document").exists());
    s.nuke([format!("--restore={}", s.path("~").display())])
        .run()
        .ok();
    s.assert_exists(&["~"]);
}

#[test]
fn leading_dash_through_a_path() {
    let s = Sandbox::new();
    s.files(&["-i"]);
    s.nuke(["-f", "./-i"]).run().ok();
    s.assert_gone(&["-i"]);
}

#[test]
fn longest_possible_name() {
    let s = Sandbox::new();
    // Any prefix or suffix the trash adds would push this over NAME_MAX.
    let name = "n".repeat(255);
    s.files(&[&name]);
    s.nuke(["-f", &name]).run().ok();
    s.assert_gone(&[&name]);
    assert_eq!(s.trashed(), 1);
    s.nuke([format!("--restore={name}")]).run().ok();
    s.assert_exists(&[&name]);
}

// macOS file systems refuse such names.
#[cfg(target_os = "linux")]
#[test]
fn non_utf8_names() {
    let name = OsStr::from_bytes(b"bad-\xff\xfe-name");
    let s = Sandbox::new();
    s.file(name, "content");
    s.nuke([OsStr::new("-vf"), name]).run().ok().selected(1);
    assert!(!exists(&s.path(name)));
    s.nuke(["--show-trash"])
        .run()
        .ok()
        .out("Trash contents (1 items");
    let mut restore = OsString::from("--restore=");
    restore.push(name);
    s.nuke([restore]).run().ok();
    assert_eq!(fs::read(s.path(name)).unwrap(), b"content");

    // Inside a directory that is moved as a whole.
    let inner = Path::new("d").join(name);
    s.file(&inner, "inner");
    let before = snapshot(&s.path("d"));
    s.nuke(["-rf", "d"]).run().ok();
    s.nuke(["--restore=d"]).run().ok();
    assert_eq!(before, snapshot(&s.path("d")));

    // And picked one by one through a filter.
    s.nuke(["-rf", "--include=bad*", "d"]).run().ok();
    assert!(!exists(&s.path(&inner)));
    s.assert_exists(&["d"]);
}

// ---------------------------------------------------------------------------
// Symlinks
// ---------------------------------------------------------------------------

#[test]
fn symlinks_are_removed_but_never_followed() {
    for mode in [&["-rf"][..], &["-rf", "--shred"]] {
        for target in ["file-link", "dir-link", "dangling", "dir-link/", "d"] {
            let s = Sandbox::new();
            s.files(&["real/a.txt", "real/sub/b.txt", "d/own"]);
            symlink("real/a.txt", s.path("file-link")).unwrap();
            symlink("real", s.path("dir-link")).unwrap();
            symlink("nowhere", s.path("dangling")).unwrap();
            symlink(s.path("real"), s.path("d/dir-link")).unwrap();
            symlink(s.path("real/a.txt"), s.path("d/file-link")).unwrap();
            let before = snapshot(&s.path("real"));

            let out = s.nuke(mode.iter().copied().chain([target])).run();
            assert_eq!(before, snapshot(&s.path("real")), "{out}");
            // What `link/` means is not laid down, only that it is harmless.
            if target != "dir-link/" {
                out.ok();
                s.assert_gone(&[target]);
            }
        }
    }
}

#[test]
fn symlink_to_a_directory_needs_no_recursive() {
    let s = Sandbox::new();
    s.files(&["real/a.txt"]);
    symlink("real", s.path("link")).unwrap();
    s.nuke(["-f", "link"]).run().ok().selected(1);
    s.assert_gone(&["link"]);
    s.assert_exists(&["real/a.txt"]);
}

#[test]
fn symlinks_are_restored_as_symlinks() {
    let s = Sandbox::new();
    s.files(&["real.txt"]);
    for (link, target) in [("link", "real.txt"), ("dangling", "no/such/thing")] {
        symlink(target, s.path(link)).unwrap();
        s.nuke(["-f", link]).run().ok();
        s.assert_gone(&[link]);
        // A dangling link in the trash is still an entry.
        s.nuke(["--show-trash"]).run().ok().out("1 items").out(link);
        s.nuke([format!("--restore={link}")]).run().ok();
        assert_eq!(fs::read_link(s.path(link)).unwrap(), Path::new(target));
    }
}

// ---------------------------------------------------------------------------
// Shred and NUKE_NO_TRASH
// ---------------------------------------------------------------------------

#[test]
fn shred_overwrites_and_bypasses_the_trash() {
    let s = Sandbox::new();
    let secret = vec![b'S'; 200_000];
    s.file("secret", &secret);
    s.file("empty", "");
    // A second name for the same data shows what became of it.
    fs::hard_link(s.path("secret"), s.base.join("witness")).unwrap();
    s.nuke(["-f", "--shred", "secret", "empty"]).run().ok();
    s.assert_gone(&["secret", "empty"]);
    let left = fs::read(s.base.join("witness")).unwrap();
    assert!(
        !left.windows(64).any(|w| w == &secret[..64]),
        "the data was not overwritten"
    );
    assert_eq!(s.trashed(), 0);
    s.nuke(["--show-trash"]).run().ok().out("Trash is empty.");
}

#[test]
fn shred_directory() {
    let s = Sandbox::new();
    varied_tree(&s, "d");
    s.nuke(["-rf", "--no-countdown", "--shred", "d"]).run().ok();
    s.assert_gone(&["d"]);
    assert_eq!(s.trashed(), 0);
}

#[test]
fn no_trash_variable_deletes_permanently() {
    let s = Sandbox::new();
    varied_tree(&s, "d");
    s.files(&["a", "keep"]);
    s.nuke(["-rf", "--no-countdown", "d", "a"])
        .env("NUKE_NO_TRASH", "1")
        .run()
        .ok();
    s.assert_gone(&["d", "a"]);
    s.assert_exists(&["keep"]);
    assert_eq!(s.trashed(), 0);

    s.files(&["f/a.txt", "f/b.cfg"]);
    s.nuke(["-rf", "--exclude=*.cfg", "f"])
        .env("NUKE_NO_TRASH", "1")
        .run()
        .ok();
    s.assert_gone(&["f/a.txt"]);
    s.assert_exists(&["f/b.cfg"]);

    // Only "1" switches it on.
    s.files(&["a"]);
    s.nuke(["-f", "a"]).env("NUKE_NO_TRASH", "0").run().ok();
    assert_eq!(s.trashed(), 1);
}

// ---------------------------------------------------------------------------
// Trash: show, restore
// ---------------------------------------------------------------------------

#[test]
fn show_trash() {
    let s = Sandbox::new();
    s.nuke(["--show-trash"]).run().ok().out("Trash is empty.");
    s.file("a.txt", vec![0; 1024]);
    s.file("d/x", vec![0; 1000]);
    s.file("d/sub/y", vec![0; 1048]);
    s.nuke(["-rf", "a.txt", "d"]).run().ok();
    // A directory counts with everything in it.
    s.nuke(["--show-trash"])
        .run()
        .ok()
        .out("Trash contents (2 items, 3.00 KB):")
        .out(s.path("a.txt").to_str().unwrap())
        .out(s.path("d").to_str().unwrap())
        .out("2.00 KB");
}

#[test]
fn trash_is_private() {
    let s = Sandbox::new();
    s.files(&["a"]);
    s.nuke(["-f", "a"]).run().ok();
    let mode = s.trash().metadata().unwrap().mode();
    assert_eq!(mode & 0o777, 0o700, "{mode:o}");
}

#[test]
fn restore_file() {
    let s = Sandbox::new();
    s.files(&["sub/a.txt"]);
    let original = s.path("sub/a.txt");
    for query in ["a.txt", "sub/a.txt", original.to_str().unwrap()] {
        s.nuke(["-f", "sub/a.txt"]).run().ok();
        s.assert_gone(&["sub/a.txt"]);
        s.nuke([format!("--restore={query}")])
            .run()
            .ok()
            .out(format!("Restored: {}", original.display()));
        assert_eq!(fs::read_to_string(&original).unwrap(), "sub/a.txt");
        assert_eq!(s.trashed(), 0);
    }
}

#[test]
fn restore_recreates_missing_parents() {
    let s = Sandbox::new();
    s.files(&["x/y/a.txt"]);
    s.nuke(["-f", "x/y/a.txt"]).run().ok();
    fs::remove_dir_all(s.path("x")).unwrap();
    s.nuke(["--restore", "a.txt"]).run().ok();
    s.assert_exists(&["x/y/a.txt"]);
}

#[test]
fn restore_directory_with_contents_modes_and_links() {
    let s = Sandbox::new();
    let dir = varied_tree(&s, "project");
    chmod(&dir, 0o750);
    let before = snapshot(&dir);
    s.nuke(["-rf", "--no-countdown", "project"]).run().ok();
    s.assert_gone(&["project"]);
    s.nuke(["--restore=project"]).run().ok();
    assert_eq!(before, snapshot(&dir));
    assert_eq!(s.trashed(), 0);
}

/// Trash and target on different file systems, where rename(2) fails.
#[cfg(target_os = "linux")]
#[test]
fn round_trip_across_devices() {
    let s = Sandbox::new();
    let Ok(other) = tempfile::tempdir_in("/dev/shm") else {
        return;
    };
    if other.path().metadata().unwrap().dev() == s.work.metadata().unwrap().dev() {
        return;
    }
    let dir = varied_tree(&s, "project");
    let before = snapshot(&dir);
    s.nuke(["-rf", "--no-countdown", "project"])
        .env("HOME", other.path())
        .run()
        .ok();
    s.assert_gone(&["project"]);
    let moved: Vec<_> = fs::read_dir(other.path().join(".nuke-trash/files"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(moved.len(), 1);
    assert_eq!(before, snapshot(&moved[0]));
    s.nuke(["--restore=project"])
        .env("HOME", other.path())
        .run()
        .ok();
    assert_eq!(before, snapshot(&dir));
    s.nuke(["--show-trash"])
        .env("HOME", other.path())
        .run()
        .ok()
        .out("Trash is empty.");
}

#[test]
fn restore_single_file_out_of_a_directory() {
    let s = Sandbox::new();
    s.files(&["d/a.txt", "d/sub/b.txt", "d/sub/c.txt"]);
    s.nuke(["-rf", "--no-countdown", "d"]).run().ok();
    s.nuke(["--restore=b.txt"])
        .run()
        .ok()
        .out(format!("Restored: {}", s.path("d/sub/b.txt").display()));
    assert_eq!(
        fs::read_to_string(s.path("d/sub/b.txt")).unwrap(),
        "d/sub/b.txt"
    );
    s.assert_gone(&["d/a.txt", "d/sub/c.txt"]);

    // The rest is still there.
    let c = format!("--restore={}", s.path("d/sub/c.txt").display());
    s.nuke([c]).run().ok();
    s.assert_exists(&["d/sub/c.txt"]);
    s.nuke(["--show-trash"]).run().ok().out("1 items");
    s.nuke(["--restore=a.txt"]).run().ok();
    s.assert_exists(&["d/a.txt"]);
}

#[test]
fn restore_prefers_the_latest_version() {
    let s = Sandbox::new();
    for version in ["one", "two", "three"] {
        s.file("a.txt", version);
        s.nuke(["-f", "a.txt"]).run().ok();
    }
    for version in ["three", "two", "one"] {
        s.nuke(["--restore=a.txt"]).run().ok();
        assert_eq!(fs::read_to_string(s.path("a.txt")).unwrap(), version);
        fs::remove_file(s.path("a.txt")).unwrap();
    }
    s.nuke(["--restore=a.txt"]).run().code(1);
}

#[test]
fn ambiguous_restore_lists_the_candidates() {
    let s = Sandbox::new();
    s.files(&["x/a.txt", "y/a.txt"]);
    s.nuke(["-f", "x/a.txt", "y/a.txt"]).run().ok();
    let (x, y) = (s.path("x/a.txt"), s.path("y/a.txt"));
    s.nuke(["--restore=a.txt"])
        .run()
        .code(1)
        .err(x.to_str().unwrap())
        .err(y.to_str().unwrap());
    s.assert_gone(&["x/a.txt", "y/a.txt"]);
    assert_eq!(s.trashed(), 2);

    s.nuke(["--restore=y/a.txt"]).run().ok();
    s.assert_exists(&["y/a.txt"]);
    s.assert_gone(&["x/a.txt"]);
    s.nuke([format!("--restore={}", x.display())]).run().ok();
    s.assert_exists(&["x/a.txt"]);
}

#[test]
fn exact_name_beats_a_partial_match() {
    let s = Sandbox::new();
    s.files(&["a.txt", "data.txt", "notes/other"]);
    s.nuke(["-rf", "a.txt", "data.txt", "notes"]).run().ok();
    s.nuke(["--restore=a.txt"]).run().ok();
    s.assert_exists(&["a.txt"]);
    s.assert_gone(&["data.txt"]);
    // The directory itself, not one of the paths below it.
    s.nuke(["--restore=notes"]).run().ok();
    s.assert_exists(&["notes/other"]);
    assert_eq!(s.trashed(), 1);
}

#[test]
fn restore_never_overwrites() {
    let s = Sandbox::new();
    s.file("a.txt", "old");
    s.nuke(["-f", "a.txt"]).run().ok();
    s.file("a.txt", "new");
    s.nuke(["--restore=a.txt"]).run().code(1).err("a.txt");
    assert_eq!(fs::read_to_string(s.path("a.txt")).unwrap(), "new");
    assert_eq!(s.trashed(), 1);

    // A dangling symlink occupies the name as well.
    fs::remove_file(s.path("a.txt")).unwrap();
    symlink("nowhere", s.path("a.txt")).unwrap();
    s.nuke(["--restore=a.txt"]).run().code(1);
    assert!(s.path("a.txt").is_symlink());
    assert_eq!(s.trashed(), 1);

    fs::remove_file(s.path("a.txt")).unwrap();
    s.nuke(["--restore=a.txt"]).run().ok();
    assert_eq!(fs::read_to_string(s.path("a.txt")).unwrap(), "old");

    // Nor does it merge into a directory.
    s.files(&["d/one"]);
    s.nuke(["-rf", "d"]).run().ok();
    s.files(&["d/two"]);
    s.nuke(["--restore=d"]).run().code(1);
    s.assert_gone(&["d/one"]);
    assert_eq!(s.trashed(), 1);
}

#[test]
fn restore_of_something_unknown_fails() {
    let s = Sandbox::new();
    s.nuke(["--restore=ghost"]).run().code(1).err("ghost");
    s.files(&["a.txt"]);
    s.nuke(["-f", "a.txt"]).run().ok();
    let out = s.nuke(["--restore=ghost"]).run();
    out.code(1).err("ghost").without("Restored");
    assert_eq!(s.trashed(), 1);
}

#[test]
fn trash_of_the_go_releases_is_readable() {
    let s = Sandbox::new();
    s.plant(
        "1705332645123456789_notes.txt",
        b"from go",
        &s.path("old/notes.txt"),
        "2024-01-15T10:30:45.123456789-05:00",
    );
    s.plant(
        "1705332645123456790_plain.txt",
        b"utc",
        &s.path("plain.txt"),
        "2024-01-15T15:30:45Z",
    );
    let dir = s.trash().join("files/1705332645123456791_tree");
    fs::create_dir_all(dir.join("sub")).unwrap();
    fs::write(dir.join("sub/leaf"), "leaf").unwrap();
    s.plant_meta(
        "1705332645123456791_tree",
        &dir,
        &s.path("tree"),
        "2024-01-15T10:30:45.5+05:30",
        4096,
        true,
    );

    s.nuke(["--show-trash"])
        .run()
        .ok()
        .out("Trash contents (3 items")
        .out(s.path("old/notes.txt").to_str().unwrap())
        .out("2024-01-15");
    for (query, file, content) in [
        ("notes.txt", "old/notes.txt", "from go"),
        ("plain.txt", "plain.txt", "utc"),
        ("tree", "tree/sub/leaf", "leaf"),
    ] {
        s.nuke([format!("--restore={query}")]).run().ok();
        assert_eq!(fs::read_to_string(s.path(file)).unwrap(), content);
    }
    assert_eq!(s.trashed(), 0);
}

#[test]
fn metadata_keeps_the_go_format() {
    let s = Sandbox::new();
    s.files(&["a.txt"]);
    s.nuke(["-f", "a.txt"]).run().ok();
    let meta = fs::read_dir(s.trash().join("meta"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(meta.path().extension(), Some(OsStr::new("json")));
    let json = fs::read_to_string(meta.path()).unwrap();
    for key in [
        "original_path",
        "trash_path",
        "deleted_at",
        "size",
        "is_dir",
    ] {
        assert!(json.contains(&format!("\"{key}\"")), "no {key} in {json}");
    }
    assert!(json.contains(s.path("a.txt").to_str().unwrap()), "{json}");
}

#[test]
fn broken_metadata_does_not_hide_the_rest() {
    let s = Sandbox::new();
    s.files(&["a.txt"]);
    s.nuke(["-f", "a.txt"]).run().ok();
    let meta = s.trash().join("meta");
    fs::write(meta.join("1_bad.json"), "{ not json").unwrap();
    fs::write(meta.join("2_empty.json"), "").unwrap();
    s.nuke(["--show-trash"])
        .run()
        .out(s.path("a.txt").to_str().unwrap());
    s.nuke(["--restore=a.txt"]).run().ok();
    s.assert_exists(&["a.txt"]);
}

// ---------------------------------------------------------------------------
// Trash: empty, cleanup
// ---------------------------------------------------------------------------

#[test]
fn empty_trash_asks_first() {
    let s = Sandbox::new();
    s.nuke(["--empty-trash"])
        .run()
        .ok()
        .out("Trash is already empty.");
    s.files(&["a", "d/b"]);
    s.nuke(["-rf", "a", "d"]).run().ok();
    for input in ["n\n", "\n", ""] {
        s.nuke(["--empty-trash"])
            .stdin(input)
            .run()
            .ok()
            .out("Operation cancelled.");
        assert_eq!(s.trashed(), 2);
    }
    s.nuke(["--empty-trash"])
        .stdin("y\n")
        .run()
        .ok()
        .out("Trash emptied successfully.");
    assert_eq!(s.trashed(), 0);
    s.nuke(["--show-trash"]).run().ok().out("Trash is empty.");
}

#[test]
fn empty_trash_with_force() {
    let s = Sandbox::new();
    s.files(&["a"]);
    s.nuke(["-f", "a"]).run().ok();
    // Data that lost its metadata is emptied as well.
    fs::write(s.trash().join("files/123_orphan"), "x").unwrap();
    s.nuke(["--empty-trash", "-f"])
        .run()
        .ok()
        .out("Trash emptied successfully.")
        .without("[y/N]");
    assert_eq!(s.trashed(), 0);
    // And it can be used again.
    s.files(&["b"]);
    s.nuke(["-f", "b"]).run().ok();
    assert_eq!(s.trashed(), 1);
}

#[test]
fn cleanup_by_age() {
    let s = Sandbox::new();
    s.nuke(["--cleanup-trash"])
        .run()
        .ok()
        .out("Trash is within limits. No cleanup needed.");
    let original = s.path("x");
    s.plant("1_old", b"old", &original, "2020-05-01T12:00:00.5+02:00");
    s.files(&["fresh"]);
    s.nuke(["-f", "fresh"]).run().ok();
    s.nuke(["--cleanup-trash"])
        .run()
        .ok()
        .out("Cleanup complete:")
        .without("[y/N]");
    assert!(!s.trash().join("files/1_old").exists());
    assert_eq!(s.trashed(), 1);
    s.nuke(["--cleanup-trash"])
        .run()
        .ok()
        .out("Trash is within limits. No cleanup needed.");
}

#[test]
fn cleanup_honours_the_configured_retention() {
    let s = Sandbox::new();
    s.config("trash_retention_days: 36500\n");
    s.plant("1_old", b"old", &s.path("x"), "2020-05-01T12:00:00Z");
    s.nuke(["--cleanup-trash"]).run().ok().out("within limits");
    assert_eq!(s.trashed(), 1);

    s.config("trash_retention_days: 0\n");
    s.files(&["fresh"]);
    s.nuke(["-f", "fresh"]).run().ok();
    s.nuke(["--cleanup-trash"])
        .run()
        .ok()
        .out("Cleanup complete:");
    assert_eq!(s.trashed(), 0);
}

#[test]
fn cleanup_honours_the_configured_size() {
    let s = Sandbox::new();
    s.config("trash_max_size_mb: 1\n");
    for name in ["first", "second", "third"] {
        s.file(name, vec![0; 600 * 1024]);
        s.nuke(["-f", name]).run().ok();
        thread::sleep(Duration::from_millis(20));
    }
    s.nuke(["--cleanup-trash"])
        .run()
        .ok()
        .out("Cleanup complete:");
    // The oldest go first, and only as many as necessary.
    assert_eq!(s.trashed(), 1);
    s.nuke(["--restore=third"]).run().ok();
}

#[test]
fn cleanup_can_be_switched_off() {
    let s = Sandbox::new();
    s.config("auto_cleanup_enabled: false\n");
    s.plant("1_old", b"old", &s.path("x"), "2020-05-01T12:00:00Z");
    let out = s.nuke(["--cleanup-trash"]).run();
    out.ok().without("Cleanup complete:");
    assert!(!out.all().trim().is_empty(), "should say why\n{out}");
    assert_eq!(s.trashed(), 1);
    s.nuke(["--cleanup-trash", "-f"]).run().ok();
    assert_eq!(s.trashed(), 0);
}

#[test]
fn metadata_pointing_outside_the_trash_is_harmless() {
    let s = Sandbox::new();
    let precious = s.file("precious", "keep me");
    for args in [&["--cleanup-trash"][..], &["--empty-trash", "-f"]] {
        s.plant_meta(
            "1_evil",
            &precious,
            &s.path("x"),
            "2020-05-01T12:00:00Z",
            7,
            false,
        );
        s.nuke(args).run();
        s.assert_exists(&["precious"]);
    }
}

#[test]
fn trash_cannot_be_deleted_as_a_target() {
    let s = Sandbox::new();
    s.files(&["a"]);
    s.nuke(["-f", "a"]).run().ok();
    let trash = s.trash();
    symlink(&trash, s.path("alias")).unwrap();
    let inside = fs::read_dir(trash.join("files"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    for target in [
        trash.clone(),
        trash.join("files"),
        inside,
        s.path("alias/files"),
    ] {
        for flag in ["-rf", "-rfi"] {
            s.nuke([OsStr::new(flag), target.as_os_str()])
                .stdin("a\n")
                .run()
                .code(1)
                .err("--empty-trash");
            assert_eq!(s.trashed(), 1);
        }
        s.nuke([OsStr::new("-rf"), OsStr::new("--shred"), target.as_os_str()])
            .run()
            .code(1);
        assert_eq!(s.trashed(), 1);
    }
    // A link to the trash is only a link.
    s.nuke(["-f", "alias"]).run().ok();
    s.nuke(["--restore=a"]).run().ok();
    s.assert_exists(&["a"]);
}

#[test]
fn scanning_skips_the_trash() {
    let s = Sandbox::new();
    s.files(&["a"]);
    s.nuke(["-f", "a"]).run().ok();
    fs::write(s.home.join("document"), "x").unwrap();
    // Emptying one's home may well count as dangerous.
    s.nuke([OsStr::new("-rf"), s.home.as_os_str()])
        .stdin(&format!("{SURE}\n"))
        .run();
    assert!(!s.home.join("document").exists());
    s.nuke(["--restore=a"]).run().ok();
    s.nuke(["--restore=document"]).run().ok();
    assert!(s.home.join("document").exists());
}

// ---------------------------------------------------------------------------
// Protected paths and configuration
// ---------------------------------------------------------------------------

/// Asserts that nothing happens to `target` without `--force`.
#[track_caller]
fn assert_protected(s: &Sandbox, target: &Path) {
    let before = snapshot(&s.base);
    let out = s
        .nuke([
            OsStr::new("-r"),
            OsStr::new("--no-countdown"),
            target.as_os_str(),
        ])
        .stdin("y\ny\ny\n")
        .run();
    out.code(1)
        .err(format!("Skipping protected path: {}", target.display()));
    assert!(before == snapshot(&s.base), "something changed\n{out}");
}

#[test]
fn default_protected_paths_in_the_home() {
    let s = Sandbox::new();
    for name in [".ssh/id_rsa", ".gnupg/keys/private", ".config/app/settings"] {
        let path = s.home.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "precious").unwrap();
    }
    assert_protected(&s, &s.home.join(".ssh"));
    assert_protected(&s, &s.home.join(".ssh/id_rsa"));
    assert_protected(&s, &s.home.join(".gnupg/keys/private"));
    assert_protected(&s, &s.home.join(".config"));
}

#[test]
fn home_and_its_parents_are_protected() {
    let s = Sandbox::new();
    fs::create_dir(s.home.join(".ssh")).unwrap();
    fs::write(s.home.join("document"), "x").unwrap();
    assert_protected(&s, &s.home);
    assert_protected(&s, &s.base);
}

#[test]
fn git_directory_is_protected_with_its_contents() {
    let s = Sandbox::new();
    s.files(&["repo/.git/config", "repo/src.rs", "repo/.gitignore"]);
    assert_protected(&s, &s.path("repo/.git"));
    assert_protected(&s, &s.path("repo/.git/config"));
    s.nuke(["repo/.gitignore", "repo/src.rs"])
        .stdin("y\n")
        .run()
        .ok();
    s.assert_gone(&["repo/.gitignore", "repo/src.rs"]);
}

#[test]
fn protection_sees_through_symlinked_parents() {
    let s = Sandbox::new();
    fs::create_dir(s.home.join(".ssh")).unwrap();
    fs::write(s.home.join(".ssh/id_rsa"), "key").unwrap();
    symlink(&s.home, s.path("alias")).unwrap();
    let out = s.nuke(["alias/.ssh/id_rsa"]).stdin("y\n").run();
    out.code(1).err("Skipping protected path:");
    assert!(s.home.join(".ssh/id_rsa").exists());
}

#[test]
fn system_paths_are_protected() {
    let s = Sandbox::new();
    // --dry-run because nothing may ever go wrong here.
    for path in ["/", "/etc", "/etc/passwd", "/usr", "/usr/bin", "/var"] {
        s.nuke(["--dry-run", "-r", path])
            .run()
            .code(1)
            .err("Skipping protected path:")
            .without("DRY RUN - ");
    }
}

#[test]
fn custom_protected_paths() {
    let s = Sandbox::new();
    s.config(&format!(
        "protected_paths:\n  - \"~/thesis\"\n  - '{}'\n  - \"*.critical\"\n",
        s.path("vault").display()
    ));
    fs::create_dir(s.home.join("thesis")).unwrap();
    fs::write(s.home.join("thesis/main.tex"), "x").unwrap();
    s.files(&[
        "vault/gold",
        "db.critical",
        "deep/er/x.critical",
        "dir.critical/inner",
        "vaulted",
        "critical",
    ]);
    assert_protected(&s, &s.home.join("thesis"));
    assert_protected(&s, &s.home.join("thesis/main.tex"));
    assert_protected(&s, &s.path("vault"));
    assert_protected(&s, &s.path("vault/gold"));
    assert_protected(&s, &s.path("db.critical"));
    assert_protected(&s, &s.path("deep/er/x.critical"));
    assert_protected(&s, &s.path("dir.critical/inner"));
    // The work directory contains the vault.
    assert_protected(&s, &s.work);
    // The defaults still apply.
    fs::create_dir(s.home.join(".ssh")).unwrap();
    assert_protected(&s, &s.home.join(".ssh"));

    s.nuke(["vaulted", "critical"]).stdin("y\n").run().ok();
    s.assert_gone(&["vaulted", "critical"]);
}

#[test]
fn protected_target_does_not_stop_the_others() {
    let s = Sandbox::new();
    s.config("protected_paths: ['*.critical']\n");
    s.files(&["a.critical", "b.txt"]);
    s.nuke(["a.critical", "b.txt"])
        .stdin("y\n")
        .run()
        .code(1)
        .selected(1)
        .err("Skipping protected path:");
    s.assert_exists(&["a.critical"]);
    s.assert_gone(&["b.txt"]);
}

#[test]
fn force_bypasses_protection() {
    let s = Sandbox::new();
    s.config("protected_paths: ['*.critical']\n");
    s.files(&["a.critical", "repo/.git/config"]);
    s.nuke(["-rf", "a.critical", "repo/.git"]).run().ok();
    s.assert_gone(&["a.critical", "repo/.git"]);
}

#[test]
fn invalid_configuration_is_an_error() {
    for yaml in [
        "protected_paths: [unclosed\n",
        "protected_paths: 5\n",
        "protected_path: ['typo']\n",
        "trash_retention_days: soon\n",
        "trash_retention_days: -1\n",
        "trash_max_size_mb: -5\n",
        "auto_cleanup_enabled: 12\n",
        "protected_paths: ['[']\n",
        "just a string\n",
    ] {
        let s = Sandbox::new();
        s.config(yaml);
        s.files(&["a.txt"]);
        let old = s.plant("1_old", b"old", &s.path("x"), "2020-05-01T12:00:00Z");
        let out = s.nuke(["a.txt"]).stdin("y\n").run();
        out.code(1);
        assert!(out.stderr.contains("config"), "{yaml:?}\n{out}");
        s.assert_exists(&["a.txt"]);
        s.nuke(["--cleanup-trash"]).run().code(1);
        assert!(old.exists(), "{yaml:?}");
        // Help must work regardless.
        s.nuke(["--help"]).run().ok();
    }
}

#[test]
fn configuration_keys_are_optional() {
    for yaml in [
        "",
        "# only a comment\n",
        "protected_paths:\n",
        "protected_paths:\ntrash_retention_days:\ntrash_max_size_mb: null\nauto_cleanup_enabled: ~\n",
        "protected_paths: []\ntrash_retention_days: 30\ntrash_max_size_mb: 5000\n",
        include_str!("../config.example.yaml"),
    ] {
        let s = Sandbox::new();
        s.config(yaml);
        s.files(&["a.txt"]);
        s.nuke(["a.txt"]).stdin("y\n").run().ok();
        s.assert_gone(&["a.txt"]);
        s.nuke(["--cleanup-trash"]).run().ok();
        assert_eq!(s.trashed(), 1, "{yaml:?}");
    }
}

// ---------------------------------------------------------------------------
// Scale and concurrency
// ---------------------------------------------------------------------------

fn wide_tree(s: &Sandbox, dirs: usize, files: usize) {
    for d in 0..dirs {
        for f in 0..files {
            s.file(format!("wide/{d}/{f}.txt"), "x");
        }
        s.file(format!("wide/{d}/keep.cfg"), "k");
    }
}

#[test]
fn wide_tree_as_a_whole() {
    let s = Sandbox::new();
    wide_tree(&s, 50, 99);
    // 50 * 100 files, 50 directories and the root.
    s.nuke(["-rf", "--no-countdown", "wide"])
        .run()
        .ok()
        .selected(5051);
    s.assert_gone(&["wide"]);
    assert_eq!(s.trashed(), 1);
    s.nuke(["--restore=wide"]).run().ok();
    s.assert_exists(&["wide/0/0.txt", "wide/49/98.txt", "wide/49/keep.cfg"]);

    s.nuke(["-rf", "--no-countdown", "wide"])
        .env("NUKE_NO_TRASH", "1")
        .run()
        .ok()
        .out("Successfully processed: 5051 files");
    s.assert_gone(&["wide"]);
}

#[test]
fn wide_tree_file_by_file() {
    let s = Sandbox::new();
    // The same base names over and over, moved by many threads at once.
    wide_tree(&s, 60, 50);
    s.nuke([
        "-rf",
        "--no-countdown",
        "--workers=32",
        "--exclude=*.cfg",
        "wide",
    ])
    .run()
    .ok()
    .selected(3000)
    .out("Successfully processed: 3000 files");
    assert_eq!(s.trashed(), 3000);
    for d in 0..60 {
        let left = fs::read_dir(s.path(format!("wide/{d}"))).unwrap().count();
        assert_eq!(left, 1);
    }
    let query = format!("--restore={}", s.path("wide/59/49.txt").display());
    s.nuke([query]).run().ok();
    s.assert_exists(&["wide/59/49.txt"]);
}

#[test]
fn deep_tree() {
    // Two bytes per level; macOS limits a whole path to 1024.
    let depth = if cfg!(target_os = "macos") { 400 } else { 800 };
    for mode in [
        &["-rf"][..],
        &["-rf", "--shred"],
        &["-rf", "--exclude=nothing"],
    ] {
        let s = Sandbox::new();
        let mut path = PathBuf::from("deep");
        path.extend(std::iter::repeat_n("n", depth));
        s.file(path.join("bottom"), "x");
        let args = mode.iter().copied().chain(["--no-countdown", "deep"]);
        s.nuke(args).run().ok().selected(depth + 2);
        s.assert_gone(&["deep"]);
    }
}

#[test]
fn processes_running_at_the_same_time() {
    let s = Sandbox::new();
    let mut children = Vec::new();
    for i in 0..12 {
        s.file(format!("{i}/same.txt"), i.to_string());
    }
    for i in 0..12 {
        let mut run = s.nuke(["-f", &format!("{i}/same.txt")]);
        let child = run.spawn();
        children.push((run, child));
    }
    for (run, child) in children {
        run.finish(child).ok();
    }
    assert_eq!(s.trashed(), 12);
    for i in 0..12 {
        let path = s.path(format!("{i}/same.txt"));
        s.nuke([format!("--restore={}", path.display())]).run().ok();
        assert_eq!(fs::read_to_string(path).unwrap(), i.to_string());
    }
}

// ---------------------------------------------------------------------------
// Output plumbing
// ---------------------------------------------------------------------------

#[test]
fn closed_stdout_does_not_panic() {
    let s = Sandbox::new();
    let names: Vec<String> = (0..300).map(|i| format!("file-{i}")).collect();
    for name in &names {
        s.file(format!("t/{name}"), "x");
        s.file(format!("d/{name}"), "x");
    }
    s.nuke([
        "-rf",
        "--no-countdown",
        "--exclude=zz",
        "--include=file*",
        "t",
    ])
    .run()
    .ok();
    for args in [
        &["--help"][..],
        &["--version"],
        &["--show-trash"],
        &["--dry-run", "-r", "d"],
        &["-rfv", "--no-countdown", "d"],
    ] {
        let mut run = s.nuke(args);
        let mut child = run.spawn();
        drop(child.stdout.take());
        // finish() checks for a panic message, this for its exit code.
        let out = run.finish(child);
        assert_ne!(out.code, Some(101), "{out}");
    }
}

#[test]
fn works_from_a_symlinked_directory() {
    let s = Sandbox::new();
    s.files(&["real/a.txt"]);
    symlink("real", s.path("link")).unwrap();
    s.nuke(["-f", "a.txt"]).cwd(&s.path("link")).run().ok();
    s.assert_gone(&["real/a.txt"]);
    s.nuke(["--restore=a.txt"]).run().ok();
    s.assert_exists(&["real/a.txt"]);
}

#[test]
fn configured_patterns_also_protect_inside_a_target() {
    let s = Sandbox::new();
    s.files(&[
        "p/a",
        "p/sub/x.critical",
        "p/vault.critical/deep/f",
        "p/.git/HEAD",
    ]);
    s.config("protected_paths:\n  - \"*.critical\"\n");
    let run = s.nuke(["-r", "-f", "--dry-run", "p"]).run();
    run.ok();
    assert!(!run.stderr.contains("Skipping"), "{}", run.stderr);

    let run = s.nuke(["-r", "--no-countdown", "p"]).stdin("y\n").run();
    assert_eq!(run.code, Some(1));
    assert_eq!(run.stderr.matches("Skipping protected path").count(), 2);
    s.assert_exists(&["p/sub/x.critical", "p/vault.critical/deep/f"]);
    // The built-in names only protect themselves as targets.
    s.assert_gone(&["p/a", "p/.git"]);
}

#[test]
fn a_symlinked_trash_survives_deleting_around_it() {
    let s = Sandbox::new();
    s.files(&["f"]);
    let real = s.path("elsewhere");
    fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, s.home.join(".nuke-trash")).unwrap();
    fs::write(s.home.join("note"), "").unwrap();
    s.nuke(["-f", "f"]).run().ok();
    let home = s.home.to_str().unwrap().to_owned();
    // Cancelled at the typed confirmation: only the plan matters here.
    let run = s.nuke(["-r", "-f", "--dry-run", &home]).run();
    run.ok();
    assert!(run.stdout.contains("/note ("), "{}", run.stdout);
    assert!(!run.stdout.contains(".nuke-trash"), "{}", run.stdout);
}

#[test]
fn a_filter_does_not_lift_the_protection_of_a_directory() {
    let s = Sandbox::new();
    s.files(&[
        "p/vault.critical/secret.txt",
        "p/a.txt",
        "p/other.critical/x.log",
    ]);
    s.config("protected_paths:\n  - \"*.critical\"\n");
    let run = s.nuke(["-r", "--include=*.txt", "p"]).stdin("y\n").run();
    run.code(1);
    s.assert_exists(&["p/vault.critical/secret.txt", "p/other.critical/x.log"]);
    s.assert_gone(&["p/a.txt"]);
    // Only what the filter would have taken is worth a warning.
    let skipped = run.stderr.matches("Skipping protected path").count();
    assert_eq!(skipped, 1, "{}", run.stderr);
}
