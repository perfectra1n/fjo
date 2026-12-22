# Output

`fjo` copies `gh`'s output contract deliberately, because that contract is what makes a CLI scriptable and because a great many people already have it in their fingers. This document records the contract, and — more importantly — the three places we **deliberately differ**, so those differences do not later look like bugs. Divergences that are about *flags* rather than about output live in [gh-differences.md](gh-differences.md).

## The pipeline

```
Value ─> project (--json: keep requested top-level keys)
       ─> jq   (--jq: jaq, in-process)
       ─> render (--template | JSON | Table/TSV)
```

Projection happens **before** jq, matching `gh`. So `--json state --jq '.[].number'` yields nulls: `number` was projected away before jq ran. That is surprising exactly once, and it is `gh`'s behaviour, so we keep it.

## Terminal versus pipe

| | terminal | piped |
| --- | --- | --- |
| Table | space-padded columns, dim underlined header, `Showing N of M` banner | **TAB-separated, no header, no padding, no truncation, empty cells preserved** |
| JSON | pretty-printed, except a stream's items (`notification watch`): one line each | compact |
| Colour | on unless disabled | off unless forced |
| Pager | used | never |

Control characters in the data are made visible on a terminal: an issue title holding an escape sequence prints as `^[[2J` instead of clearing the screen. This holds for everything fjo prints on a terminal, whether a table, a view, a body from `fjo api` or an error message; `--json` spells them `\u001b`, which is the same string. Colour codes pass while colour is on, so a title can still colour itself. A pipe and an `--output` file get the bytes unchanged. To write your own colours, use the template functions `color` and `autocolor`, or pipe the `--jq` output.

The piped form is a stable interface. `fjo pr list | cut -f2` works, and empty cells stay empty rather than collapsing, so column positions never shift.

A file named by `--output` always gets the piped form, whatever the terminal and whatever `CLICOLOR_FORCE` or `FJO_FORCE_TTY` say, and colour only with `--color always`: it is read by a program, so `fjo pr diff 5 --output fix.patch` is a patch `git apply` takes and `fjo pr list --output prs.tsv` is the TSV above. A file is replaced only once the whole answer has arrived, so one cut short leaves it as it was; a FIFO or a device is written as the answer arrives. Notes and prompts still go to the terminal on stderr.

A file that cannot be written (a missing directory, no permission) is refused before anything is sent, exit 2. The file is created or replaced only when there is something to write, so a command that fails leaves it as it was. If printing fails after a write all the same (a full disk, a `--jq` that does not fit the answer), the error says the command itself succeeded and names what it made.

Environment:

- `NO_COLOR` (any non-empty value) or `CLICOLOR=0` disables colour.
- `CLICOLOR_FORCE` (set and not `0`) forces it even when piped.
- `FJO_FORCE_TTY`: an integer is an absolute width; a value ending in `%` is a percentage of the real width; any other non-empty value forces terminal behaviour with no width override.
- `FJO_PAGER` → `PAGER` → `fjo config get pager`. Skipped when not a terminal, when the variable that answers is set but empty (`PAGER=` turns paging off rather than falling through to the config), or when the command is literally `cat`. `LESS=FRX` is injected only if `LESS` is unset; an empty `LESS=` is kept.
- `FJO_NO_COMPAT_NOTES=1` silences the "your server sent a value this build does not know" note.

## Divergence 1: field names are snake_case

`gh` uses camelCase (`headRefName`, `isDraft`). We use snake_case (`head_branch`, `draft`).

This looks like we broke compatibility, and it is worth being precise about why we did not. `gh`'s camelCase is not a style choice — it is fidelity to GitHub's **GraphQL** schema, which is camelCase. `gh`'s actual rule is *"field names are exactly the API's field names."* Forgejo's REST API is snake_case. Applying `gh`'s rule to Forgejo therefore yields snake_case; copying `gh`'s *output* instead would be cargo-culting.

Two concrete payoffs:

1. **One expression works at every layer.** These are the same filter, and all three work:
   ```bash
   fjo api repos/{owner}/{repo}/pulls --jq '.[].head.ref'
   fjo raw repo list-pull-requests o r --jq '.[].head.ref'
   fjo pr list --json head --jq '.[].head.ref'
   ```
   Under camelCase, layer 1 passes the API through untouched (`head_repo`) while the other two would say `headRepo` — a permanent trap.
2. **Forgejo's own API documentation is directly usable.** Every snippet a user copies from the Forgejo docs or Swagger UI refers to snake_case names.

And a translation layer would have to be *bijective* for `--json` to round-trip. `html_url` → `htmlUrl` or `htmlURL`? `ssh_url`, `avatar_url`, `oid` all have contested camelizations. Zero translation means zero of those bugs.

There is deliberately **no `--json-case` flag**. If you need camelCase:

```bash
fjo pr list --json number,head_branch \
  --jq 'map(with_entries(.key |= (split("_") | .[0] + (.[1:] | map(. | ascii_upcase[0:1] + .[1:]) | join(""))))) '
```

## Divergence 2: bare `--json` prints to stdout and exits 0

`gh pr list --json` prints the valid field names to **stderr** and exits **1**. `fjo` prints them to **stdout** and exits **0**.

The reasoning: the user asked what fields exist and received a correct, complete answer. That is success, not failure. Treating it as an error makes the most natural discovery workflow impossible:

```bash
fjo pr list --json | fzf --multi | paste -sd,     # pick fields interactively
fjo pr list --json | grep -i url                  # what URL fields are there?
```

On a terminal the listing gains aligned type and description columns; piped, it is bare names, one per line, so the pipelines above work.

Field discovery also **short-circuits before any HTTP request**, so it needs neither authentication nor network. Asking what fields exist should not require a working token.

## Divergence 3: no `comfy-table`, and no box drawing

Output is space-padded columns with no borders, which is `gh`'s look. There is exactly one `Table` implementation, shared by the default human renderer and the `tablerender` template helper — two width algorithms would inevitably drift, and then `--template` output would not line up with default output for the same data.

Widths are computed with `unicode-width`, so CJK text and emoji align correctly rather than being counted as one column each.

## `--template`

Go `text/template` syntax, with `gh`'s helper functions: `tablerow`, `tablerender`, `timeago`, `timefmt`, `truncate`, `color`, `autocolor`, `join`, `pluck`, `hyperlink`.

```bash
fjo pr list --json number,title,head_branch,updated_at --template \
  '{{range .}}{{tablerow (printf "#%v" .number | autocolor "green") .title .head_branch (timeago .updated_at)}}{{end}}'
```

`tablerender` flushes the buffered rows. **If you forget it, `fjo` flushes automatically at the end of the template** — that omission is the single most common template mistake, and `gh` auto-flushes for the same reason.

A missing field evaluates to the empty string rather than erroring. Forgiving is correct here: a template is a display concern, and failing a whole command because one row lacked one field would be worse than printing a gap.

`timefmt` accepts a documented subset of Go layouts — `2006-01-02`, `2006-01-02 15:04:05`, `15:04`, and the names `RFC3339`, `RFC1123`, `Kitchen`, `DateOnly`, `TimeOnly`. Anything else is an error naming the supported set; full Go layout parsing is not attempted.

## `--jq`

`jaq` runs in-process, so **no `jq` binary is required**. Output rules match `jq`: a string result prints raw and unquoted, everything else prints as JSON, and multiple results print one per line. The filter is compiled once and reused across `--paginate` pages.

## Several targets, one document

This is the contract for a command that accepts several targets. Under `--json` it prints **one** JSON array: each target's document, in the order the targets were given, once the last is done. `--jq`, `--template` and `--csv` see that array, as they see a list's, so `--jq '.[].number'` and `--jq length` work as they do on `list`. A script reads one document rather than one per target.

With **one** target typed the output is that target's document, not an array of one, and a failure is that target's own error with its own exit code. Two names for the same target (`1 '#1'`) are acted on once but are still several typed, so they print an array. With several:

- Every target is checked before any is changed. When a check fails nothing is changed, and the error lists each failed check and says to run the whole command again.
- A target that fails while acting has no entry in the array: the array holds what succeeded, and the error then lists each failure, once, and says to run the command again for only those targets. When every target failed, nothing is printed on stdout.
- The exit code is the one the failures share (several targets not found exit 5, as one does), or 1 when they differ.
- A failure every later target would meet too stops the rest: the token refused or short of a scope (or a credential store or session that needs attention), the instance not reached (DNS, connection, TLS, timeout, an answer cut off partway, proxy, a refused redirect), a gateway before it failing (502, 503, 504), the rate limit, or a prompt left with Ctrl-C. What was done is printed, the targets that failed before it are named on stderr, each with the commands that finish it when it was partly done, as are the targets not tried, and the command exits with that failure's own code (4, 6, 7, 8, 130). A 403 or another 5xx does not stop the rest, since either can be about the one object a target named (an issue you may not delete, one the server cannot handle): it is listed with the other failures. Ctrl-C while targets are being acted on ends the command at once, as it ends any other (130): the array is not printed. Each target whose document is waiting for it is named on stderr as it is done (`done: 4`), so what was done is known then too. `fjo ci rerun` stops at a 403 and at every 5xx too, because the permission to rerun is the repository's, not one run's.
- Under `--dry-run`, when any target's write was withheld no array is printed: the dry-run report is the output.

- When the array cannot be made (a `--jq` that fails on it, as `.[].number + "x"` does), the targets are done all the same: the error names them and exits 1, not 2. The same holds for a single write: once it was sent, a failing filter is no usage error. A filter's or a template's syntax is checked before anything is sent.

The human view is printed per target as each one is done.

## Pagination

`--paginate` follows the collection to its last page; `--limit N` stops after N items in total, across all pages; `--slurp` (layer 1 only) wraps every page in one JSON array instead of printing each page's array in turn.

```bash
fjo api 'repos/{owner}/{repo}/issues' --paginate --jq '.[].number'
fjo api 'repos/{owner}/{repo}/issues' --paginate --slurp --jq 'length'
fjo issue list --limit 500
```

