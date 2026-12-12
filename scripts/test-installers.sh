#!/bin/sh
# Tests install.sh against real release downloads.
#
#   mise run installer-check
#
# The one thing faked is GitHub's release *listing*, through a `curl` shim that answers
# api.github.com/repos/perfectra1n/fjo/releases* from a fixture and passes everything else
# to the real curl. That is what lets a test put a gea release at the top of the list,
# which is the situation this file exists for: this repository also holds releases of gea
# (tags gea-vX.Y.Z), so "the repository's latest release" is not "the latest release of
# fjo". Archives and checksums are downloaded for real, so this needs the network.
set -eu

ROOT=$(cd "$(dirname "$0")/.." && pwd)
REAL_CURL=$(command -v curl) || { echo "need curl" >&2; exit 1; }
T=$(mktemp -d)
trap 'rm -rf "$T"' EXIT INT TERM
mkdir -p "$T/bin"
export REAL_CURL

cat > "$T/bin/curl" <<'SHIM'
#!/bin/sh
for a in "$@"; do
    case "$a" in https://*) printf '%s\n' "$a" >> "$CURL_LOG" ;; esac
done
for a in "$@"; do
    case "$a" in
        https://api.github.com/repos/perfectra1n/fjo/releases*)
            # A missing fixture stands for the API refusing the request (403, rate limit).
            [ -f "$FIXTURE" ] || exit 22
            cat "$FIXTURE"; exit 0 ;;
    esac
done
exec "$REAL_CURL" "$@"
SHIM
chmod +x "$T/bin/curl"

# One release, in the field order api.github.com uses (tag_name, draft, prerelease).
release() {
    printf '  {\n    "url": "https://api.github.com/repos/perfectra1n/fjo/releases/1",\n'
    printf '    "tag_name": "%s",\n    "target_commitish": "main",\n    "name": "%s",\n' "$1" "$1"
    printf '    "draft": false,\n    "immutable": false,\n    "prerelease": %s,\n' "$2"
    printf '    "created_at": "2026-11-10T01:39:15Z"\n  }'
}
# A gea release is the newest thing in the repository, then an fjo prerelease.
{ printf '[\n'; release gea-v9.9.9 false; printf ',\n'; release v9.9.9-rc.1 true; printf ',\n'
  release v0.3.1 false; printf ',\n'; release v0.3.0 false; printf '\n]\n'; } > "$T/mixed.json"

fails=0
n=0
# run NAME FIXTURE SCRIPT [VAR=value ...]  -> leaves $out, $log, $dir, $rc
run() {
    name=$1; fixture=$2; script=$3; shift 3
    n=$((n + 1))
    dir="$T/install-$n"; log="$T/curl-$n.log"; out="$T/out-$n.txt"
    : > "$log"
    rc=0
    env PATH="$T/bin:$PATH" CURL_LOG="$log" FIXTURE="$T/$fixture" HOME="$T/home-$n" \
        FJO_INSTALL_DIR="$dir" FJO_NO_COMPLETIONS=1 \
        "$@" "${RUN_SHELL:-sh}" "$ROOT/$script" > "$out" 2>&1 || rc=$?
}
ok()   { printf 'ok    %s\n' "$name"; }
fail() { printf 'FAIL  %s: %s\n' "$name" "$1"; sed 's/^/      | /' "$out"; fails=$((fails + 1)); }
expect_version() {
    got=$("$dir/$1" --version 2>/dev/null || true)
    # `--version` prints e.g. "fjo 0.3.1 (Forgejo API 17.0.1)".
    case "$rc:$got" in
        "0:$1 $2 "*) ok ;;
        *) fail "wanted '$1 $2 (...)', got '$got' (exit $rc)" ;;
    esac
}

run "fjo: latest skips a newer gea release and a prerelease" mixed.json install.sh
expect_version fjo 0.3.1

run "fjo: FJO_VERSION pins a release" mixed.json install.sh FJO_VERSION=v0.3.0
expect_version fjo 0.3.0

# `curl ... | bash` is how many people run an installer, and bash outside POSIX mode does
# not carry `set -e` into a command substitution. A failed listing must stop the install
# there too, and must never be mistaken for "no release yet" and install an old version.
expect_refused() {
    if [ "$rc" -ne 0 ] && [ ! -e "$dir/$1" ] && grep -q 'could not list the releases' "$out"; then
        ok
    else
        fail "wanted a refusal naming the release listing, got exit $rc"
    fi
}
if command -v bash >/dev/null 2>&1; then
    RUN_SHELL=bash
    run "fjo: a failed release listing stops the install under bash" api-down.json install.sh
    expect_refused fjo
    unset RUN_SHELL
fi
run "fjo: a failed release listing stops the install under sh" api-down.json install.sh
expect_refused fjo

if [ "$fails" -ne 0 ]; then
    printf '%s installer test(s) failed\n' "$fails"
    exit 1
fi
printf 'all installer tests passed\n'
