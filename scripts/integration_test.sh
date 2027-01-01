#!/usr/bin/env bash

# Comprehensive integration test for nuke
# This script tests all major features of the nuke command.
#
# It builds the release binary and runs it in a temporary directory with a
# temporary HOME, so your own files and trash are never touched.
#
# Set NUKE_BINARY=/path/to/nuke to test an existing binary instead of building.

set -u

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
TEST_DIR="test_env"
PASSED=0
FAILED=0

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m' # No Color

# Helper functions
log_info() {
    echo -e "${BLUE}[INFO]${NC} $1"
}

log_pass() {
    echo -e "  ${GREEN}[PASS]${NC} $1"
    PASSED=$((PASSED + 1))
}

log_fail() {
    echo -e "  ${RED}[FAIL]${NC} $1"
    FAILED=$((FAILED + 1))
}

log_test() {
    echo -e "\n${YELLOW}=== $1 ===${NC}"
}

setup() {
    log_info "Setting up test environment..."
    rm -rf "$TEST_DIR"
    mkdir -p "$TEST_DIR/folder1/subfolder1"
    mkdir -p "$TEST_DIR/folder2"
    mkdir -p "$TEST_DIR/folder3/nested/deep"
    
    echo "test file 1" > "$TEST_DIR/file1.txt"
    echo "test file 2" > "$TEST_DIR/file2.txt"
    echo "config file" > "$TEST_DIR/config.cfg"
    echo "subfile 1" > "$TEST_DIR/folder1/subfile1.txt"
    echo "subfile 2" > "$TEST_DIR/folder1/subfolder1/subfile2.txt"
    echo "folder2 file" > "$TEST_DIR/folder2/file3.txt"
    echo "log file" > "$TEST_DIR/folder2/app.log"
    echo "nested file" > "$TEST_DIR/folder3/nested/deep/hidden.txt"
}

# Runs nuke and records a failure if it exits non-zero. Without a terminal on
# stdin an unexpected prompt fails the test instead of hanging it.
nuke_ok() {
    local status=0
    "$BINARY" "$@" < /dev/null || status=$?
    if [[ $status -ne 0 ]]; then
        log_fail "nuke $* exited with status $status"
    fi
}

assert_exists() {
    if [[ -e "$1" ]]; then
        log_pass "$1 exists"
    else
        log_fail "$1 does not exist (expected to exist)"
    fi
}

assert_not_exists() {
    if [[ ! -e "$1" && ! -L "$1" ]]; then
        log_pass "$1 is gone"
    else
        log_fail "$1 still exists (expected to be deleted)"
    fi
}

# Empty trash helper - clears trash before tests that need clean state
empty_trash_silent() {
    echo "y" | "$BINARY" --empty-trash > /dev/null 2>&1 || true
}

# =============================================================================
# BUILD
# =============================================================================
if [[ -n "${NUKE_BINARY:-}" ]]; then
    log_test "Using existing nuke binary"
    log_info "NUKE_BINARY=$NUKE_BINARY"
    BINARY="$(cd "$(dirname "$NUKE_BINARY")" && pwd)/$(basename "$NUKE_BINARY")"
else
    log_test "Building nuke binary"
    cd "$REPO_ROOT" || exit 1
    log_info "Running: cargo build --release --locked"
    if cargo build --release --locked; then
        log_pass "Build successful"
    else
        echo -e "${RED}[ERROR]${NC} Build failed"
        exit 1
    fi
    TARGET_DIR="$(cd "${CARGO_TARGET_DIR:-target}" && pwd)"
    BINARY="$TARGET_DIR/release/nuke"
fi

# Verify binary exists and is executable
if [[ -f "$BINARY" && -x "$BINARY" ]]; then
    log_pass "Binary is executable"
else
    log_fail "Binary not found or not executable: $BINARY"
    exit 1
fi

# =============================================================================
# SANDBOX
# =============================================================================
# Only now, because cargo needs the real HOME. Everything below empties the
# trash, which must never be the developer's own.
SANDBOX="$(mktemp -d)" || exit 1
trap 'rm -rf "$SANDBOX"' EXIT
mkdir "$SANDBOX/home" "$SANDBOX/work" || exit 1
export HOME="$SANDBOX/home"
unset NUKE_NO_TRASH
cd "$SANDBOX/work" || exit 1
log_info "Working in $SANDBOX"

