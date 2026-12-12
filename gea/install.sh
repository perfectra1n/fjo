#!/bin/sh
# gea has moved to its own repository: https://github.com/perfectra1n/gea
#
#   curl -fsSL https://raw.githubusercontent.com/perfectra1n/gea/main/install.sh | sh
#
# This file is what is left at the address gea's installer had while gea was
# developed in the fjo repository. It installs nothing itself: it downloads the
# installer from gea's repository and runs it, so the old command keeps working.
#
# GEA_VERSION, GEA_INSTALL_DIR and GEA_NO_COMPLETIONS are read by that installer.
# They reach it through the environment, as does any argument given to this script.
set -eu

URL="https://raw.githubusercontent.com/perfectra1n/gea/main/install.sh"

die() { printf 'gea: error: %s\n' "$1" >&2; exit 1; }

# Everything runs from a function, so that a copy of this file cut short on its way
# through `curl | sh` runs nothing rather than half of it.
main() {
    printf 'gea: gea has moved to https://github.com/perfectra1n/gea; running its installer\n'

    # To a file first, not into a pipe: a download that fails must be an error here,
    # and must not reach `sh` as an empty script that "succeeds".
    tmp=$(mktemp) || die "could not create a temporary file"
    trap 'rm -f "$tmp"' EXIT
    trap 'exit 1' INT TERM

    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "$URL" -o "$tmp" || die "could not download $URL"
    elif command -v wget >/dev/null 2>&1; then
        wget -qO "$tmp" "$URL" || die "could not download $URL"
    else
        die "required tool not found: curl or wget"
    fi
    [ -s "$tmp" ] || die "downloaded an empty installer from $URL"

    sh "$tmp" "$@"
}

main "$@"
