# Formatting output

A command that prints a resource prints a table on a terminal and tab-separated
columns in a pipe. For a script, choose a machine format.

## --json FIELDS

Comma-separated fields, in the API's own snake_case names. Bare `--json` lists the
fields a command has, with their types, without contacting the server. A field that
does not exist is a usage error that suggests the nearest one. JSON is pretty-printed
on a terminal and one line per document in a pipe.

A stream (`fjo notification watch`) prints each item as it comes: one compact JSON object
per line, on a terminal too. `--jq` and `--template` run on each item, and `--csv` writes
its header once.

`fjo schema` prints the fields of the commands at once, as JSON. It leaves out the
`fjo raw` operations; a bare `--json` on one lists its fields.

## --csv FIELDS

The same fields as `--json`, written as CSV: a header row of the names in the order
given, then one row per item. Strings are written as they are, numbers and booleans as
their literals, null as an empty cell, and arrays and objects as compact JSON. Cells
holding a comma, a quote or a line break are quoted. A text cell starting with `=`, `@`, a
tab or a line break, or with `+` or `-` followed by `(`, `=`, `!`, `|` or `@`
(`+SUM(A1)`), is written with a leading `'`, so a spreadsheet shows it as text instead of
running it as a formula. A reaction (`+1`), a negative number or a branch called
`-fix-branch` is written as it is. Bare `--csv` lists the fields.
`--csv` cannot be combined with `--json`, `--jq` or `--template`, nor with `--dry-run` on a
command that can write.

## --jq EXPR

A jq expression over the JSON, after `--json` has selected fields. Strings print raw,
anything else as compact JSON, one result per line. Without `--json`, the expression
sees the whole document.

## --template TMPL

A Go template over the JSON, with gh's helper functions (`tablerow`, `timeago`,
`color`, …). Without `--json`, the template sees the whole document.

## Lists, --limit and --page

A list shows its first 30 items. `--limit N` (or `-L N`) shows N, across as many pages
as that takes; `--paginate` follows the list to its end. `--page N` shows the Nth
slice of `--limit` items: `--page 2 --limit 30` is items 31 to 60. A few short lists,
such as the files of a pull request, are shown whole unless `--limit` or `--page` is
given. A command that is not a list refuses `--page`. For `fjo raw`, `--page N` goes after the
operation and is the server's own page N.

`pr list` and `repo list` filter some of their rows here rather than on the server
(`--head`, `--search`, `--fork`, `--topic`, …), and count their pages in the rows that
match: `--page 2` is the second `--limit` matching rows, so `--page 1` is exactly what
the list shows without `--page`.

## The --dry-run report

`--dry-run` stops at the first write and prints it, then exits 0:

    Dry run: would send POST https://git.example.org/api/v1/repos/o/r/issues
      {
        "title": "…"
      }
    Dry run: stopped at the first write; any later steps are not shown

The last line is there because the steps after a write usually need its answer: `fjo pr
create` sets labels on the pull request it has just created. A command given several
targets shows the first write for each. The git commands it withholds look like this:

    Dry run: would run git push origin HEAD:refs/for/main/topic

A `GET` is a read, except to the runner registration token routes and `/user/activate…`,
where Forgejo answers by creating a token or confirming an account: those are withheld
too. Other pages are fetched, and a page is a visit: `fjo web` on an issue, a pull
request or a repository marks its notifications read, in a dry run too.

Values under secret-looking keys (`password`, `token`, `secret`, …), in a body or in a
query, and any
`user@` or `user:password@` in URLs are masked, all of it, since a token is often written
where a user name goes. Everything from the host's start to a URL's last `@` is masked,
since a password may hold `/`, `?` or `#`: a URL with an `@` in its path or query
(`https://host/o/r/src/a@b`) shows as `https://<redacted>@b`. The one exception is an `ssh://` login name with no password
(`ssh://git@host/…`), which is not a credential and is kept so the remote stays
recognisable. A URL, or each URL of a list, under a key ending in `url` or `urls` or
containing `webhook` that points anywhere but the instance shows only
`scheme://host/<redacted>`: for Slack, Discord and the like the path is the secret. Free
text is not searched for anything but URLs: a password written in an issue's body or a
commit message is shown as typed. With `--json` or `--jq` the report is JSON instead:

    {"dry_run":true,"requests":[{"method":"POST","url":"…","body":{…}},{"command":"git push …"}],
     "stopped_at_write":true}

`stopped_at_write` is false when the command would have finished without stopping, and
`"partial":true` is added when it failed after withholding a write. Stdout
then carries that report and nothing else: it is printed even when nothing would
be sent (`"requests":[]`), `--jq` always runs on it, and what the command
itself prints goes to stderr.

A JSON body is shown as JSON, a form as a list of `[name, value]` pairs (a form can repeat a
name), and an upload as a sentence describing it.

The report goes to stdout, or into the file `--output` names.

A command that only reads prints its ordinary output under `--dry-run`, and its `--json` keeps
its ordinary meaning: a bare `--json` still lists its fields. That is decided per invocation:
`notification list --mark-read` writes, and `fjo api` or `fjo web` with GET or HEAD reads.