# =============================================================================
# TEST 1: Basic File Deletion (moves to trash)
# =============================================================================
log_test "Test 1: Basic file deletion (moves to trash)"
empty_trash_silent
setup

nuke_ok "$TEST_DIR/file1.txt" --force
assert_not_exists "$TEST_DIR/file1.txt"
assert_exists "$TEST_DIR/file2.txt"
assert_exists "$TEST_DIR/config.cfg"

# =============================================================================
# TEST 2: Recursive Directory Deletion
# =============================================================================
log_test "Test 2: Recursive directory deletion"
setup

nuke_ok "$TEST_DIR/folder1" --recursive --force
assert_not_exists "$TEST_DIR/folder1"
assert_not_exists "$TEST_DIR/folder1/subfile1.txt"
assert_not_exists "$TEST_DIR/folder1/subfolder1"
assert_exists "$TEST_DIR/file1.txt"
assert_exists "$TEST_DIR/folder2"

# =============================================================================
# TEST 3: Multiple File Deletion
# =============================================================================
log_test "Test 3: Multiple file deletion"
setup

nuke_ok "$TEST_DIR/file1.txt" "$TEST_DIR/file2.txt" --force
assert_not_exists "$TEST_DIR/file1.txt"
assert_not_exists "$TEST_DIR/file2.txt"
assert_exists "$TEST_DIR/config.cfg"

# =============================================================================
# TEST 4: Trash List (--show-trash)
# =============================================================================
log_test "Test 4: Show trash list"
empty_trash_silent
setup

nuke_ok "$TEST_DIR/file2.txt" --force

if "$BINARY" --show-trash 2>&1 | grep -q "file2.txt"; then
    log_pass "file2.txt found in trash list"
else
    log_fail "file2.txt not found in trash list"
fi

# =============================================================================
# TEST 5: Restore from Trash
# =============================================================================
log_test "Test 5: Restore from trash"
empty_trash_silent
setup

# Delete file and verify it's gone
nuke_ok "$TEST_DIR/file1.txt" --force
assert_not_exists "$TEST_DIR/file1.txt"

# Restore the file
if "$BINARY" --restore="file1.txt" 2>&1; then
    log_pass "Restore command executed"
else
    log_fail "Restore command failed"
fi

# Check if file is restored
if [[ -e "$TEST_DIR/file1.txt" ]]; then
    log_pass "file1.txt restored successfully"
else
    # File might be restored to original location or current directory
    log_info "Checking alternate restore locations..."
    if [[ -e "file1.txt" ]]; then
        log_pass "file1.txt restored to current directory"
        rm -f "file1.txt"
    else
        log_fail "file1.txt not restored"
    fi
fi

# =============================================================================
# TEST 6: Secure Shredding
# =============================================================================
log_test "Test 6: Secure shredding"
setup

nuke_ok "$TEST_DIR/file1.txt" --shred --force
assert_not_exists "$TEST_DIR/file1.txt"

# Shredded files should NOT appear in trash
if "$BINARY" --show-trash 2>&1 | grep -q "file1.txt"; then
    log_fail "Shredded file should not appear in trash"
else
    log_pass "Shredded file correctly bypassed trash"
fi

# =============================================================================
# TEST 7: Size Filter (delete files larger than threshold)
# =============================================================================
log_test "Test 7: Size filter (+1M - larger than 1MB)"
setup

# Create a file larger than 1MB in a separate location
dd if=/dev/zero of="$TEST_DIR/large.bin" bs=1M count=2 2>/dev/null
# Create a small file
echo "small" > "$TEST_DIR/small.bin"

# Delete only the specific files with size filter
nuke_ok "$TEST_DIR/large.bin" "$TEST_DIR/small.bin" --size="+1M" --force
assert_not_exists "$TEST_DIR/large.bin"
assert_exists "$TEST_DIR/small.bin"
assert_exists "$TEST_DIR/file1.txt"

# =============================================================================
# TEST 8: Size Filter (delete files smaller than threshold)
# =============================================================================
log_test "Test 8: Size filter (-1M - smaller than 1MB)"
setup

# Create a file larger than 1MB
dd if=/dev/zero of="$TEST_DIR/large.bin" bs=1M count=2 2>/dev/null

nuke_ok "$TEST_DIR/large.bin" "$TEST_DIR/file1.txt" --size="-1M" --force
assert_exists "$TEST_DIR/large.bin"  # Should NOT be deleted (larger than 1MB)
assert_not_exists "$TEST_DIR/file1.txt"  # Should be deleted (smaller than 1MB)

