# Upgrading

What to check in scripts and habits when you move to a new version. [CHANGELOG.md](../CHANGELOG.md) lists everything else.

## From 0.3.x to 0.4.0

**Do not use 0.3.5 or older on the same configuration afterwards.** Version 0.4.0 keeps settings per host in `hosts.toml` (TLS, headers, SSH keys). Older versions delete those when they save that file, for example on `fjo auth switch`.

### Which server and which login

- **`FJO_USER`, then `FORGEJO_USER`, chooses the login** when `--login` is not given. Requests used to go out as the active login all the same. A name that is no login of that host stops the command with exit 2.
- **`git` over HTTPS uses the login you chose** with `--login` or `FJO_USER`. It used to get the token of the active one.
- **`fjo` stops where it cannot tell which server is meant**: two saved hosts with one hostname, or remotes of equal rank on different instances. Name it with `--host`, or run `fjo repo set-default OWNER/NAME --host HOST` once. This includes `repo create` and `repo clone OWNER/NAME`.
- **A pasted URL is acted on at the server it names.** Its host used to be ignored.
- **A redirect to another server is refused** for writes and API reads, since the answer would not be your server's. Downloads still follow one.

### Exit codes

- **1, no longer 2,** when Forgejo answers with success and leaves a change out, and when `pr clean` finds the pull request in use again.
- **1, no longer 0,** when Forgejo records a review in another state than the one you asked for (`pr review`, `submit`, `dismiss`, `undismiss`).
- `fjo help exit-codes` has the whole list.

### Names

- **Delete, rename and unprotect take the exact name**, upper and lower case included. This goes for labels, milestones, releases, branches and the rest.
- **`issue list` refuses a label or milestone the repository does not have.** Forgejo ignores such a filter and lists everything.
- **Download patterns read `[a-z]` and `{a,b}`.** Put a backslash before such a character to mean the character itself: `-p '*\[1\].pdf'`.

### Commands

- **`alias set` needs `--clobber`** to replace an alias. An alias called like a command, such as `doctor`, no longer runs in its place; each run says how to rename it.
- **`run logs` prints no timestamps** unless you pass `--timestamps`.
- **`branch delete` needs `--close-prs`** for a branch that open pull requests come from or go into, because Forgejo closes them with it.
- **`pr edit` changes labels only with a token that has `write:issue`.**
- **`completion SHELL` prints a script that runs `fjo` on each TAB**, for names from your instance. `--static` prints the kind there was before.
- **`issue create -T` asks the fields of a YAML form.** It used to start from an empty body. Without a terminal, `fjo issue template view NAME > form.md` writes the form, and `issue create -T NAME -F form.md` reads it back.
- **`quota status` prints one line for a rule on several subjects** when piped, and `admin quota group users` has a third column. `--json` is unchanged. `quota rules edit` refuses an edit that names nothing.

Pipe `--json`, `--csv` or `--jq` rather than the columns into scripts; the columns may change in any version.
