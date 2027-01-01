#!/usr/bin/env bash
# Install the systemd service and timer that clean up the nuke trash daily.

set -euo pipefail

usage() {
  cat <<EOF
Usage: $0 [--user|--system] [--nuke-path /full/path/to/nuke]

  --user        Install for the current user (default)
  --system      Install for root, cleaning root's trash only (requires root)
  --nuke-path   The nuke binary (default: the one in PATH)
EOF
}

die() {
  echo "Error: $*" >&2
  exit 1
}

UNIT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../systemd" && pwd)"
MODE="user"
NUKE_PATH=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --system)
      MODE="system"
      shift
      ;;
    --user)
      MODE="user"
      shift
      ;;
    --nuke-path)
      [[ $# -ge 2 ]] || die "--nuke-path needs a value"
      NUKE_PATH="$2"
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

command -v systemctl >/dev/null 2>&1 || die "systemctl not found. Is this a systemd-based Linux?"

if [[ "$MODE" == "system" ]]; then
  [[ $(id -u) -eq 0 ]] || die "--system requires root. Run with sudo."
  DST_DIR="/etc/systemd/system"
  SYSTEMCTL=(systemctl)
else
  [[ $(id -u) -ne 0 || -z "${SUDO_USER:-}" ]] || die "run without sudo to install for your own user"
  DST_DIR="$HOME/.config/systemd/user"
  SYSTEMCTL=(systemctl --user)
fi

if [[ -z "$NUKE_PATH" ]]; then
  NUKE_PATH="$(command -v nuke)" || die "nuke not found in PATH. Use --nuke-path /full/path/to/nuke."
fi
[[ "$NUKE_PATH" == /* ]] || NUKE_PATH="$PWD/${NUKE_PATH#./}"
[[ -f "$NUKE_PATH" && -x "$NUKE_PATH" ]] || die "$NUKE_PATH is not an executable file"
# These have a meaning of their own in ExecStart.
case "$NUKE_PATH" in
  *[\"\\\$]* | *[[:cntrl:]]*) die "unsupported character in the path $NUKE_PATH" ;;
esac

mkdir -p "$DST_DIR"
while IFS= read -r line; do
  case "$line" in
    # % starts a specifier in unit files
    ExecStart=*) printf 'ExecStart="%s" --cleanup-trash\n' "$(printf '%s' "$NUKE_PATH" | sed 's/%/%%/g')" ;;
    "# install-systemd.sh puts"* | "# read your shell profile"*) ;;
    *) printf '%s\n' "$line" ;;
  esac
done < "$UNIT_DIR/nuke-cleanup.service" > "$DST_DIR/nuke-cleanup.service"
cp "$UNIT_DIR/nuke-cleanup.timer" "$DST_DIR/nuke-cleanup.timer"

"${SYSTEMCTL[@]}" daemon-reload
"${SYSTEMCTL[@]}" enable --now nuke-cleanup.timer

echo "Installed and started nuke-cleanup.timer in $DST_DIR, running $NUKE_PATH"
echo "Inspect it with: ${SYSTEMCTL[*]} status nuke-cleanup.timer"
