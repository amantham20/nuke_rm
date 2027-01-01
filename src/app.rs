//! Ties the pieces together: what `nuke` does for a given command line.

use std::{
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime},
};

use anyhow::{Context, Result, bail};
use jiff::{Timestamp, tz::TimeZone};

use crate::{
    cli::{Cli, FilterArgs},
    config::Config,
    delete::{self, Mode},
    filter::Filter,
    paths,
    scan::{Kind, Selection},
    trash::Trash,
    ui::{self, complain, say, show},
    units::format_size,
};

/// Deleting more entries than this is preceded by a countdown.
const COUNTDOWN_THRESHOLD: usize = 5;
const COUNTDOWN_SECONDS: u32 = 5;
/// Deleting more entries than this below a system directory is dangerous.
const SYSTEM_DIR_THRESHOLD: usize = 100;
/// Failures listed without `--verbose`.
const FAILURES_SHOWN: usize = 10;

/// Whether everything that was asked for went through.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Done,
    Incomplete,
}

impl Outcome {
    fn done_if(ok: bool) -> Self {
        if ok { Self::Done } else { Self::Incomplete }
    }
}

pub fn run(cli: &Cli) -> Result<Outcome> {
    let home = paths::home_dir();
    let home = home.as_deref();

    if cli.action.show_trash {
        show_trash(&open_trash(home)?, cli.verbose)?;
    } else if let Some(query) = &cli.action.restore {
        let restored = open_trash(home)?.restore(&restore_query(query, home)?)?;
        say!("✅ Restored: {}", show(&restored));
    } else if cli.action.cleanup_trash {
        cleanup_trash(home, cli.force)?;
    } else if cli.action.empty_trash {
        empty_trash(&open_trash(home)?, cli.force)?;
    } else {
        return delete_targets(cli, home);
    }
    Ok(Outcome::Done)
}

fn open_trash(home: Option<&Path>) -> Result<Trash> {
    let home = home.context("cannot locate the trash: no home directory (is $HOME set?)")?;
    Trash::open(&Trash::root_for(home))
}

// ---------------------------------------------------------------------------
// Deleting

fn delete_targets(cli: &Cli, home: Option<&Path>) -> Result<Outcome> {
    let config = Config::load(home)?;
    let filter = build_filter(&cli.filter)?;

    say!("🔍 Scanning targets...");
    let (targets, mut all_ok) = resolve_targets(cli, &config);
    let mut selection = Selection::default();
    let trash_root = home.map(Trash::root_for);
    for target in &targets {
        if let Err(e) = selection.add(target, cli.recursive, &filter, trash_root.as_deref()) {
            complain!("⚠️  Cannot delete {}: {e:#}", show(target));
            all_ok = false;
        }
    }
    for warning in &selection.warnings {
        complain!("⚠️  {warning}");
    }
    if !cli.force {
        for path in selection.protect(|path| config.protected.keeps(path)) {
            skip_protected(&path);
            all_ok = false;
        }
    }

    let count = selection.selected().count();
    if count == 0 {
        say!("✅ No files match the specified criteria.");
        return Ok(Outcome::done_if(all_ok));
    }
    print_summary(&selection, count, cli.verbose);

    let danger = find_danger(&cli.targets, &targets, count, home);
    if let Some(reason) = &danger {
        say!("\n⚠️  DANGEROUS OPERATION DETECTED!");
        say!("   Reason: {reason}");
    }

    if cli.dry_run {
        say!("\n📋 DRY RUN - The following would be deleted:");
        print_entries(&selection, "  ");
        say!("\n✅ Dry run complete. No files were modified.");
        return Ok(Outcome::done_if(all_ok));
    }

    if danger.is_some() {
        let answer = ui::ask("\n   To proceed, type 'yes I am sure': ");
        if answer.as_deref() != Some("yes I am sure") {
            bail!("dangerous operation not confirmed");
        }
    }

    if cli.interactive {
        if !choose_interactively(&mut selection) {
            say!("❌ Operation cancelled.");
            return Ok(Outcome::done_if(all_ok));
        }
        if selection.selected().next().is_none() {
            say!("✅ No files selected for deletion.");
            return Ok(Outcome::done_if(all_ok));
        }
    } else {
        if !cli.force && !ui::confirm("\n❓ Proceed with deletion? [y/N]: ") {
            say!("❌ Operation cancelled.");
            return Ok(Outcome::done_if(all_ok));
        }
        if count > COUNTDOWN_THRESHOLD && !cli.no_countdown {
            ui::countdown(COUNTDOWN_SECONDS);
        }
    }

    let deleted_all = perform_deletion(cli, home, &selection)?;
    Ok(Outcome::done_if(all_ok && deleted_all))
}