# =============================================================================
# TEST 9: Regex Filter
# =============================================================================
log_test "Test 9: Regex filter (delete *.txt files)"
setup

nuke_ok "$TEST_DIR" --recursive --regex=".*\.txt$" --force
assert_not_exists "$TEST_DIR/file1.txt"
assert_not_exists "$TEST_DIR/file2.txt"
assert_not_exists "$TEST_DIR/folder1/subfile1.txt"
assert_exists "$TEST_DIR/config.cfg"
assert_exists "$TEST_DIR/folder2/app.log"

# =============================================================================
# TEST 10: Exclude Filter
# =============================================================================
log_test "Test 10: Exclude filter (exclude *.cfg files)"
setup

nuke_ok "$TEST_DIR/file1.txt" "$TEST_DIR/file2.txt" "$TEST_DIR/config.cfg" --exclude="*.cfg" --force
assert_not_exists "$TEST_DIR/file1.txt"
assert_not_exists "$TEST_DIR/file2.txt"
assert_exists "$TEST_DIR/config.cfg"

# =============================================================================
# TEST 11: Include Filter
# =============================================================================
log_test "Test 11: Include filter (only *.log files)"
setup

nuke_ok "$TEST_DIR" --recursive --include="*.log" --force
assert_not_exists "$TEST_DIR/folder2/app.log"
assert_exists "$TEST_DIR/file1.txt"
assert_exists "$TEST_DIR/config.cfg"

# =============================================================================
# TEST 12: Dry Run Mode
# =============================================================================
log_test "Test 12: Dry run mode (no actual deletion)"
setup

nuke_ok "$TEST_DIR/file1.txt" --dry-run --force
assert_exists "$TEST_DIR/file1.txt"

# =============================================================================
# TEST 13: Verbose Mode
# =============================================================================
log_test "Test 13: Verbose mode"
setup

OUTPUT=$("$BINARY" "$TEST_DIR/file1.txt" --verbose --force 2>&1)
if [[ -n "$OUTPUT" ]]; then
    log_pass "Verbose output produced"
else
    log_fail "No verbose output"
fi
assert_not_exists "$TEST_DIR/file1.txt"

# =============================================================================
# TEST 14: Empty Trash
# =============================================================================
log_test "Test 14: Empty trash"
setup

# Add files to trash
nuke_ok "$TEST_DIR/file1.txt" --force
nuke_ok "$TEST_DIR/file2.txt" --force

# Verify files are in trash
if "$BINARY" --show-trash 2>&1 | grep -q "file1.txt"; then
    log_pass "file1.txt is in the trash before emptying it"
else
    log_fail "file1.txt is not in the trash"
fi

# Empty trash
echo "y" | "$BINARY" --empty-trash

# Verify trash is empty
TRASH_AFTER=$("$BINARY" --show-trash 2>&1)
if echo "$TRASH_AFTER" | grep -q "Trash is empty"; then
    log_pass "Trash emptied successfully"
else
    log_fail "Trash still contains files"
fi

# =============================================================================
# TEST 15: Older Than Filter
# =============================================================================
log_test "Test 15: Older than filter"
setup

# Backdate a file (touch -t works on both Linux and macOS)
touch -t 202001010000 "$TEST_DIR/old_file.txt"
echo "new" > "$TEST_DIR/new_file.txt"

# Delete files older than 1 day
nuke_ok "$TEST_DIR/old_file.txt" "$TEST_DIR/new_file.txt" --older-than="1d" --force

assert_not_exists "$TEST_DIR/old_file.txt"
assert_exists "$TEST_DIR/new_file.txt"

# =============================================================================
# TEST 16: Newer Than Filter
# =============================================================================
log_test "Test 16: Newer than filter"
setup

# Backdated rather than slept for, so a slow machine cannot change the outcome
echo "not new" > "$TEST_DIR/not_new.txt"
touch -t 202001010000 "$TEST_DIR/not_new.txt"
echo "very new" > "$TEST_DIR/very_new.txt"

# Delete only files newer than 1 hour
nuke_ok "$TEST_DIR/not_new.txt" "$TEST_DIR/very_new.txt" --newer-than="1h" --force

assert_exists "$TEST_DIR/not_new.txt"
assert_not_exists "$TEST_DIR/very_new.txt"

