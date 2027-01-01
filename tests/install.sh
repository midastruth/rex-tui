#!/bin/sh
# Runs install.sh against the release files in a directory instead of GitHub.
#
#   sh tests/install.sh DIST

set -eu

dist=$(cd "$1" && pwd)
installer=$(cd "$(dirname "$0")/.." && pwd)/install.sh
root=$(mktemp -d)
trap 'rm -rf "$root"' EXIT

# A curl that serves $FILES and notes the address it was asked for.
mkdir "$root/bin"
cat >"$root/bin/curl" <<'EOF'
#!/bin/sh
[ "$1 $2" = "-fsSL -o" ] || exit 2
echo "$4" >>"$LOG"
cp "$FILES/${4##*/}" "$3"
EOF
chmod +x "$root/bin/curl"
export LOG="$root/log" FILES="$dist" HOME="$root/home" PATH="$root/bin:$PATH"
unset REX_TUI_VERSION REX_TUI_BIN_DIR
releases=https://github.com/midastruth/rex-tui/releases
mkdir "$HOME"
case $(uname -s) in
    Darwin) system=macos ;;
    *) system=linux ;;
esac

fail() {
    echo "FAILED: $*" >&2
    exit 1
}

sh "$installer" >"$root/out"
"$HOME/.local/bin/rex-tui" --version
grep -q "^$releases/latest/download/rex-tui-$system-" "$LOG" || fail "latest address"
grep -q "Add $HOME/.local/bin to your PATH" "$root/out" || fail "PATH hint"

# Again, over the version in place, from a pipe, elsewhere and by version.
sh "$installer" >/dev/null
REX_TUI_VERSION=1.2.3 REX_TUI_BIN_DIR="$root/other dir" sh <"$installer" >/dev/null
[ -x "$root/other dir/rex-tui" ] || fail "REX_TUI_BIN_DIR"
grep -q "^$releases/download/v1.2.3/rex-tui-$system-" "$LOG" || fail "version address"

# A damaged download must not replace the installed binary.
cp -R "$dist" "$root/damaged"
for archive in "$root"/damaged/*.tar.gz; do echo damage >>"$archive"; done
before=$(cksum "$HOME/.local/bin/rex-tui")
if FILES="$root/damaged" sh "$installer" >/dev/null 2>"$root/error"; then
    fail "a damaged archive was accepted"
fi
grep -q "checksum" "$root/error" || fail "checksum message"
[ "$before" = "$(cksum "$HOME/.local/bin/rex-tui")" ] || fail "binary was replaced"
echo "install.sh: ok"
