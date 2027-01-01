# nuke - A Safer, Faster, and More User-Friendly Alternative to rm

`nuke` is a command-line utility written in Rust that provides a safer, faster, and more user-friendly alternative to the standard `rm` command. It moves files to a trash you can restore from, filters by age, size and name, refuses to touch critical paths, and can shred files. It runs on Linux and macOS.

## Features

### 🛡️ Safety Features
- **Soft Delete (Trash)**: Files are moved to a trash directory instead of being permanently deleted
- **Protected Paths**: System directories, `~/.ssh`, your home directory and any path you add are skipped
- **Dangerous Operation Detection**: Deleting `/`, your home or a bare `*` requires typing "yes I am sure", even with `-f`
- **Confirmation Prompts**: Asks for y/n confirmation before proceeding, or for each file with `-i`
- **Countdown Timer**: 5-second countdown when deleting more than 5 entries (Ctrl+C to abort, nothing has been touched yet)
- **Nothing Extra**: A directory is removed only if everything in it is; symlinks are never followed

### ⚡ Performance
- **One Move per Directory**: `nuke -r dir/` moves the whole directory to the trash in one step, however many files it has
- **Concurrent Deletion**: Files that are deleted one by one are spread over configurable workers
- **Progress Bar**: Visual progress indication for large operations

### 🎯 Smart Filtering
- **Time-based**: `--older-than=30d`, `--newer-than=24h`
- **Size-based**: `--size=+100M` (larger than), `--size=-1G` (smaller than)
- **Pattern-based**: `--exclude='*.cfg'`, `--include='*.log'`
- **Regex Support**: `--regex='\.tmp$'`

