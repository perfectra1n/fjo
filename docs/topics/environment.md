# Environment variables and global flags

Every global flag works with every command, before or after the command name:
`fjo --repo o/r pr list` and `fjo pr list --repo o/r` are the same command.

## Global flags

    --host HOST            the Forgejo instance (also --hostname)
    --login USER           the account on that instance
    -R, --repo OWNER/NAME  the repository: owner/name, host/owner/name, or a URL
    --cwd DIR              run git in DIR: find the checkout there, and resolve a clone,
                           worktree or --source directory against it
    --json [FIELDS]        machine output; bare --json lists the fields
    --csv [FIELDS]         the same fields as CSV; bare --csv lists them
    -q, --jq EXPR          filter the JSON with a jq expression
    -t, --template TMPL    format the JSON with a Go template
    --limit N              at most N items, across pages
    --page N               page N of a list, --limit items to a page
    --paginate             follow pagination to the last page
    --dry-run              show the writes the command would make, and make none
    --no-input             never prompt or open an editor; fail with what to pass instead
    --output FILE          write the output to FILE
    --color WHEN           auto, always or never
    --sudo USER            act as another user (administrators)
    --otp CODE             a two-factor code, sent as X-FORGEJO-OTP
    --no-retry             send each request once
    --max-retries N        retry a retryable failure at most N times
    --insecure-skip-tls-verify
                           do not verify the server's TLS certificate
    --debug                print context and request details to stderr
    --force                allow binary output on a terminal

`--dry-run` sends the requests that only read and stops at the first one that would
change something, printing it instead (see `fjo help formatting`). An expiring OAuth
token is still refreshed, and a lapsed web session still signed in, because the dry
run's own reads need them; nothing else is sent.

## Environment variables

An empty variable counts as unset, so an empty `FJO_HOST` falls through to `FORGEJO_HOST`.
Two kinds of variable are the exception, because for them empty is an answer:

- The three switches, `FJO_PROMPT_DISABLED`, `FJO_NO_COMPAT_NOTES` and `FJO_CONTAINER`,
  are on when set to anything but `0`, the empty string included.
- The pager variables. An empty `FJO_PAGER` or `PAGER` means "no pager", deliberately,
  the same rule git uses: paging is off, and neither the next variable nor config.toml
  is consulted. An empty `LESS` (or `LV`) is a choice of no options, and is kept rather
  than replaced with fjo's `FRX`.

    FJO_HOST, FORGEJO_HOST   the instance, overriding the checkout and hosts.toml
    FJ_FALLBACK_HOST         a last resort: the instance when no flag, FJO_HOST/FORGEJO_HOST,
                             checkout remote or hosts.toml entry names one (the `fj` client
                             reads it too)
    FORGEJO_SERVER_URL       the same last resort after FJ_FALLBACK_HOST, inside Forgejo
                             Actions (FORGEJO_ACTIONS=true) only: the instance the job runs on
    FJO_TOKEN, FORGEJO_TOKEN an access token, used instead of stored credentials
    FJO_USER, FORGEJO_USER   the account, like --login
    FJO_REPO, FORGEJO_REPO   the repository, like --repo
    FJO_CONFIG_DIR           where config.toml and hosts.toml live
    FJO_CREDENTIAL_STORE     where tokens are kept: keyring, file or env
    FJO_WEB_SESSION          a web session exported with `fjo auth export --web`, for CI
    FJO_EDITOR               the editor, overriding everything below
    FJO_PAGER                the pager, overriding PAGER and config.toml; empty: no pager
    FJO_PROMPT_DISABLED      switch: never prompt, like --no-input
    FJO_FORCE_TTY            format for a terminal even when piped; a number sets the width
    FJO_ERROR_FORMAT         how failures are reported on stderr: text or json
    FJO_NO_COMPAT_NOTES      switch: hide notes about values newer than this build
    FJO_CONTAINER            switch, set by the container image: `fjo upgrade` says to pull
    XDG_CONFIG_HOME          the configuration directory's parent, when FJO_CONFIG_DIR is unset
    XDG_DATA_HOME            where `fjo upgrade` installs shell completions
    NO_COLOR                 no colour
    CLICOLOR_FORCE           colour even when piped; CLICOLOR=0 turns automatic colour off
    COLUMNS                  the terminal width, when it cannot be measured
    GIT_EDITOR, VISUAL, EDITOR
                             the editor, in git's order; see "The editor" below
    PAGER                    the pager, when FJO_PAGER is unset; empty: no pager
    BROWSER                  the browser for --web, when config.toml names none

## The editor

`-e/--editor`, and every other editor fjo opens, runs the first of:

    FJO_EDITOR → editor in config.toml → GIT_EDITOR → git config core.editor
      → VISUAL → EDITOR → vi (notepad on Windows)

fjo's own two settings come first; the rest is git's documented order, so an editor set
up for commit messages is the one fjo opens too. An empty variable is skipped.

It runs on the terminal even when stdout is a pipe. With no terminal at all, an editor
chosen with FJO_EDITOR, config.toml, GIT_EDITOR or core.editor still runs (it may be one
that needs none, such as `code --wait`); VISUAL, EDITOR and the `vi` fallback do not,
since CI images export the first two as a matter of course: fjo asks for -b/--body or
-F/--body-file instead.

## Errors as JSON

With `FJO_ERROR_FORMAT=json` a failure prints one line of JSON on stderr instead of
text. The exit code does not change (see `fjo help exit-codes`), and stdout is untouched:

    {"error":{"code":4,"kind":"authentication","message":"…","status":401,"request":"GET /api/v1/user","detail":"…"}}

`kind` is one of failure, usage, update_available, authentication, not_found, network,
server, pending and cancelled, one per exit code. `status` and `request` are present
when the failure was an answer from Forgejo. `detail` is the full text report, including
what to do. Any other value is ignored: fjo warns about it once, on stderr, and reports
the failure as text with its usual exit code.