# =============================================================================
# TEST 17: Deep Nested Directory Deletion
# =============================================================================
log_test "Test 17: Deep nested directory deletion"
setup

nuke_ok "$TEST_DIR/folder3" --recursive --force
assert_not_exists "$TEST_DIR/folder3"
assert_not_exists "$TEST_DIR/folder3/nested"
assert_not_exists "$TEST_DIR/folder3/nested/deep"
assert_not_exists "$TEST_DIR/folder3/nested/deep/hidden.txt"

# =============================================================================
# TEST 18: Help Output
# =============================================================================
log_test "Test 18: Help command"

HELP_OUTPUT=$("$BINARY" --help 2>&1 || true)
if echo "$HELP_OUTPUT" | grep -q -i "usage\|help\|options\|nuke"; then
    log_pass "Help output contains expected content"
else
    log_fail "Help output missing expected content"
fi

# =============================================================================
# TEST 19: Non-existent File Handling
# =============================================================================
log_test "Test 19: Non-existent file handling"
setup

# With --force it is only a warning, as with rm
STATUS=0
ERRORS=$("$BINARY" "$TEST_DIR/nonexistent.txt" --force 2>&1 > /dev/null < /dev/null) || STATUS=$?
if [[ $STATUS -eq 0 ]]; then
    log_pass "Missing file with --force exits with 0"
else
    log_fail "Missing file with --force exits with $STATUS (expected 0)"
fi
if [[ "$ERRORS" == *nonexistent.txt* ]]; then
    log_pass "The warning names the missing file"
else
    log_fail "No warning about the missing file on stderr"
fi

# Without --force it is an error
STATUS=0
"$BINARY" "$TEST_DIR/nonexistent.txt" > /dev/null 2>&1 < /dev/null || STATUS=$?
if [[ $STATUS -eq 1 ]]; then
    log_pass "Missing file without --force exits with 1"
else
    log_fail "Missing file without --force exits with $STATUS (expected 1)"
fi

# =============================================================================
# TEST 20: Workers Flag
# =============================================================================
log_test "Test 20: Workers flag (concurrent deletion)"
setup

# Create multiple files for concurrent deletion
for i in {1..10}; do
    echo "file $i" > "$TEST_DIR/worker_test_$i.txt"
done

nuke_ok "$TEST_DIR" --recursive --regex="worker_test_.*\.txt$" --workers=4 --force

for i in {1..10}; do
    assert_not_exists "$TEST_DIR/worker_test_$i.txt"
done

# =============================================================================
# TEST 21: Combined Filters
# =============================================================================
log_test "Test 21: Combined filters (size + regex)"
setup

# Create files of different sizes
dd if=/dev/zero of="$TEST_DIR/large_data.bin" bs=1M count=2 2>/dev/null
dd if=/dev/zero of="$TEST_DIR/large_data.txt" bs=1M count=2 2>/dev/null
echo "small" > "$TEST_DIR/small_data.txt"

# Delete only large .txt files
nuke_ok "$TEST_DIR" --recursive --size="+1M" --regex=".*\.txt$" --force

assert_not_exists "$TEST_DIR/large_data.txt"  # Large AND .txt - should be deleted
assert_exists "$TEST_DIR/large_data.bin"       # Large but not .txt - should exist
assert_exists "$TEST_DIR/small_data.txt"       # .txt but small - should exist

# =============================================================================
# TEST 22: Trash Cleanup
# =============================================================================
log_test "Test 22: Trash cleanup command"

# Just verify the command runs without error
if "$BINARY" --cleanup-trash 2>&1; then
    log_pass "Cleanup trash command executed successfully"
else
    log_fail "Cleanup trash command failed"
fi

# =============================================================================
# SUMMARY
# =============================================================================

echo -e "\n${BLUE}========================================${NC}"
echo -e "${BLUE}         TEST SUMMARY${NC}"
echo -e "${BLUE}========================================${NC}"
echo -e "${GREEN}Passed:${NC} $PASSED"
echo -e "${RED}Failed:${NC} $FAILED"
echo -e "${BLUE}----------------------------------------${NC}"

if [[ $FAILED -eq 0 ]]; then
    echo -e "${GREEN}[SUCCESS]${NC} All integration tests passed!"
    exit 0
else
    echo -e "${RED}[FAILURE]${NC} Some tests failed."
    exit 1
fi
