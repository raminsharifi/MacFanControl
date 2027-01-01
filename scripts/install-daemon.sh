#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN_NAME="macfan-daemon"
INSTALL_DIR="/Library/PrivilegedHelperTools"
INSTALL_BIN="${INSTALL_DIR}/${BIN_NAME}"
LABEL="local.macfan.daemon"
PLIST_PATH="/Library/LaunchDaemons/${LABEL}.plist"
LOG_PATH="/var/log/${BIN_NAME}.log"

usage() {
    cat << EOF
usage: $(basename "$0") [OPTIONS] [-- DAEMON_ARGS...]

Build and install ${BIN_NAME} as a macOS LaunchDaemon (zero third-party crates).

options:
  --plist-only      build, validate, and print the plist without installing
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

# A failed query is not proof that the job is absent. launchctl returns
# 113 (service not found) for a missing service in the system domain.
stop_service() {
    local status
    if sudo /bin/launchctl print "system/${LABEL}" >/dev/null 2>&1; then
        sudo /bin/launchctl bootout "system/${LABEL}"
    else
        status=$?
        if [[ $status -ne 113 ]]; then
            echo "error: cannot check ${LABEL} (launchctl status $status)" >&2
            return "$status"
        fi
    fi
}

# Never point a root LaunchDaemon at a directory another user can replace or write.
check_directory() {
    local dir="$1" owner mode
    if [[ ! -d "$dir" || -L "$dir" ]]; then
        echo "error: expected a directory at $dir" >&2
        return 1
    fi
    owner="$(/usr/bin/stat -f '%u' "$dir")"
    mode="$(/usr/bin/stat -f '%Lp' "$dir")"
    if (( owner != 0 || (8#$mode & 8#022) != 0 )); then
        echo "error: $dir must be root-owned without group or other write access" >&2
        return 1
    fi
}

MODE="install"
DAEMON_ARGS=()

while [[ $# -gt 0 ]]; do
    case "$1" in
        -h|--help)
            usage
            exit 0
            ;;
        --plist-only|--uninstall)
            if [[ $MODE != install && $MODE != "${1#--}" ]]; then
                echo "error: --plist-only and --uninstall are mutually exclusive" >&2
                exit 1
            fi
            MODE="${1#--}"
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

# Bash 3.2 treats an empty array as unset under nounset.
if [[ ${#DAEMON_ARGS[@]} -gt 0 ]]; then
    set -- "${DAEMON_ARGS[@]}"
else
    set --
fi

if [[ $MODE == uninstall ]]; then
    if [[ $# -ne 0 ]]; then
        echo "error: --uninstall takes no daemon arguments" >&2
        exit 1
    fi
    check_directory /Library/LaunchDaemons
    if [[ -e "$INSTALL_DIR" || -L "$INSTALL_DIR" ]]; then
        check_directory "$INSTALL_DIR"
    fi
    stop_service
    sudo /bin/rm -f "$PLIST_PATH" "$INSTALL_BIN"
    echo "Uninstalled ${LABEL} (${PLIST_PATH} and ${INSTALL_BIN})."
    exit 0
fi

if command -v cargo >/dev/null 2>&1; then
    CARGO_BIN="$(command -v cargo)"
elif [[ -x "$HOME/.cargo/bin/cargo" ]]; then
    CARGO_BIN="$HOME/.cargo/bin/cargo"
else
    echo "error: cargo not found (install Rust from https://rustup.rs)" >&2
    exit 1
fi

cd "$ROOT"
"$CARGO_BIN" build --locked --release --no-default-features --features daemon \
    --bin "$BIN_NAME" --target-dir "$ROOT/target"
BUILT_BIN="$ROOT/target/release/$BIN_NAME"
"$BUILT_BIN" --check-config "$@"

TMP_PLIST="$(mktemp)"
trap 'rm -f "$TMP_PLIST"' EXIT
render_plist "$@" > "$TMP_PLIST"
/usr/bin/plutil -lint -s "$TMP_PLIST"
if [[ $MODE == plist-only ]]; then
    cat "$TMP_PLIST"
    exit 0
fi

check_directory /Library/LaunchDaemons
if [[ ! -e "$INSTALL_DIR" && ! -L "$INSTALL_DIR" ]]; then
    sudo /usr/bin/install -d -o root -g wheel -m 0755 "$INSTALL_DIR"
fi
check_directory "$INSTALL_DIR"
stop_service
sudo /usr/bin/install -o root -g wheel -m 0755 "$BUILT_BIN" "$INSTALL_BIN"
sudo /usr/bin/install -o root -g wheel -m 0644 "$TMP_PLIST" "$PLIST_PATH"
sudo /bin/launchctl bootstrap system "$PLIST_PATH"

echo "Installed and started ${LABEL}"
echo "  binary: ${INSTALL_BIN}"
echo "  plist:  ${PLIST_PATH}"
echo "  logs:   ${LOG_PATH}"
echo "Uninstall with:"
echo "  $0 --uninstall"