Every porcelain list reads `-L`/`--limit` and `--paginate` the same way: it shows 30 items by default, `-L N` or `--limit N` changes that, and `--paginate` with no limit shows the whole collection. The lists whose routes wrap each page in an object (`search`, the Actions lists) are walked page by page to the same rules. The lists [gh-differences.md](gh-differences.md#9-global-flags-gh-does-not-have) names under `--page` also take `--page N`, and every other command refuses it rather than quietly printing page 1.

Forgejo's specification declares **no `Link` header anywhere**, which is the mechanism the live API actually paginates with, so pagination is discovered at runtime and every signal is treated as optional. Iteration stops on the first of six rules:

| | rule |
| --- | --- |
| a | a `Link` header was present but has no `rel="next"` — authoritative |
| b | the page came back empty |
| c | no `Link` header at all, and this page is shorter than the **observed first page** |
| d | `X-Total-Count` is known and we have that many |
| e | the user's `--limit` is reached |
| f | 10,000 pages — a hard ceiling, which **errors** |

Two of those are subtle enough to be worth stating, because each was a real bug:

**Rule (c) compares against the observed first page, never the requested limit.** Forgejo clamps `limit` to `max_response_items` (default **50**) silently: no warning, no header, no error. Ask for 100, get 50. The intuitive rule — "a page shorter than what I asked for is the last page" — would see `50 < 100`, conclude it had everything, and stop. `--limit 100` on a repository with 300 issues would print 50 and exit 0, and nobody would notice until a script quietly stopped after the first fifty.

**Rule (f) errors rather than truncating.** Rules (a)–(e) all require the server to cooperate — to send a header, to run out of items, or to honour `?page`. An instance that ignores `?page` and re-serves page 1 forever, behind a proxy that strips both headers, satisfies none of them and the walk never ends. The ceiling exists to stop that of our own accord; it raises an error because quietly returning the first 10,000 pages would be exactly the silent data loss rules (a)–(e) exist to prevent, wearing a safety feature's clothes. If you legitimately need more than half a million items, that is what `--limit` is for, and the error says so.

## Exit codes

| code | meaning |
| --- | --- |
| 0 | success — **including an empty result set**, and a `--dry-run` that stopped at a withheld write |
| 1 | the answer is no (`user star --check`, `user watch --check`), or a generic failure, including a failed check (`pr checks`, `commit status`, `doctor`), failed CI (`ci`), a run of another commit than `run watch --expect-head` names, a change that Forgejo answered with success and did not make, or several targets that failed in different ways (failures that share a code exit with it, as a single target does) |
| 2 | usage error |
| 3 | a newer release is available (`upgrade --check`) — nothing failed |
| 4 | authentication or authorization required |
| 5 | not found |
| 6 | network or transport failure |
| 7 | server error (5xx) |
| 8 | rate limited, checks/CI still pending (`pr checks`, also for a required check that has not reported; `commit status`, `ci`), a wait that reached its `--timeout` (`run watch`, `run logs --follow`, `workflow run --follow`), or no CI run appeared in time (`ci watch`) — all mean "no result yet; wait and retry" |
| 130 | interrupted |

A command given several targets ends with the code its failures share, or 1 when they differ; the failures that stop it before the rest are tried (see "Several targets, one document" above: credential, transport, a 502/503/504 gateway error, rate limit, a prompt left with Ctrl-C) end it with their own code instead. A 403 or another 5xx on one target does not stop the others.

0, 1, 2 and 4 match `gh`, which gives 3 no meaning. An empty list is success: `fjo pr list --json number` on a repository with no open pull requests prints `[]` and exits 0, so `if fjo pr list ...` tests reachability rather than emptiness.

3 is the one code that is neither success nor failure. `fjo upgrade --check` exits 0 when the running binary is the newest release and 3 when a newer one exists, and it needs a code of its own for that: 1 is also what an unreadable release list exits with, so a script that took 1 to mean "there is an update" would act on a broken check as though it were an answer. With 3, the three outcomes stay apart:

```bash
fjo upgrade --check; case $? in 0) ;; 3) fjo upgrade ;; *) echo "could not check" >&2 ;; esac
```

A check that fails keeps the ordinary codes — 6 when github.com could not be reached, 8 when GitHub rate-limited the request, 1 otherwise — and is never reported as "up to date".

`SIGPIPE` is restored to its default disposition at startup, so `fjo pr list | head -1` exits 0 silently instead of panicking with "failed printing to stdout". A command that made something and then met a failure reports that failure, with its exit code, even when what it made could not be printed: a reader that has gone away, or a `--jq` that fails on it.

## `--output`

`--output FILE` writes to FILE whatever the command would have written to stdout — the table, the document, the URL, the log — and nothing reaches stdout. Porcelain commands write there through the one output facade, so a new command honours it without trying. The file is opened once per run, on the first write, so a command that prints several things keeps all of them, and a command that fails before printing leaves an existing file untouched. Notes and warnings still go to stderr. The path is relative to the shell's directory, not to `--cwd`.

## `--csv`

`--csv FIELDS` selects fields exactly as `--json FIELDS` does, against the same field table, and writes them as CSV: a header row of the names in the order given, one row per item, RFC 4180 quoting, `\n` line endings, and a leading `'` on any text cell a spreadsheet would run as a formula: one starting with `=`, `@`, a tab or a line break, or with `+` or `-` followed somewhere by `(`, `=`, `!`, `|` or `@` (`+SUM(A1)`, `-cmd|' /C calc'!A0`). A reaction (`+1`, `-1`), a negative number or a branch called `-fix-branch` is written as it is. A string cell is written as is, a number or boolean as its literal, `null` as an empty cell, and an array or object as compact JSON. A row whose only cell is empty is written as `""`, not as a blank line. Bare `--csv` lists the fields, like bare `--json`. It is an encoding of the one pipeline (`output::Encoding`), so every command with `--json` has it. It cannot be combined with `--json`, `--jq` or `--template`, or with `--dry-run` on a command that can write.

## `--dry-run`

The report of a dry run goes to stdout (or into the `--output` file, like any other output), after the command stops: one `Dry run: would send METHOD URL` block per withheld request with its body indented, and `Dry run: would run git …` per withheld `git` command. When the command stopped at a write rather than finishing, the last line says so (`Dry run: stopped at the first write; any later steps are not shown`): what follows a write usually depends on its answer. With `--json` or `--jq` on a command that can write, it is `{"dry_run":true,"requests":[…],"stopped_at_write":true|false}` instead (each request `{method,url,body}` or `{command}`), filtered by `--jq` when given, and that is then the whole of stdout: it is printed even when nothing was withheld (`"requests":[]`), the `--jq` always runs (so a broken one always fails), and whatever the command itself prints goes to stderr. Whether a command can write is decided per invocation: `notification list` reads, `notification list --mark-read` writes, and `fjo api`/`fjo web` go by the method they would send and its path, since Forgejo creates or replaces a runner registration token when `…/runners/registration-token` (API) or `…/runners/reset_registration_token` (web) is fetched, and confirms an address or an account when `/user/activate_email` or `/user/activate` is. Fetching a page is otherwise a read, and is sent, although it counts as a visit: opening an issue, a pull request or a repository with `fjo web` marks its notifications read, in a dry run too. Secret values are masked in bodies and in the query (the same names in both), as is any `user@`/`user:pass@` in a URL, and a URL in a body under a key ending in `url` or `urls` or containing `webhook` that points anywhere but the instance shows only its scheme and host — a webhook receiver's secret is its path. A `{"name": …, "value": …}` pair is judged by its name. Free text is not scanned for anything but URLs (credentials before a host count without a scheme too, as in `bob:pw@host/x.git`): a password written in an issue body is shown as typed. `git` reads still run, without optional locks (`GIT_OPTIONAL_LOCKS=0`, as every fjo git call has) and with automatic `gc` and `maintenance` turned off; a `fetch` of named refs (not `tag NAME`, and never `src:dst`) adds objects but moves no ref, tag or `FETCH_HEAD`. On git older than 2.29, which lacks `--no-write-fetch-head`, `FETCH_HEAD` is the one thing such a fetch still writes; on git older than 2.1, which lacks `--refmap`, the fetch is withheld instead, and on git older than 2.15, which cannot be stopped from refreshing the index, so is `status`. A dry run that fails before any write (a read that 404s) prints no JSON report: stdout stays empty and the error decides the exit code. One that fails after withholding writes prints them, with `"partial": true`, and the error still decides the exit code. A dry run of a command that only reads is just that command: it prompts, and opens an editor, as it would without the flag. The one difference is `git`: in every dry run, of a read as well, it may not ask for a password or a passphrase (`GIT_TERMINAL_PROMPT=0`), so a fetch that needs one fails instead of waiting. A command that never writes keeps its ordinary output, and its ordinary `--json`. See `fjo help formatting`.

## `FJO_ERROR_FORMAT=json`

With `FJO_ERROR_FORMAT=json`, a failure is one line of JSON on stderr: `{"error":{"code":…,"kind":…,"message":…,"status":…,"request":…,"detail":…}}`. The exit code is unchanged; `kind` names its class (`usage`, `authentication`, `not_found`, …); `status` and `request` appear when the failure was the server's answer; `detail` is the full text report. A command given several targets, or one of whose steps failed after its main write, adds `failed` (each `{"target":…,"code":…,"reason":…}`, with `status`, `request` and `server_message` when there are any, and for a target that was partly done `finish`, the commands that do the rest of it) and `not_tried` (the targets a failure every later one would meet kept it from); the latter kind adds `done`, the steps that ran, from the main write on, has the `status` and `request` of the step that failed when only one did, and gives each `failed` step a `remedy`, the lines that say what to do about it. Success output is never affected. See `fjo help environment`.

