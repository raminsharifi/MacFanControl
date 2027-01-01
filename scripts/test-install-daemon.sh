#!/bin/bash
# Exercise the installer without running a privileged command or opening the SMC.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
TMP="$(mktemp -d)"
trap 'rm -rf "$TMP"' EXIT

# Replace sudo in the subprocess, including when a test unexpectedly gets past validation.
cat > "$TMP/sudo" <<'STUB'
#!/bin/bash
echo "$*" >> "$CALLS"
case "$1 $2" in
    "/bin/launchctl print") exit "${QUERY_STATUS:-0}" ;;
    "/bin/launchctl bootout") exit "${STOP_STATUS:-0}" ;;
esac
exit 0
STUB
chmod +x "$TMP/sudo"
export PATH="$TMP:$PATH"
export CALLS="$TMP/calls"
INSTALLER="$ROOT/scripts/install-daemon.sh"

expect_failure() {
    if "$INSTALLER" "$@" > "$TMP/out" 2>&1; then
        echo "unexpected success: $*" >&2
        exit 1
    fi
}

"$INSTALLER" --plist-only > "$TMP/default.plist"
plutil -lint -s "$TMP/default.plist"
curve="(40c, 30%) -> (60c, 60%) -> (90c, 100%)"
"$INSTALLER" --plist-only --curve "$curve" --interval 5 > "$TMP/custom.plist"
[[ "$(plutil -extract ProgramArguments.0 raw "$TMP/custom.plist")" == /Library/PrivilegedHelperTools/macfan-daemon ]]
[[ "$(plutil -extract ProgramArguments.2 raw "$TMP/custom.plist")" == "$curve" ]]
expect_failure --uninstall --plist-only
expect_failure --plist-only --uninstall
expect_failure --uninstall --curve
expect_failure --auto
expect_failure --list
expect_failure -- --help
expect_failure --interval 0
expect_failure --curve bad
expect_failure --plist-only --version
[[ ! -s "$CALLS" ]]

QUERY_STATUS=5 expect_failure --uninstall
STOP_STATUS=5 expect_failure --uninstall
STOP_STATUS=5 expect_failure --curve 60:0,90:100
grep -q '^/bin/launchctl bootout ' "$CALLS"
if grep -Eq '^(/bin/rm|/usr/bin/install|/bin/launchctl bootstrap) ' "$CALLS"; then
    echo "failed stop must leave files and service intact" >&2
    exit 1
fi

: > "$CALLS"
QUERY_STATUS=113 "$INSTALLER" --curve 60:0,90:100 > /dev/null
grep -q '^/usr/bin/install -o root -g wheel -m 0755 .* /Library/PrivilegedHelperTools/macfan-daemon$' "$CALLS"
grep -q '^/bin/launchctl bootstrap system ' "$CALLS"
[[ "$(grep -c '^/bin/launchctl bootout ' "$CALLS")" == 0 ]]
"$INSTALLER" --uninstall > /dev/null
grep -q '^/bin/launchctl bootout ' "$CALLS"
grep -q '^/bin/rm -f .* /Library/PrivilegedHelperTools/macfan-daemon$' "$CALLS"
echo "Daemon installer tests passed."
