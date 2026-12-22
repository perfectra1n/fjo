# Environment variables and global flags

Every global flag works with every command, before or after the command name:
`fjo --repo o/r pr list` and `fjo pr list --repo o/r` are the same command.

## Global flags

    --host HOST            the Forgejo instance (also --hostname)
    --login USER           the account on that instance
    -R, --repo OWNER/NAME  the repository: owner/name, host/owner/name, or a URL
    --cwd DIR              run git in DIR: find the checkout there, and resolve a clone,
                           worktree or --source directory against it; other files
                           stay relative to the shell's directory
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
                           do not verify the server's TLS certificate, for this
                           command
    --debug                print context and request details to stderr
    --force                allow binary output on a terminal

`--dry-run` sends the requests that only read and stops at the first one that would
change something, printing it instead (see `fjo help formatting`). An expiring OAuth
token is still refreshed (and saved), and a lapsed web session still signed in, because
the dry run's own reads need them; nothing else is sent, or written to fjo's files.

`--no-input`, `FJO_PROMPT_DISABLED`, `prompt = "disabled"` in config.toml and `--dry-run`
also stop git from asking for a password or a passphrase: a clone or a push that would
have asked fails instead. Credential helpers still answer, fjo's own included. ssh is
told to use its batch mode unless you chose the ssh command yourself (`GIT_SSH_COMMAND`,
`GIT_SSH` or `core.sshCommand`). `fjo auth login --web` needs a person at the browser,
so `--no-input` refuses it.

## Which instance a command talks to

The first of these that says:

1. `--host`, then `FJO_HOST`, then `FORGEJO_HOST`. Of a checkout's remotes, only the
   ones on that instance then count. With none there, a command that needs a repository
   stops and asks for `-R owner/name`: the checkout's repository is not one on the
   instance you named. A job's own checkout is taken to be on it, since the runner may
   reach the instance under another address than you do.
2. The host in `-R host/owner/name`, or in `FJO_REPO` or `FORGEJO_REPO`.
3. In a Forgejo Actions job (`FORGEJO_ACTIONS=true`) with a token in the environment:
   `FORGEJO_SERVER_URL`, the instance the job runs on. In a checkout whose remote is
   another instance fjo knows, fjo stops and asks for `--host` rather than send the token
   there.
4. The checkout's remote, if it is on a host in hosts.toml.
5. hosts.toml: the active host, or the only one.
6. `FJ_FALLBACK_HOST`, then a job's `FORGEJO_SERVER_URL`.

A host that is not in hosts.toml is used only with a token, or `FJO_WEB_SESSION`, in the
environment, only when step 1, 3 or 6 names it, and is never saved. With neither, the
last-resort variables are passed over, and a value that is not a host is passed over
with a warning.

A host that only step 2 names has to be in hosts.toml, token or no token: `-R` takes a
pasted URL, and a link somebody sent you must not be able to collect your token. Name
the host with `--host` to use it anyway.

A host is named as `HOST`, `HOST:PORT`, `HOST/PREFIX` for an instance under a path, or
its full URL. In a repository's address, what comes before owner/name is matched against
the instances fjo knows, the longest prefix first; `-R https://example.org/git/o/r` is
never `o/r` on the instance at the root of example.org. A host named with `https://` is
not used over http because hosts.toml has it that way, nor the reverse: fjo stops, and
`fjo auth login --host https://HOST` changes what hosts.toml has.

The `fjo auth` commands are about an instance, not a repository. They read no checkout,
and refuse a `-R` or `FJO_REPO` that names a different instance from the one they are
about.

## Which login a command acts as

The first of these that says: `--login`, then `FJO_USER`, then `FORGEJO_USER`, then the
host's active login, or its only one. A name that is no login on the host stops the
command, whichever of them it came from: fjo never takes another account instead. The
variables choose among saved logins, so on a host that has none, as in a job with only a
token, they are ignored.

