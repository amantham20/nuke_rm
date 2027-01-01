//! Embeds the git commit and its date so `nuke --version` can report them.
//! Release tarballs have no `.git`; `NUKE_COMMIT` / `NUKE_DATE` override, and
//! otherwise the values are simply left out.

use std::{env, path::Path, process::Command};

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    let text = String::from_utf8(out.stdout).ok()?.trim().to_owned();
    (out.status.success() && !text.is_empty()).then_some(text)
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    // Only ask git when this directory is the repository itself: a source
    // tarball unpacked inside some other checkout must not report its commit.
    let in_repo = Path::new(".git").exists();
    if in_repo {
        for name in ["HEAD", "logs/HEAD"] {
            if let Some(path) = git(&["rev-parse", "--git-path", name])
                && Path::new(&path).exists()
            {
                println!("cargo:rerun-if-changed={path}");
            }
        }
    }
    for (var, args) in [
        ("NUKE_COMMIT", ["show", "-s", "--format=%h"]),
        ("NUKE_DATE", ["show", "-s", "--format=%cI"]),
    ] {
        println!("cargo:rerun-if-env-changed={var}");
        let value = env::var(var)
            .ok()
            .or_else(|| in_repo.then(|| git(&args)).flatten());
        if let Some(value) = value {
            println!("cargo:rustc-env={var}={value}");
        }
    }
}