fn build_filter(args: &FilterArgs) -> Result<Filter> {
    let now = SystemTime::now();
    let cutoff = |age: Option<Duration>| {
        age.map(|age| now.checked_sub(age).context("age out of range"))
            .transpose()
    };
    Ok(Filter {
        modified_before: cutoff(args.older_than)?,
        modified_after: cutoff(args.newer_than)?,
        size: args.size,
        include: args.include.clone(),
        exclude: args.exclude.clone(),
        regex: args.regex.clone(),
    })
}

/// Turns the command-line targets into absolute paths, leaving out missing,
/// protected and redundant ones. Also returns whether none had to be refused.
fn resolve_targets(cli: &Cli, config: &Config) -> (Vec<PathBuf>, bool) {
    let mut found = Vec::new();
    let mut all_ok = true;

    for target in &cli.targets {
        let expanded = paths::expand_target(target)
            .and_then(|matches| matches.iter().map(|m| paths::absolute(m)).collect());
        let matches: Vec<PathBuf> = match expanded {
            Ok(matches) => matches,
            Err(e) => {
                complain!("⚠️  {}: {e:#}", show(target));
                all_ok = false;
                continue;
            }
        };
        if matches.is_empty() {
            complain!("⚠️  {}: no such file or directory", show(target));
            all_ok &= cli.force;
        }
        for path in matches {
            let protected = || {
                config.protected.covers(&path)
                    || config.protected.covers(&paths::resolve_parent(&path))
            };
            if !cli.force && protected() {
                skip_protected(&path);
                all_ok = false;
            } else {
                found.push(path);
            }
        }
    }

    (drop_redundant(found, cli.recursive), all_ok)
}

fn skip_protected(path: &Path) {
    complain!(
        "⚠️  Skipping protected path: {} (--force overrides this)",
        show(path)
    );
}

/// Removes duplicates and, when recursing, targets inside another target
/// directory: that scan finds them anyway.
fn drop_redundant(mut targets: Vec<PathBuf>, recursive: bool) -> Vec<PathBuf> {
    // Path order puts a directory right before everything below it.
    targets.sort();
    targets.dedup();
    if recursive {
        let mut dir: Option<PathBuf> = None;
        targets.retain(|t| {
            if dir.as_ref().is_some_and(|d| t.starts_with(d)) {
                return false;
            }
            // A symlink is not followed, so it covers nothing.
            if t.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                dir = Some(t.clone());
            }
            true
        });
    }
    targets
}

fn print_summary(selection: &Selection, count: usize, verbose: bool) {
    let dirs = selection.selected().filter(|e| e.kind == Kind::Dir).count();
    let size: u64 = selection.selected().map(|e| e.size).sum();

    say!("\n📊 Summary:");
    if dirs == 0 {
        say!("   Files to delete: {count}");
    } else {
        say!(
            "   Files to delete: {count} ({} files, {dirs} directories)",
            count - dirs
        );
    }
    say!("   Total size: {}", format_size(size));
    if verbose {
        say!("\n📁 Files:");
        print_entries(selection, "   ");
    }
}

fn print_entries(selection: &Selection, indent: &str) {
    for index in selection.deletion_order() {
        let entry = &selection.entries[index];
        if entry.kind == Kind::Dir {
            say!("{indent}{}/", show(&entry.path));
        } else {
            say!(
                "{indent}{} ({})",
                show(&entry.path),
                format_size(entry.size)
            );
        }
    }
}

/// Spots operations that deserve more than a `y`, whatever the flags.
fn find_danger(
    given: &[PathBuf],
    resolved: &[PathBuf],
    count: usize,
    home: Option<&Path>,
) -> Option<String> {
    if resolved.iter().any(|t| t == Path::new("/")) {
        return Some("Attempting to delete root directory (/)".into());
    }
    if let Some(t) = resolved
        .iter()
        .find(|t| home.is_some_and(|h| h.starts_with(t)))
    {
        return Some(format!(
            "Attempting to delete your home directory ({})",
            show(t)
        ));
    }
    if given
        .iter()
        .any(|t| ["*", "/*", "./*"].iter().any(|w| t.as_os_str() == *w))
    {
        return Some("Wildcard-only pattern detected".into());
    }
    if count > SYSTEM_DIR_THRESHOLD {
        for dir in ["/bin", "/sbin", "/usr", "/etc", "/var", "/lib", "/boot"] {
            if resolved.iter().any(|t| t.starts_with(dir)) {
                return Some(format!(
                    "Attempting to delete many files in system directory: {dir}"
                ));
            }
        }
    }
    None
}

