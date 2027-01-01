//! Command-line interface.

use std::{ffi::OsStr, num::NonZeroUsize, path::PathBuf, time::Duration};

use clap::{ArgAction, Args, Parser};

use crate::{paths, units};

const AFTER_HELP: &str = "\
Examples:
  nuke file.txt                       Delete a single file
  nuke -r directory/                  Delete a directory and its contents
  nuke --dry-run *.log                Preview deletion of log files
  nuke -r --older-than=30d logs/      Delete logs older than 30 days
  nuke -r --size=+100M downloads/     Delete files larger than 100 MB
  nuke -r --exclude='*.cfg' config/   Delete everything except .cfg files
  nuke --shred secret.txt             Overwrite a sensitive file, then delete it
  nuke --restore=file.txt             Restore a file from the trash

Safety:
  Files go to ~/.nuke-trash unless --shred or NUKE_NO_TRASH=1 is used.
  System directories, ~/.ssh, ~/.gnupg, .git and node_modules are protected
  unless --force is given; add your own in ~/.config/nuke/config.yaml.
  Operations on more than 5 entries start after a 5-second countdown.

Environment:
  NUKE_NO_TRASH=1   Delete permanently instead of moving to the trash

Exit status:
  0  success, nothing to do, or cancelled at a prompt
  1  something was refused or could not be deleted
  2  invalid usage";

/// A safer, faster, and more user-friendly alternative to rm
#[derive(Debug, Parser)]
#[command(
    name = "nuke",
    disable_version_flag = true,
    args_override_self = true,
    after_help = AFTER_HELP,
    max_term_width = 100
)]
pub struct Cli {
    /// Files, directories or glob patterns to delete
    #[arg(value_name = "TARGETS")]
    pub targets: Vec<PathBuf>,

    /// Delete directories and their contents
    #[arg(short, long)]
    pub recursive: bool,

    /// Skip confirmation prompts and protected-path checks, tolerate missing targets
    #[arg(short, long)]
    pub force: bool,

    /// Ask about each file
    #[arg(short, long)]
    pub interactive: bool,

    /// Show detailed output
    #[arg(short, long)]
    pub verbose: bool,

    /// Show what would be deleted without deleting it
    #[arg(long)]
    pub dry_run: bool,

    /// Overwrite files before deleting them, bypassing the trash
    #[arg(long)]
    pub shred: bool,

    /// Skip the countdown before large deletions
    #[arg(long)]
    pub no_countdown: bool,

    /// Number of concurrent workers
    #[arg(long, value_name = "N", default_value = "8", value_parser = parse_workers)]
    pub workers: NonZeroUsize,

    /// Show version information
    #[arg(short = 'V', long)]
    pub version: bool,

    #[command(flatten)]
    pub action: Action,

    #[command(flatten)]
    pub filter: FilterArgs,
}

#[derive(Debug, Args)]
#[group(multiple = false, conflicts_with = "targets")]
#[command(next_help_heading = "Trash")]
pub struct Action {
    /// Show what is in the trash
    #[arg(long)]
    pub show_trash: bool,

    /// Restore a file or directory, by name or original path
    #[arg(long, value_name = "FILE")]
    pub restore: Option<PathBuf>,

    /// Apply the retention policy from the configuration
    #[arg(long)]
    pub cleanup_trash: bool,

    /// Permanently delete everything in the trash
    #[arg(long)]
    pub empty_trash: bool,
}

#[derive(Debug, Args)]
#[command(next_help_heading = "Filters")]
pub struct FilterArgs {
    /// Only files last modified longer ago than this (30d, 24h, 1w)
    #[arg(long, value_name = "AGE", value_parser = units::parse_duration)]
    pub older_than: Option<Duration>,

    /// Only files last modified more recently than this
    #[arg(long, value_name = "AGE", value_parser = units::parse_duration)]
    pub newer_than: Option<Duration>,

    /// Only files larger (+100M) or smaller (-1G) than this
    #[arg(long, value_name = "SIZE", allow_hyphen_values = true, value_parser = units::parse_size_filter)]
    pub size: Option<units::SizeFilter>,

    /// Keep files and directories matching this glob (repeatable)
    #[arg(long, value_name = "GLOB", action = ArgAction::Append, value_parser = paths::compile_glob)]
    pub exclude: Vec<glob::Pattern>,

    /// Only files matching this glob (repeatable)
    #[arg(long, value_name = "GLOB", action = ArgAction::Append, value_parser = paths::compile_glob)]
    pub include: Vec<glob::Pattern>,

    /// Only files whose path matches this regular expression
    #[arg(long, value_name = "REGEX", value_parser = regex::Regex::new)]
    pub regex: Option<regex::Regex>,
}

fn parse_workers(s: &str) -> Result<NonZeroUsize, String> {
    s.parse()
        .ok()
        .filter(|n: &NonZeroUsize| n.get() <= 1024)
        .ok_or_else(|| "expected a number from 1 to 1024".to_owned())
}

impl Cli {
    /// Parses the process arguments, exiting on `--help` and usage errors.
    pub fn from_env() -> Self {
        let args: Vec<_> = std::env::args_os().collect();
        // `nuke version` has always worked. Only as the sole argument, and
        // `nuke ./version` still deletes a file of that name.
        if args.len() == 2 && args[1] == OsStr::new("version") {
            return Self::parse_from(["nuke", "--version"]);
        }
        Self::parse_from(args)
    }
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("nuke").chain(args.iter().copied()))
    }

    #[test]
    fn definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn flags_combine_and_mix_with_targets() {
        let cli = parse(&["a", "-rfv", "b", "--", "-c"]).unwrap();
        assert!(cli.recursive && cli.force && cli.verbose);
        assert_eq!(cli.targets, ["a", "b", "-c"].map(PathBuf::from));
    }

    #[test]
    fn option_values_in_both_styles() {
        for args in [&["--size=-1G", "a"][..], &["--size", "-1G", "a"]] {
            let size = parse(args).unwrap().filter.size;
            assert_eq!(size, Some(units::SizeFilter::SmallerThan(1 << 30)));
        }
    }

    #[test]
    fn lists_accumulate_and_scalars_take_the_last_value() {
        let cli = parse(&["--exclude=a", "--exclude=b", "--workers=2", "--workers=3"]).unwrap();
        assert_eq!(cli.filter.exclude.len(), 2);
        assert_eq!(cli.workers.get(), 3);
    }

    #[test]
    fn rejects_bad_usage() {
        for args in [
            &["--nope"][..],
            &["--workers=0"],
            &["--workers=many"],
            &["--older-than=soon"],
            &["--size=big"],
            &["--exclude=[a"],
            &["--regex=("],
            &["--show-trash", "--empty-trash"],
            &["--empty-trash", "file"],
            &["--restore="],
            &[""],
        ] {
            assert!(parse(args).is_err(), "{args:?} was accepted");
        }
    }
}