### 🔒 Secure Shredding
- **Overwrites Before Deleting**: Three passes (random data, zeros, random data) with `--shred`
- **Not for Every Disk**: See [the limits](#secure-deletion) on SSDs and copy-on-write file systems

## Installation

### Homebrew (macOS and Linux)

```bash
brew install amantham20/tap/nuke
```

**Until version 2.0.0 is released, `--HEAD` is required.** It builds the current source with Rust:

```bash
brew install --HEAD amantham20/tap/nuke
```

### Binaries

From version 2.0.0 on, every [release](https://github.com/amantham20/nuke_rm/releases) has binaries without dependencies. (The 1.x releases are the older Go program, which this README does not describe.)

| Platform | File |
|----------|------|
| macOS (Apple Silicon) | `nuke-darwin-arm64` |
| macOS (Intel) | `nuke-darwin-amd64` |
| Linux (x86_64) | `nuke-linux-amd64` |
| Linux (ARM64) | `nuke-linux-arm64` |

```bash
file=nuke-darwin-arm64   # the one for your platform
url=https://github.com/amantham20/nuke_rm/releases/latest/download
curl -fLO "$url/$file"
curl -fL "$url/checksums.txt" | grep " $file\$" | shasum -a 256 -c
sudo install -m 755 "$file" /usr/local/bin/nuke
```

### From Source

This needs [Rust](https://rustup.rs) 1.89 or later.

```bash
git clone https://github.com/amantham20/nuke_rm.git
cd nuke_rm
cargo install --locked --path .   # installs to ~/.cargo/bin

# Or use make, to install to /usr/local/bin (change it with PREFIX=...)
make build-prod
sudo make install
```

## Usage

### Basic Commands

```bash
# Delete a single file
nuke file.txt

# Delete a directory and its contents
nuke -r directory/

# Delete without the confirmation prompt
nuke -f file.txt

# Preview what would be deleted (dry run)
nuke --dry-run *.log

# Run from a script: no prompt and no countdown
nuke -rf --no-countdown build/
```

A directory that is not empty needs `-r`. If a pattern reaches `nuke` unexpanded, for example because it is quoted, `nuke` expands it itself; a file with exactly that name takes precedence.

### Filtering

```bash
# Delete files older than 30 days
nuke -r --older-than=30d logs/

# Delete files larger than 100 MB
nuke -r --size=+100M downloads/

# Delete everything except .cfg files
nuke -r --exclude='*.cfg' config/

# Delete files matching a regular expression
nuke -r --regex='\.tmp$' cache/

# Combine them: only what meets every condition is deleted
nuke -r --older-than=7d --include='*.log' /var/log/myapp/
```

- Directories that keep anything stay in place. An excluded directory keeps its contents.
- Quote patterns, or your shell may expand them first.
- `--include` and `--exclude` match the file name, the full path, or the path relative to any directory above the file. `*` does not cross a `/`.
- Ages take `s`, `m`, `h`, `d`, `w`, `mo` and `y`, also combined (`1h30m`). A lone uppercase `M` is rejected, since it could mean minutes or months.
- Sizes take `K`, `M`, `G` and `T` (1K = 1024 bytes).

### Trash Operations

```bash
# Show what's in the trash (-v also shows where it is stored)
nuke --show-trash

# Restore a file or directory
nuke --restore=file.txt

# Apply the retention policy
nuke --cleanup-trash

# Empty the trash permanently (-f skips the prompt)
nuke --empty-trash
```

`--restore` takes a name, all or part of the original path, or a file inside a trashed directory. Of several versions of the same path it restores the most recent one; if different files match, it lists them instead of guessing.

### Secure Deletion

```bash
# Overwrite a sensitive file, then delete it (bypasses the trash)
nuke --shred secret.txt

# The same for a whole directory
nuke -r --shred sensitive_data/
```

Shredding overwrites a file where it is, which only helps if the disk really writes the new data over the old. **That is not the case on SSDs and other flash storage, nor on copy-on-write file systems such as APFS, Btrfs and ZFS.** Journals, snapshots, backups and temporary copies can also still hold the contents, and the file name is not erased. Use full-disk encryption if this matters to you.

### Interactive Mode

```bash
# Ask for confirmation for each file
nuke -i -r directory/
# Options: y (yes), n (no), a (all), q (quit)
```

## Options

| Flag | Description |
|------|-------------|
| `-r, --recursive` | Delete directories and their contents |
| `-f, --force` | Skip confirmation prompts **and protected-path checks**, tolerate missing targets |
| `-i, --interactive` | Ask about each file |
| `-v, --verbose` | Show detailed output |
| `--dry-run` | Show what would be deleted without deleting it |
| `--shred` | Overwrite files before deleting them, bypassing the trash |
| `--no-countdown` | Skip the countdown before large deletions (`-f` does not) |
| `--workers=<n>` | Number of concurrent workers, 1 to 1024 (default: 8) |
| `--show-trash` | Show what is in the trash |
| `--restore=<file>` | Restore a file or directory from the trash |
| `--cleanup-trash` | Apply the retention policy from the configuration |
| `--empty-trash` | Permanently delete everything in the trash |
| `--older-than=<age>` | Only files last modified longer ago than this (30d, 24h, 1w) |
| `--newer-than=<age>` | Only files last modified more recently than this |
| `--size=<size>` | Only files larger (`+100M`) or smaller (`-1G`) than this; no sign means larger |
| `--exclude=<glob>` | Keep files and directories matching this pattern (repeatable) |
| `--include=<glob>` | Only files matching this pattern (repeatable) |
| `--regex=<regex>` | Only files whose path matches this regular expression |
| `-h, --help` | Show help |
| `-V, --version` | Show version information |

Short flags combine (`-rf`), and `--` ends the options, so `nuke -- -name` deletes a file called `-name`.

Set `NUKE_NO_TRASH=1` in the environment to delete permanently instead of moving files to the trash.

### Exit Codes

| Code | Meaning |
|------|---------|
| `0` | Success, including when nothing matched or you cancelled at a prompt |
| `1` | Something was refused or failed: a missing target (without `-f`), a protected path, a directory without `-r`, a file that could not be deleted, a dangerous operation that was not confirmed, nothing to restore, an invalid configuration file |
| `2` | Invalid usage: an unknown option, or an invalid value or pattern |

When one target fails, the others are still processed.

## Configuration

Create `~/.config/nuke/config.yaml` to protect more paths and to set how long the trash keeps things. All keys are optional; [`config.example.yaml`](config.example.yaml) explains each of them.

```yaml
# Additional paths to protect from deletion
protected_paths:
  - "~/important_project"
  - "/data/backups"
  - "*.critical"

# Days to keep things in the trash (default: 30)
trash_retention_days: 30

# Maximum size of the trash in MB (default: 5000)
trash_max_size_mb: 5000

# Whether --cleanup-trash does anything without -f (default: true)
auto_cleanup_enabled: true
```

A path protects everything inside it. A glob or plain name such as `*.critical` also protects matching entries found inside a directory you delete: they are kept, along with the directories they are in, and the exit code is 1. Unknown keys, invalid YAML and paths with `..` are errors, so that a typo cannot silently leave something unprotected.

### Default Protected Paths

**`-f` overrides all protection**, including your own paths.

- With everything inside them: `/bin`, `/sbin`, `/lib`, `/etc`, `/boot`, `/System`, `/var/lib`, `~/.ssh`, `~/.gnupg`, and the `bin`, `sbin`, `lib` and `etc` directories in `/usr` and `/usr/local`
- Only themselves, not what you put in them: `/`, `/usr`, `/usr/local`, `/var`, `/run`, `/tmp`, `/dev`, `/proc`, `/sys`, `/opt`, `/Library`, `/Applications`, `/private`, `/cores`, `~/Library`, `~/.config`, `~/.local/share`
- `.git` and `node_modules` when you name them directly; `nuke -r project/` takes `project/.git` along
- Every directory that contains one of these, such as your home directory

The trash itself cannot be deleted with `nuke` other than with `--empty-trash`, not even with `-f`.

## Trash Location

Deleted files are stored in `~/.nuke-trash/`, which only you can read:
- `~/.nuke-trash/files/` - Actual files
- `~/.nuke-trash/meta/` - Metadata for restoration

### Trash Retention Policy

Nothing leaves the trash on its own. `nuke --cleanup-trash` applies the policy from the configuration:

1. Items deleted more than `trash_retention_days` ago are removed
2. If the trash is still larger than `trash_max_size_mb`, the oldest items go first until it fits

Run it by hand, or daily in one of these ways.

### Automatic Cleanup with Homebrew

If you installed `nuke` with Homebrew, this runs the cleanup every day at 02:00, on macOS and Linux:

```bash
brew services start amantham20/tap/nuke
```

Don't use `sudo` with it: that would clean up root's trash instead of yours.

### Automatic Cleanup with systemd (Linux)

From a clone of this repository:

```bash
./scripts/install-systemd.sh

# Inspect status
systemctl --user status nuke-cleanup.timer

# Uninstall
systemctl --user disable --now nuke-cleanup.timer
rm ~/.config/systemd/user/nuke-cleanup.{service,timer}
```

The script installs [`nuke-cleanup.service`](systemd/nuke-cleanup.service) and [`nuke-cleanup.timer`](systemd/nuke-cleanup.timer) for your user, with the `nuke` found in your `PATH` or the one given with `--nuke-path`. User timers run while you are logged in and catch up afterwards; `loginctl enable-linger` makes them run at any time. With `sudo` and `--system` it installs them for root, which cleans up root's trash only.

### Automatic Cleanup with launchd (macOS)

From a clone of this repository:

```bash
./scripts/install-launchd.sh --hour 2 --minute 0

# Check the job
launchctl list | grep com.nuke.cleanup

# Uninstall
launchctl unload ~/Library/LaunchAgents/com.nuke.nuke-cleanup.plist
rm ~/Library/LaunchAgents/com.nuke.nuke-cleanup.plist
```

The script fills in [the plist](launchd/com.nuke.nuke-cleanup.plist) and loads it for your user. It also takes `--nuke-path`, and logs go to `~/Library/Logs/nuke-cleanup.*.log`.

## Examples

### Clean up large temporary files
```bash
nuke -r --size=+50M --include='*.tmp' ~/scratch/
```

### Delete build output, but keep the logs
```bash
nuke -r --exclude='*.log' build/
```

### Preview and confirm
```bash
# First, preview
nuke --dry-run -r old_project/

# Then, delete interactively
nuke -i -r old_project/
```

## Upgrading from 1.x

Version 2 is a rewrite in Rust. It reads the trash and the configuration of 1.x, but some behaviour has changed, mostly to delete less:

- **Filters**: a directory is removed only if everything in it is selected. In 1.x, `-r --exclude='*.cfg' dir/` and `-r --size=+1M dir/` took the whole directory, excluded files included. Excluding a directory now keeps its contents.
- **Directories** need `-r` unless they are empty.
- **Trash**: `-r dir/` makes one entry that is restored as a whole. You can still restore a single file from it.
- **Symlinks** are never followed. `--shred link` used to destroy the file behind the link.
- **Names with special characters**: `nuke 'a[1].txt'` deletes that file if it exists, not `a1.txt`.
- **Protection** covers what is inside protected directories (`/etc/passwd`) and refuses directories that contain a protected path. Patterns such as `*.critical` now work. The trash itself is off limits.
- **Restoring** picks the most recent version, and lists the candidates if the name is ambiguous.
- **Configuration**: `trash_retention_days`, `trash_max_size_mb` and `auto_cleanup_enabled` were ignored and now count, so check them before running `--cleanup-trash`. Unknown keys and invalid YAML are errors.
- **Scripts**: failures and refusals exit with 1 and invalid usage with 2. Invalid patterns are errors. `-f` also skips the `--empty-trash` prompt.

## Safety Comparison with rm

| Feature | rm | nuke |
|---------|-------|------|
| Undo/Restore | ❌ | ✅ |
| Progress Bar | ❌ | ✅ |
| Dangerous Path Protection | Only `/` | ✅ |
| Countdown Timer | ❌ | ✅ |
| Time/Size Filtering | ❌ | ✅ |
| Shredding | ❌ | ✅ |
| Concurrent Deletion | ❌ | ✅ |
| Dry Run Mode | ❌ | ✅ |
| Interactive Mode | Partial | ✅ |

## License

MIT License

## Contributing

Contributions are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md).