/// Asks about every selected entry and deselects what is declined. Returns
/// false if the user backed out of the whole operation.
fn choose_interactively(selection: &mut Selection) -> bool {
    let order = selection.deletion_order();
    // Directories that keep something. Children come before their directory,
    // so this is settled by the time a directory's turn comes.
    let mut kept = vec![false; selection.entries.len()];
    let mut marked = 0;
    let mut take_all = false;
    let mut cancelled = false;
    let mut quit_at = None;
    selection.narrowed = true;

    for (position, &index) in order.iter().enumerate() {
        let entry = &selection.entries[index];
        let take = if kept[index] {
            say!("\n📁 {}/ is not empty, keeping it", show(&entry.path));
            false
        } else if take_all {
            true
        } else {
            if entry.kind == Kind::Dir {
                say!("\n📁 {}/", show(&entry.path));
            } else {
                say!("\n📄 {} ({})", show(&entry.path), format_size(entry.size));
            }
            let answer = ui::ask("   Delete? [y/n/a/q] (yes/no/all/quit): ");
            match answer.map(|a| a.to_lowercase()).as_deref() {
                Some("y" | "yes") => true,
                Some("a" | "all") => {
                    take_all = true;
                    true
                }
                Some("q" | "quit") | None => {
                    quit_at = Some(position);
                    break;
                }
                Some(_) => false,
            }
        };
        if take {
            marked += 1;
        } else {
            let parent = entry.parent;
            selection.entries[index].selected = false;
            if let Some(parent) = parent {
                kept[parent] = true;
            }
        }
    }

    if let Some(position) = quit_at {
        for &index in &order[position..] {
            selection.entries[index].selected = false;
        }
        if marked > 0 {
            say!("\n⚠️  {marked} files were marked for deletion before quit.");
            cancelled = !ui::confirm("   Delete marked files? [y/N]: ");
        } else {
            cancelled = true;
        }
    }
    selection.settle();
    !cancelled
}

/// Returns whether everything selected was deleted.
fn perform_deletion(cli: &Cli, home: Option<&Path>, selection: &Selection) -> Result<bool> {
    let trash;
    let mode = if cli.shred {
        Mode::Shred
    } else if std::env::var_os("NUKE_NO_TRASH").is_some_and(|v| v == "1") {
        Mode::Permanent
    } else {
        trash = open_trash(home)?;
        Mode::Trash(&trash)
    };

    let count = selection.selected().count();
    say!("\n🗑️  Deleting {count} files...");
    let bar = ui::progress_bar(count);
    let report = delete::delete(selection, mode, cli.workers, &|n| bar.inc(n));
    bar.finish();

    say!("\n✅ Successfully processed: {} files", report.deleted);
    if matches!(mode, Mode::Trash(_)) && report.deleted > 0 {
        say!("\n💡 Files moved to trash. Use --empty-trash to permanently delete.");
        say!("   Use --restore=<filename> to restore a file.");
    }

    if !report.failures.is_empty() {
        complain!("\n⚠️  Errors: {}", report.failures.len());
        let shown = if cli.verbose {
            report.failures.len()
        } else {
            FAILURES_SHOWN
        };
        for (path, error) in report.failures.iter().take(shown) {
            complain!("   - {}: {error:#}", show(path));
        }
        if report.failures.len() > shown {
            let more = report.failures.len() - shown;
            complain!("   ... and {more} more (--verbose lists them all)");
        }
    }
    Ok(report.failures.is_empty())
}

// ---------------------------------------------------------------------------
// Trash

/// Shells leave the `~` in `--restore=~/file` alone, and the trash only knows
/// paths without `..`.
fn restore_query(query: &Path, home: Option<&Path>) -> Result<PathBuf> {
    let query = match query.to_str() {
        // Not a bare `~`, which can only mean a file of that name.
        Some(text) if text.starts_with("~/") => paths::expand_tilde(text, home),
        _ => query.to_owned(),
    };
    if query.components().any(|c| c == Component::ParentDir) {
        return paths::absolute(&query);
    }
    Ok(query)
}

