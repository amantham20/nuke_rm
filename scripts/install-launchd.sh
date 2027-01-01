#!/usr/bin/env bash
# Install the launchd agent that cleans up the nuke trash daily.

set -euo pipefail

usage() {
  cat <<EOF
Usage: $0 [--nuke-path /full/path/to/nuke] [--hour 2] [--minute 0]

  --nuke-path   The nuke binary (default: the one in PATH)
  --hour        0-23 (default: 2)
  --minute      0-59 (default: 0)
EOF
}

die() {
  echo "Error: $*" >&2
  exit 1
}

TEMPLATE="$(cd "$(dirname "${BASH_SOURCE[0]}")/../launchd" && pwd)/com.nuke.nuke-cleanup.plist"
LABEL="com.nuke.cleanup"
NUKE_PATH=""
HOUR=2
MINUTE=0

while [[ $# -gt 0 ]]; do
  case "$1" in
    --nuke-path | --hour | --minute)
      [[ $# -ge 2 ]] || die "$1 needs a value"
      case "$1" in
        --nuke-path) NUKE_PATH="$2" ;;
        --hour) HOUR="$2" ;;
        --minute) MINUTE="$2" ;;
      esac
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      usage >&2
      die "unknown argument: $1"
      ;;
  esac
done

command -v launchctl >/dev/null 2>&1 || die "launchctl not found. This script is for macOS."
[[ $(id -u) -ne 0 ]] || die "run without sudo: this installs an agent for your own user"

[[ "$HOUR" =~ ^[0-9]{1,2}$ ]] || die "--hour must be 0-23"
HOUR=$((10#$HOUR))
[[ $HOUR -le 23 ]] || die "--hour must be 0-23"
[[ "$MINUTE" =~ ^[0-9]{1,2}$ ]] || die "--minute must be 0-59"
MINUTE=$((10#$MINUTE))
[[ $MINUTE -le 59 ]] || die "--minute must be 0-59"

if [[ -z "$NUKE_PATH" ]]; then
  NUKE_PATH="$(command -v nuke)" || die "nuke not found in PATH. Use --nuke-path /full/path/to/nuke."
fi
[[ "$NUKE_PATH" == /* ]] || NUKE_PATH="$PWD/${NUKE_PATH#./}"
[[ -f "$NUKE_PATH" && -x "$NUKE_PATH" ]] || die "$NUKE_PATH is not an executable file"
case "$NUKE_PATH$HOME" in
  *[[:cntrl:]]*) die "control characters in a path are not supported" ;;
esac

# Escapes a value for XML, then for the replacement side of sed's s|||.
escape() {
  printf '%s' "$1" | sed -e 's/&/\&amp;/g' -e 's/</\&lt;/g' -e 's/>/\&gt;/g' | sed -e 's/[\\&|]/\\&/g'
}

LOG_DIR="$HOME/Library/Logs"
DST_DIR="$HOME/Library/LaunchAgents"
DST_PLIST="$DST_DIR/com.nuke.nuke-cleanup.plist"
mkdir -p "$DST_DIR" "$LOG_DIR"

launchctl unload "$DST_PLIST" 2>/dev/null || true
sed -e '/^<!-- Template:/,/-->$/d' \
  -e "s|@NUKE_PATH@|$(escape "$NUKE_PATH")|" \
  -e "s|@LOG_DIR@|$(escape "$LOG_DIR")|" \
  -e "s|@HOUR@|$HOUR|" \
  -e "s|@MINUTE@|$MINUTE|" \
  "$TEMPLATE" > "$DST_PLIST"

launchctl load -w "$DST_PLIST"
# load reports success even when it fails.
launchctl list "$LABEL" >/dev/null 2>&1 || die "launchd did not load $DST_PLIST"

printf 'Installed and loaded %s, running %s daily at %02d:%02d\n' "$DST_PLIST" "$NUKE_PATH" "$HOUR" "$MINUTE"
echo "Logs: $LOG_DIR/nuke-cleanup.*.log"