`fjo auth login`, `logout`, `switch`, `token` and `export` go by `--login` alone, and so
does `fjo auth git-credential`: git runs it, and a variable set for something else must not
change who a push is from. `fjo auth status` and `fjo doctor` say when a variable chose.

The git that a command runs, as `fjo repo clone`, `fjo pr checkout` and `fjo wiki clone` do,
is told the login that `--login` or a variable chose (`git -c credential.URL.username=NAME`),
so over HTTPS it uses that account too. Nothing of this is kept: a `git push` you run in that
clone later uses the host's active login. To keep another one there, run
`git config credential.URL.username NAME` in the clone.

## Where a token in the environment is sent

It does not say which instance it is for. fjo sends it to one: the host the command
talks to, by the steps above. In a Forgejo Actions job that is the job's own instance
unless you name another in step 1 or 2. `FJO_CREDENTIAL_STORE` makes no difference to
this. `FJO_WEB_SESSION` follows the same rule. What fjo read from the environment, and a
session renewed with it, is never written to hosts.toml or the keyring.

The token the runner makes for each job is for the job's instance only, and naming
another does not send it there: fjo uses a login stored for that host, or stops and asks
for `FJO_TOKEN`. The runner exports that token as `FORGEJO_TOKEN` and `GITHUB_TOKEN`
alike, which is how fjo knows it; a `FORGEJO_TOKEN` your workflow sets to something else
is yours, and so is any `FJO_TOKEN`. A step that sets `GITHUB_TOKEN` alone, to a token for
github.com say, makes the two differ as well, so give such a step no other host, or set
`FJO_TOKEN`:

    - run: fjo --host codeberg.org release create v1.0 -R owner/name
      env:
        FJO_TOKEN: ${{ secrets.CODEBERG_TOKEN }}

`fjo auth status` checks the other hosts with their stored tokens only. `fjo auth
git-credential`, which git asks about every remote it meets, gives the environment's
token only to the host the environment names: steps 1, 3 and 6, and never a host taken
from hosts.toml. When several instances share an address, it answers only if git says
which path it is asking about; `fjo auth setup-git` sets that up. A remote that names an
account (`https://bot@HOST/...`) gets the token of that login, or none and git asks; the
active login's is for remotes with no name, or one that is nobody's (`git`, `oauth2`,
`token`, `x-access-token`, `fjo`).

A token goes to the instance's own address and path prefix only. An instance at the root
of an address owns every path there except those of the other instances in hosts.toml;
with only the root configured it owns the whole address, so add each of several
instances that share one. A redirect that leaves the instance is followed only for a
download (a release file, an archive, a log, which it may keep in object storage) and for
a read with `fjo api`, which warns: without the token and any `-H` header. For anything
else it is an error, since another server's answer is not the instance's. If the
instance has moved, log in to its new address.

An instance that redirects `http://` to `https://`, on the same port or from 80 to 443,
is still the same one. `fjo auth login` asks for that before it sends anything, logs in
there and saves the `https://` address. A host saved with `http://` before sends each
request, token included, over the open network first; fjo warns, with the login that ends
it. Where there is only `http://`, every way of logging in warns, except on this machine.

## Instance settings

How to reach an instance is kept on its entry in hosts.toml and used by every command
that talks to it: the API, the web session, and git's clone, fetch and push of its
repositories. Set one with `fjo config set KEY VALUE --host HOST`:

    ca_file        PEM CA certificate(s) to trust, on top of the system's (git: alone)
    client_cert    PEM client certificate, for an instance that requires one
    client_key     its unencrypted PEM key, when not inside client_cert
    headers        "Name: value" sent with every API and web request (never to git)
    insecure       true: skip certificate checks for this instance (prefer ca_file)

`fjo auth login` takes `--ca-file`, `--client-cert`, `--client-key` and `--header` for
the first login, which already needs them, and stores them when it succeeds. A `$NAME` in
a header is read from the environment by each command and is never written to disk.

