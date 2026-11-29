# Sourced (`. .mise/forge.sh`) by every mise task that is inherently about ONE of the
# two tools this workspace builds. Not a task and not meant to be run.
#
#   FORGE=forgejo   fjo, the Forgejo CLI (the default)
#   FORGE=gitea     gea, the Gitea CLI
#
# Both tools are members of one Cargo workspace, so most gates (fmt, clippy, test,
# deny) simply run workspace-wide and never read this. What cannot is anything that
# names a binary, a generator or a spec: codegen, update-spec, spec-diff, itest,
# coverage-check, budget-check and the dist-* tasks. Those source this file and use
# the names below instead of spelling out `fjo`, so there is one task definition and
# the forge is a parameter:
#
#   FORGE=gitea mise run codegen-check
#
# POSIX sh, because the tasks that source it run under sh on Linux and under Git Bash
# on Windows runners.

FORGE="${FORGE:-forgejo}"

case "$FORGE" in
  forgejo)
    TOOL=fjo
    TOOL_UPPER=FJO
    FORGE_NAME=Forgejo
    # The cargo alias in .cargo/config.toml that runs this forge's generator.
    XTASK=xtask
    # Every workspace package this tool is built from or tested by.
    PACKAGES="forgejo-core forgejo-model forgejo-client fjo-raw fjo fjo-itest xtask"
    ;;
  gitea)
    TOOL=gea
    TOOL_UPPER=GEA
    FORGE_NAME=Gitea
    XTASK=xtask-gea
    PACKAGES="gitea-core gitea-model gitea-client gea-raw gea gea-itest xtask-gea"
    ;;
  *)
    echo "error: FORGE must be 'forgejo' or 'gitea', not '$FORGE'." >&2
    exit 2
    ;;
esac

# $PACKAGES as cargo's `-p a -p b ...`.
PACKAGE_FLAGS=""
for _p in $PACKAGES; do
  PACKAGE_FLAGS="$PACKAGE_FLAGS -p $_p"
done
unset _p

export FORGE TOOL TOOL_UPPER FORGE_NAME XTASK PACKAGES PACKAGE_FLAGS
