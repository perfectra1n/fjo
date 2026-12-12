#!/bin/sh
# Tests install.sh against real release downloads, and the gea/install.sh forwarder.
#
#   mise run installer-check
#
# The one thing faked is GitHub's release *listing*, through a `curl` shim that answers
# api.github.com/repos/perfectra1n/fjo/releases* from a fixture and passes everything else
# to the real curl. That is what lets a test put a gea release at the top of the list,
# which is the situation this file exists for: this repository also holds releases of gea
# (tags gea-vX.Y.Z), so "the repository's latest release" is not "the latest release of
# fjo". Archives and checksums are downloaded for real, so this needs the network.
#
# The same shim answers the one URL gea/install.sh downloads, the installer in gea's own
# repository, from a stub. That test is about the forwarder -- what it fetches, what it
# hands on, what it does when the download fails -- and not about gea's installer, which
# is tested where it lives.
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
        https://raw.githubusercontent.com/perfectra1n/gea/*)
            # Likewise: no stub is a download that failed. curl -f writes nothing then.
            [ -f "${GEA_STUB:-}" ] || exit 22
            dest=
            while [ $# -gt 0 ]; do
                [ "$1" = -o ] && dest=$2
                shift
            done
            if [ -n "$dest" ]; then cat "$GEA_STUB" > "$dest"; else cat "$GEA_STUB"; fi
            exit 0 ;;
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

# --- gea/install.sh ------------------------------------------------------------
#
# gea moved to its own repository. gea/install.sh stays at its old address and runs the
# installer from there. The stub below stands in for that installer: it records what it
# was given and exits with a status of its own.
GEA_URL=https://raw.githubusercontent.com/perfectra1n/gea/main/install.sh
cat > "$T/gea-stub.sh" <<'STUB'
#!/bin/sh
{
    printf 'version=%s\n' "${GEA_VERSION-unset}"
    printf 'dir=%s\n' "${GEA_INSTALL_DIR-unset}"
    printf 'completions=%s\n' "${GEA_NO_COMPLETIONS-unset}"
    printf 'args=%s\n' "$*"
} > "$STUB_RAN"
exit "${STUB_EXIT:-0}"
STUB

# forward NAME STUB HOW [VAR=value ...]  -> leaves $out, $log, $ran, $rc
# HOW is `file` (sh gea/install.sh) or `pipe` (the script on stdin, as `curl | sh` runs it).
forward() {
    name=$1; stub=$2; how=$3; shift 3
    n=$((n + 1))
    log="$T/curl-$n.log"; out="$T/out-$n.txt"; ran="$T/ran-$n.txt"
    : > "$log"
    rc=0
    if [ "$how" = pipe ]; then
        env PATH="$T/bin:$PATH" CURL_LOG="$log" GEA_STUB="$T/$stub" STUB_RAN="$ran" HOME="$T/home-$n" \
            "$@" sh < "$ROOT/gea/install.sh" > "$out" 2>&1 || rc=$?
    else
        env PATH="$T/bin:$PATH" CURL_LOG="$log" GEA_STUB="$T/$stub" STUB_RAN="$ran" HOME="$T/home-$n" \
            "$@" sh "$ROOT/gea/install.sh" > "$out" 2>&1 || rc=$?
    fi
}
expect_ran() {
    want=$(printf 'version=%s\ndir=%s\ncompletions=%s\nargs=' "$1" "$2" "$3")
    got=$(cat "$ran" 2>/dev/null || true)
    if [ "$rc" -ne 0 ]; then
        fail "exit $rc"
    elif [ "$(cat "$log")" != "$GEA_URL" ]; then
        fail "wanted one download, of $GEA_URL; got: $(tr '\n' ' ' < "$log")"
    elif [ "$got" != "$want" ]; then
        fail "the installer was handed '$(printf '%s' "$got" | tr '\n' ' ')'"
    else
        ok
    fi
}

forward "gea forwarder: runs the installer from gea's repository and hands the settings on" \
    gea-stub.sh file GEA_VERSION=v0.2.4 GEA_INSTALL_DIR=/somewhere/bin GEA_NO_COMPLETIONS=1
expect_ran v0.2.4 /somewhere/bin 1

forward "gea forwarder: the same when piped into sh, with nothing set" gea-stub.sh pipe \
    GEA_VERSION= GEA_INSTALL_DIR= GEA_NO_COMPLETIONS=
expect_ran "" "" ""

forward "gea forwarder: the installer's failure is the forwarder's" gea-stub.sh file STUB_EXIT=7
if [ "$rc" -eq 7 ] && [ -e "$ran" ]; then ok; else fail "wanted exit 7 from the installer, got $rc"; fi

# The reason the installer is downloaded to a file and not piped: `curl | sh` with a
# failed download is `sh` reading an empty script, which exits 0 having installed nothing.
forward "gea forwarder: a failed download is an error, and runs nothing" missing-stub.sh file
if [ "$rc" -ne 0 ] && [ ! -e "$ran" ] && grep -qF "could not download $GEA_URL" "$out"; then
    ok
else
    fail "wanted a refusal naming the download, got exit $rc"
fi

if [ "$fails" -ne 0 ]; then
    printf '%s installer test(s) failed\n' "$fails"
    exit 1
fi
printf 'all installer tests passed\n'
