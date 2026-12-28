#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN_NAME="macfan-daemon"
INSTALL_BIN="/usr/local/bin/${BIN_NAME}"
LABEL="local.macfan.daemon"
PLIST_PATH="/Library/LaunchDaemons/${LABEL}.plist"
LOG_PATH="/var/log/${BIN_NAME}.log"

usage() {
    cat << EOF
usage: $(basename "$0") [OPTIONS] [-- DAEMON_ARGS...]

Build and install ${BIN_NAME} as a macOS LaunchDaemon (zero third-party crates).

options:
  --plist-only      print the LaunchDaemon plist XML to stdout and exit
  --uninstall       stop and remove the LaunchDaemon and installed binary
  -h, --help        show this help message

examples:
  $(basename "$0") --curve 40:30,60:60,70:100 --source cpu-gpu
  $(basename "$0") --plist-only --curve 40:30,60:60,70:100 --source cpu-gpu
  $(basename "$0") --uninstall
EOF
}

xml_escape() {
    local s="$1"
    s="${s//&/&amp;}"
    s="${s//</&lt;}"
    s="${s//>/&gt;}"
    s="${s//\"/&quot;}"
    s="${s//\'/&apos;}"
    printf '%s' "$s"
}

render_plist() {
    cat << EOF
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>$(xml_escape "$LABEL")</string>
    <key>ProgramArguments</key>
    <array>
        <string>$(xml_escape "$INSTALL_BIN")</string>
EOF
    for arg in "$@"; do
        printf '        <string>%s</string>\n' "$(xml_escape "$arg")"
    done
    cat << EOF
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <true/>
    <key>ExitTimeOut</key>
    <integer>15</integer>
    <key>StandardOutPath</key>
    <string>$(xml_escape "$LOG_PATH")</string>
    <key>StandardErrorPath</key>
    <string>$(xml_escape "$LOG_PATH")</string>
</dict>
</plist>
EOF
}

MODE="install"
DAEMON_ARGS=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        -h|--help)
            usage
            exit 0
            ;;
        --plist-only)
            MODE="plist-only"
            shift
            ;;
        --uninstall)
            MODE="uninstall"
            shift
            ;;
        --)
            shift
            DAEMON_ARGS+=("$@")
            break
            ;;
        *)
            DAEMON_ARGS+=("$1")
            shift
            ;;
    esac
done

case "$MODE" in
    plist-only)
        if [[ ${#DAEMON_ARGS[@]} -gt 0 ]]; then
            render_plist "${DAEMON_ARGS[@]}"
        else
            render_plist
        fi
        exit 0
        ;;
    uninstall)
        sudo launchctl bootout "system/${LABEL}" 2>/dev/null || true
        sudo rm -f "$PLIST_PATH" "$INSTALL_BIN"
        echo "Uninstalled ${LABEL} (${PLIST_PATH} and ${INSTALL_BIN})."
        exit 0
        ;;
esac

if command -v cargo >/dev/null 2>&1; then
    CARGO_BIN="$(command -v cargo)"
elif [[ -x "$HOME/.cargo/bin/cargo" ]]; then
    CARGO_BIN="$HOME/.cargo/bin/cargo"
else
    echo "error: cargo not found (install Rust from https://rustup.rs)" >&2
    exit 1
fi

cd "$ROOT"
"$CARGO_BIN" build --locked --release --no-default-features --features daemon --bin "$BIN_NAME"

TMP_PLIST="$(mktemp)"
trap 'rm -f "$TMP_PLIST"' EXIT
if [[ ${#DAEMON_ARGS[@]} -gt 0 ]]; then
    render_plist "${DAEMON_ARGS[@]}" > "$TMP_PLIST"
else
    render_plist > "$TMP_PLIST"
fi

sudo install -m 0755 "$ROOT/target/release/${BIN_NAME}" "$INSTALL_BIN"
sudo install -o root -g wheel -m 0644 "$TMP_PLIST" "$PLIST_PATH"
sudo launchctl bootout "system/${LABEL}" 2>/dev/null || true
sudo launchctl bootstrap system "$PLIST_PATH"

echo "Installed and started ${LABEL}"
echo "  binary: ${INSTALL_BIN}"
echo "  plist:  ${PLIST_PATH}"
echo "  logs:   ${LOG_PATH}"
echo "Uninstall with:"
echo "  $0 --uninstall"
