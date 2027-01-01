#!/usr/bin/env fish

# Integration test for nuke, for fish users. integration_test.sh covers more.
#
# Runs in a temporary directory with a temporary HOME, so your own files and
# trash are never touched. Set NUKE_BINARY=/path/to/nuke to test an existing
# binary instead of building one.

set REPO_ROOT (cd (dirname (status filename))/..; and pwd)
set TEST_DIR "test_env"

# Colors
set RED (set_color red)
set GREEN (set_color green)
set YELLOW (set_color yellow)
set NC (set_color normal)

function setup
    echo "Setting up test environment..."
    rm -rf $TEST_DIR
    mkdir -p $TEST_DIR/folder1/subfolder1
    mkdir -p $TEST_DIR/folder2
    
    echo "test file 1" > $TEST_DIR/file1.txt
    echo "test file 2" > $TEST_DIR/file2.txt
    echo "subfile 1" > $TEST_DIR/folder1/subfile1.txt
    echo "subfile 2" > $TEST_DIR/folder1/subfolder1/subfile2.txt
    echo "folder2 file" > $TEST_DIR/folder2/file3.txt
end

# Also runs when an assertion exits early
function cleanup --on-event fish_exit
    if set -q SANDBOX
        cd /
        rm -rf $SANDBOX
    end
end

function assert_exists
    if test -e $argv[1]
        printf "  %s[PASS]%s %s exists\n" "$GREEN" "$NC" "$argv[1]"
    else
        printf "  %s[FAIL]%s %s does not exist\n" "$RED" "$NC" "$argv[1]"
        exit 1
    end
end

function assert_not_exists
    if not test -e $argv[1]
        printf "  %s[PASS]%s %s is gone\n" "$GREEN" "$NC" "$argv[1]"
    else
        printf "  %s[FAIL]%s %s still exists\n" "$RED" "$NC" "$argv[1]"
        exit 1
    end
end

# Build the binary
if test -n "$NUKE_BINARY"
    set BINARY (cd (dirname $NUKE_BINARY); and pwd)/(basename $NUKE_BINARY)
else
    echo "Building nuke..."
    cd $REPO_ROOT; or exit 1
    cargo build --release --locked
    if test $status -ne 0
        echo "$RED[ERROR]$NC Build failed"
        exit 1
    end
    set TARGET_DIR target
    if test -n "$CARGO_TARGET_DIR"
        set TARGET_DIR $CARGO_TARGET_DIR
    end
    set BINARY (cd $TARGET_DIR; and pwd)/release/nuke
end
if not test -x "$BINARY"
    echo "$RED[ERROR]$NC $BINARY is not executable"
    exit 1
end

# Only after building, because cargo needs the real HOME
set -g SANDBOX (mktemp -d); or exit 1
mkdir $SANDBOX/home $SANDBOX/work; or exit 1
set -gx HOME $SANDBOX/home
set -e NUKE_NO_TRASH
cd $SANDBOX/work; or exit 1

# Test 1: Basic deletion (default is trash)
setup
echo "Test 1: Basic deletion of a file (moves to trash)"
$BINARY $TEST_DIR/file1.txt --force
assert_not_exists $TEST_DIR/file1.txt
assert_exists $TEST_DIR/file2.txt

# Test 2: Recursive deletion
setup
echo "Test 2: Recursive deletion of a folder"
$BINARY $TEST_DIR/folder1 --recursive --force
assert_not_exists $TEST_DIR/folder1
assert_exists $TEST_DIR/file1.txt

# Test 3: Trash list
setup
echo "Test 3: Trash list"
$BINARY $TEST_DIR/file2.txt --force
# Check if it's in trash (using nuke --show-trash)
$BINARY --show-trash | grep "file2.txt" > /dev/null
if test $status -eq 0
    printf "  %s[PASS]%s file2.txt found in trash list\n" "$GREEN" "$NC"
else
    printf "  %s[FAIL]%s file2.txt not found in trash list\n" "$RED" "$NC"
    exit 1
end

# Test 4: Restore from trash
echo "Test 4: Restore from trash"
# Empty trash first to have a clean state
printf "y\n" | $BINARY --empty-trash
setup
$BINARY $TEST_DIR/file2.txt --force
assert_not_exists $TEST_DIR/file2.txt
$BINARY --restore="file2.txt"
assert_exists $TEST_DIR/file2.txt

# Test 5: Shredding
setup
echo "Test 5: Shredding a file"
$BINARY $TEST_DIR/file1.txt --shred --force
assert_not_exists $TEST_DIR/file1.txt

# Test 6: Size filter
setup
echo "Test 6: Size filter"
# Create a larger file
dd if=/dev/zero of=$TEST_DIR/large.bin bs=1M count=2 2>/dev/null
$BINARY $TEST_DIR --recursive --size="+1M" --force
assert_not_exists $TEST_DIR/large.bin
assert_exists $TEST_DIR/file1.txt

# Test 7: Regex filter
setup
echo "Test 7: Regex filter"
$BINARY $TEST_DIR --recursive --regex=".*\.txt" --force
assert_not_exists $TEST_DIR/file1.txt
assert_not_exists $TEST_DIR/file2.txt
assert_exists $TEST_DIR/folder1

printf "%s[SUCCESS]%s All integration tests passed!\n" "$GREEN" "$NC"