fn show_trash(trash: &Trash, verbose: bool) -> Result<()> {
    let items = trash.list()?;
    if items.is_empty() {
        say!("🗑️  Trash is empty.");
        return Ok(());
    }

    let total: u64 = items.iter().map(|i| i.size).sum();
    say!(
        "🗑️  Trash contents ({} items, {}):\n",
        items.len(),
        format_size(total)
    );
    let now = Timestamp::now();
    for (n, item) in items.iter().enumerate() {
        let name = item.original_path.file_name().unwrap_or_default();
        let slash = if item.is_dir { "/" } else { "" };
        let days = now.duration_since(item.deleted_at).as_secs().max(0) / 86_400;
        let when = item
            .deleted_at
            .to_zoned_datetime(TimeZone::system())
            .strftime("%Y-%m-%d %H:%M:%S");
        say!("{}. {}{slash}", n + 1, show(Path::new(name)));
        say!("   Original: {}", show(&item.original_path));
        if verbose {
            say!("   Stored as: {}", show(&item.trash_path));
        }
        say!("   Size: {}", format_size(item.size));
        say!("   Deleted: {days} days ago ({when})\n");
    }
    Ok(())
}

fn cleanup_trash(home: Option<&Path>, force: bool) -> Result<()> {
    let config = Config::load(home)?;
    if !config.auto_cleanup_enabled && !force {
        say!(
            "🧹 Trash cleanup is disabled (auto_cleanup_enabled: false). Use -f to run it anyway."
        );
        return Ok(());
    }

    say!("🧹 Running trash cleanup...");
    say!("   Retention: {} days", config.trash_retention_days);
    say!("   Max size: {} MB", config.trash_max_size_mb);
    let retention = Duration::from_secs(u64::from(config.trash_retention_days) * 86_400);
    let max_bytes = config.trash_max_size_mb.saturating_mul(1024 * 1024);
    let cleaned = open_trash(home)?.cleanup(retention, max_bytes)?;

    if cleaned.items == 0 {
        say!("✅ Trash is within limits. No cleanup needed.");
    } else {
        say!("\n✅ Cleanup complete:");
        say!("   Items removed: {}", cleaned.items);
        say!("   Space freed: {}", format_size(cleaned.bytes));
    }
    Ok(())
}

fn empty_trash(trash: &Trash, force: bool) -> Result<()> {
    if trash.is_empty()? {
        say!("🗑️  Trash is already empty.");
        return Ok(());
    }

    let items = trash.list()?;
    let total: u64 = items.iter().map(|i| i.size).sum();
    say!(
        "🗑️  Trash contains {} items ({})",
        items.len(),
        format_size(total)
    );
    if !force && !ui::confirm("   Empty trash permanently? [y/N]: ") {
        say!("❌ Operation cancelled.");
        return Ok(());
    }
    trash.empty()?;
    say!("✅ Trash emptied successfully.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn paths(list: &[&str]) -> Vec<PathBuf> {
        list.iter().map(PathBuf::from).collect()
    }

    #[test]
    fn redundant_targets_are_dropped() {
        let tmp = tempfile::tempdir().unwrap();
        let at = |p: &str| tmp.path().join(p);
        fs::create_dir_all(at("d/sub")).unwrap();
        fs::create_dir(at("d.old")).unwrap();
        fs::write(at("d/f"), "").unwrap();
        let given = vec![at("d/sub"), at("d/f"), at("d.old"), at("d"), at("d")];

        assert_eq!(drop_redundant(given.clone(), true), [at("d"), at("d.old")]);
        assert_eq!(drop_redundant(given, false).len(), 4);
    }

    #[test]
    fn dangers_are_spotted() {
        let home = Some(Path::new("/home/me"));
        let danger = |given: &[&str], resolved: &[&str], count| {
            find_danger(&paths(given), &paths(resolved), count, home).is_some()
        };
        assert!(danger(&["/"], &["/"], 1));
        assert!(danger(&[".."], &["/home"], 1));
        assert!(danger(&["~"], &["/home/me"], 1));
        assert!(danger(&["./*"], &["/w/a"], 1));
        assert!(danger(&["x"], &["/var/x"], 101));
        assert!(!danger(&["x"], &["/var/x"], 100));
        assert!(!danger(&["x"], &["/variety/x"], 101));
        assert!(!danger(&["x"], &["/home/me/x"], 101));
    }
}
