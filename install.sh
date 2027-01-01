#!/bin/sh
# Installs the rex-tui release binary for this machine.
#
#   curl -fsSL https://github.com/midastruth/rex-tui/releases/latest/download/install.sh | sh
#
# REX_TUI_VERSION   version to install, such as 0.1.0 (default: the latest)
# REX_TUI_BIN_DIR   where to put the binary (default: ~/.local/bin)

set -eu

releases=https://github.com/midastruth/rex-tui/releases

fail() {
    echo "rex-tui: $*" >&2
    exit 1
}

download() {
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL -o "$2" "$1"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$2" "$1"
    else
        fail "curl or wget is needed"
    fi || fail "can't download $1"
}

# Check the files that the list $1 names.
check_sums() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum -c "$1"
    else
        shasum -a 256 -c "$1"
    fi
}

# Everything runs from here, so a download that is cut off does nothing.
main() {
    system=$(uname -s)
    case $system in
        Linux) system=linux ;;
        Darwin) system=macos ;;
        *) fail "there is no binary for $system; build from source instead" ;;
    esac
    machine=$(uname -m)
    case $machine in
        x86_64 | amd64) machine=x86_64 ;;
        aarch64 | arm64) machine=aarch64 ;;
        *) fail "there is no binary for $machine; build from source instead" ;;
    esac

    if [ -n "${REX_TUI_VERSION:-}" ]; then
        url=$releases/download/v${REX_TUI_VERSION#v}
    else
        url=$releases/latest/download
    fi
    directory=${REX_TUI_BIN_DIR:-$HOME/.local/bin}
    archive=rex-tui-$system-$machine.tar.gz

    scratch=$(mktemp -d)
    trap 'rm -rf "$scratch"' EXIT
    trap 'exit 1' HUP INT TERM

    echo "Downloading $url/$archive"
    download "$url/$archive" "$scratch/$archive"
    download "$url/SHA256SUMS" "$scratch/SHA256SUMS"
    grep " $archive\$" "$scratch/SHA256SUMS" >"$scratch/expected" ||
        fail "SHA256SUMS does not list $archive"
    (cd "$scratch" && check_sums expected >/dev/null 2>&1) ||
        fail "the checksum of $archive does not match"
    tar -xzf "$scratch/$archive" -C "$scratch" rex-tui

    # Rename into place, so that replacing a running rex-tui works.
    mkdir -p "$directory"
    cp "$scratch/rex-tui" "$directory/.rex-tui.new"
    chmod 755 "$directory/.rex-tui.new"
    mv -f "$directory/.rex-tui.new" "$directory/rex-tui"
    echo "Installed $("$directory/rex-tui" --version) to $directory/rex-tui"

    case :$PATH: in
        *":$directory:"*) ;;
        *) echo "Add $directory to your PATH to run it as rex-tui." ;;
    esac
    if command -v rex >/dev/null 2>&1 || [ -x "$HOME/.local/bin/rex" ] ||
        [ -d /Applications/Rex.app ] || [ -d "$HOME/Applications/Rex.app" ]; then
        :
    elif [ "$system" = macos ]; then
        echo "Rex is not installed yet. Get Rex for Mac from:"
        echo "  https://www.superlogical.com/rex/download"
    else
        echo "Rex is not installed yet. Install it with:"
        echo "  curl -fsSL https://pkgs.superlogical.com/rex/install.sh | sh"
    fi
}

main "$@"