They are the instance's alone, by the rule for its token above: another instance on the
same address gets none of them, and a download redirected off the instance is fetched
without the headers and the client certificate, trusting the system's CAs only. git
follows no redirect at all for an instance with a certificate setting, since it would
take the setting along; update a remote that still uses a renamed repository's old
address.

A proxy (`HTTPS_PROXY`, `HTTP_PROXY`, `ALL_PROXY`, or the system's) with an `https://`
address is reached over TLS too, and fjo has one TLS configuration for a request. A host
with `ca_file`, `client_cert` or `insecure` set is therefore refused through one, rather
than have the proxy vouched for or handed the client certificate: give the proxy an
`http://` address, or list the host in `NO_PROXY`. `--insecure-skip-tls-verify` covers
the proxy as well. git keeps a proxy's TLS settings apart (`http.proxySSLCAInfo` and the
rest).

git takes `ca_file` differently from fjo: as its whole CA bundle for the instance
(`http.<root>.sslCAInfo`), in place of the system's CAs rather than beside them. A file
holding only a private CA is enough for fjo's own requests, but for git it must hold
every CA the instance's certificate chains to. `fjo config set ca_file` says so.

`ssh_host`, set the same way, is the name the instance goes by in SSH remotes, such as a
`Host` alias in `~/.ssh/config`, which fjo does not read. A remote on that name then
belongs to the instance, and the SSH remotes fjo adds use it. Two hosts cannot have the
same one, port included; a remote on a name that two go by in an edited hosts.toml is
refused, naming both, until `--host` says which. `git_protocol` in
config.toml (`https` or `ssh`, for every host or one) chooses which kind those are.

Two instances on one hostname, on two ports or under two path prefixes, look the same in an SSH
remote. In such a checkout a command about a repository stops and names both hosts, rather than
taking the active one. `--host`, `FJO_HOST` or `-R HOST/OWNER/NAME` say which for one command, and
`ssh_host` for good. Any `-R`, a repository given as an argument, and a repository's path in
`fjo api`, `fjo raw` or `fjo web` count as one. A command about no repository, such as
`fjo api user` or `fjo api repos/search`, uses the active host.

A checkout with two remotes of the same rank (neither is `upstream`, `forgejo`, `codeberg` or
`origin`, say) on two instances is treated the same way: `--host` says which for one command, and
`fjo repo set-default OWNER/NAME --host HOST` for good. That goes for `fjo repo create`,
`fjo repo clone OWNER/NAME` and `fjo repo view OWNER/NAME` as well.

A header value written `$NAME` (or `${NAME}`) is read from the environment variable NAME
each time fjo runs, and is never written to disk; put it in single quotes, or the shell
fills it in first. An unset variable drops the header with a warning. Any other value is
stored in hosts.toml. `fjo config get headers` shows `$NAME`, or `<set>`, never a value.

`http_timeout` in config.toml (globally or per host) is how long a request may go with
nothing moving in either direction before it fails: `30s`, `2m`, or `0` for no limit, the
default. It is not a limit on an upload or download as a whole. A few seconds can still be too
short for one on a very slow line, where the system holds what it has taken for as long before
it takes more, and for slow work on the server, since the wait for the answer counts. A read that ran into it is tried again as after
any lost connection, and fjo says so each time.

### Several fjo at once

A save reads the file again and applies only what the command changed, so commands that
run at the same time keep each other's changes. They take turns with a lock file beside
the one they save (`.hosts.toml.lock`, `.config.toml.lock`); one that waits longer than
five seconds fails, names the process it waited for and saves nothing. A host or login
that was logged out meanwhile stays logged out.

config.toml and hosts.toml may be links: a save changes the file a link leads to, and the
lock is beside that. If that file or its directory is read-only, as a secrets manager
leaves it, fjo reads it and never writes: a command whose purpose is to change it fails,
and one that would only have kept a renewed session warns and goes on.

### Beside an older fjo

fjo 0.3.5 and older keep only the keys they know when they save hosts.toml, which a login,
a logout or a switch does. The settings above are then gone, and this fjo reaches the
instance as though they had never been set. Upgrade every copy that shares the
configuration, or set them again. config.toml keeps what an older fjo does not know, and
from this version on so does hosts.toml.

An older fjo does not know a login that signs with an SSH key either. It sends what is
stored for it, the key file's path and the key's fingerprint, to that instance as if it
were a token, or hands it to git as the password, and is refused. Neither is a secret.

## Environment variables

An empty variable counts as unset, so an empty `FJO_HOST` falls through to `FORGEJO_HOST`.
Two kinds of variable are the exception, because for them empty is an answer:

- The three switches, `FJO_PROMPT_DISABLED`, `FJO_NO_COMPAT_NOTES` and `FJO_CONTAINER`,
  are on when set to anything but `0`, the empty string included.
- The pager variables. An empty `FJO_PAGER` or `PAGER` means "no pager", deliberately,
  the same rule git uses: paging is off, and neither the next variable nor config.toml
  is consulted. An empty `LESS` (or `LV`) is a choice of no options, and is kept rather
  than replaced with fjo's `FRX`.

    FJO_HOST, FORGEJO_HOST   the instance, overriding the checkout and hosts.toml; see
                             "Which instance a command talks to" above
    FJ_FALLBACK_HOST         a last resort: the instance when nothing else names one; it needs
                             a token (the `fj` client reads it too)
    FORGEJO_SERVER_URL       inside Forgejo Actions (FORGEJO_ACTIONS=true) only: the instance
                             the job runs on, and where the job's token goes
    FORGEJO_REPOSITORY, GITHUB_REPOSITORY
                             inside Forgejo Actions only: the repository whose checkout is
                             taken to be on the instance --host or FORGEJO_HOST names
    FJO_TOKEN, FORGEJO_TOKEN an access token, used when none is stored for the account; see
                             "Where a token in the environment is sent" above
    GITHUB_TOKEN             never used as a token; equal to FORGEJO_TOKEN in a Forgejo
                             Actions job, it says that one is the job's own
    FJO_USER, FORGEJO_USER   the account, where --login names none; see "Which login a command
                             acts as" above
    FJO_REPO, FORGEJO_REPO   the repository, like --repo
    FJO_CONFIG_DIR           where config.toml and hosts.toml live
    FJO_CREDENTIAL_STORE     where tokens are kept: keyring, file or env
    FJO_WEB_SESSION          a web session exported with `fjo auth export --web`, for CI
    FJO_EDITOR               the editor, overriding everything below
    FJO_PAGER                the pager, overriding PAGER and config.toml; empty: no pager
    FJO_PROMPT_DISABLED      switch: never prompt
    FJO_FORCE_TTY            format for a terminal even when piped; a number sets the width
    FJO_ERROR_FORMAT         how failures are reported on stderr: text or json
    FJO_NO_COMPAT_NOTES      switch: hide notes about values newer than this build
    FJO_CONTAINER            switch, set by the container image: `fjo upgrade` says to pull
    FJO_COMPLETE             set by the scripts `fjo completion` prints, to ask fjo for the
                             completions of a command line; not for setting by hand
    XDG_CONFIG_HOME          the configuration directory's parent, when FJO_CONFIG_DIR is unset
    XDG_DATA_HOME            where `fjo upgrade` installs shell completions
    NO_COLOR                 no colour
    CLICOLOR_FORCE           colour even when piped; CLICOLOR=0 turns automatic colour off
    COLUMNS                  the terminal width, when it cannot be measured
    GIT_EDITOR, VISUAL, EDITOR
                             the editor, in git's order; see "The editor" below
    PAGER                    the pager, when FJO_PAGER is unset; empty: no pager
    BROWSER                  the browser for --web, when config.toml names none
    SSH_AUTH_SOCK            the ssh-agent that a login made with --ssh-agent-key signs with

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

When a command had several targets, or a step failed after its main write, `failed`
lists each failure (`target`, `code`, `reason`, and `request` and `server_message` when
there are any) and `not_tried` the targets the command ended before.
