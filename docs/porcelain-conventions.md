# Porcelain conventions

Layer 3 is the hand-written, `gh`-shaped surface. Layer 2 (`fjo raw`) already reaches every endpoint, so layer 3 exists **only** to be nicer than layer 2 for things people do daily. A porcelain command that is merely a renamed `fjo raw` call is not worth its maintenance.

These rules exist so that commands written by different people at different times feel like one tool. Where a rule seems arbitrary, it is usually copying `gh` deliberately, because transferable muscle memory is the whole reason this project is shaped like `gh`.

## What earns a porcelain command

At least one of:

- **Context inference** — resolves the repository, the current branch, or the current user, so the user types less than the API requires.
- **Multi-call orchestration** — one command that is several API calls (`pr create --fill` reads commits; `repo fork --clone` forks then clones then renames remotes).
- **Interactive fallback** — prompts when a required value is missing and stdin is a terminal.
- **Human rendering** — a table or detail view materially better than pretty-printed JSON.

If a command does none of these, leave it to `fjo raw` and say so in the group's `--help`.

## Naming

- **Verbs match `gh`**: `list`, `view`, `create`, `edit`, `close`, `reopen`, `delete`, `comment`, `checkout`, `merge`, `diff`, `status`. Not `get`/`update`/`remove`.
- **Groups are singular**: `fjo pr`, `fjo issue`, `fjo label` — never `prs`, `issues`.
- `list` is plural in output but singular in the command name. `gh` does this; consistency beats grammar.
- Forgejo-only groups still follow the same verbs: `fjo times list`, `fjo wiki view`.
- **A verb must describe what the API does, not what its route is called.** Where the two differ, the route is the one that is wrong for a user. `fjo git-hook disable` exists rather than `delete` because `DELETE /repos/{o}/{r}/hooks/git/{id}` only empties the hook's script — the hook is one of a fixed set and survives. Copying the route's name there would be a silent lie about what just happened to a production repository.
- The built-in `tea` aliases are `pull` → `pr`, `labels` → `label`, `ms` → `milestone`, `login` → `auth login`, `whoami` → `auth status`. They are **hidden**: they work, and they appear in no `--help`, no completion script, and no `fjo alias list`. `gh`'s names are still the only names the tool advertises. They live in **one table**, `cmd::alias::BUILTIN`, applied by the same argv rewrite that expands user aliases — not scattered across the groups as clap aliases, which could not express the two that expand to two words. A user's own alias of the same name wins. Do not add more without a reason as concrete as `tea` muscle memory.

## Addressing by title, not id

`fjo project` follows a convention `fjo milestone` already set: **the user names things by title, never by numeric id.** Forgejo's project routes are all `/projects/{id}/{columnID}`, and nobody knows that a board called `Roadmap` is id 3 — the same reasoning that put the milestone lookup in `crates/fjo/src/cmd/support/resolve.rs` and is written out in full in `crates/fjo/src/cmd/milestone.rs`'s module doc. Every name-to-thing lookup (labels, milestones, teams, boards, columns, jobs) goes through that module's `pick`, under a `Matching` rule the caller states. Two names that are one name ignoring case are compared with `support::resolve::same_name_ci` and nothing else: `pick`'s `IgnoreCase`, `SetEdit`'s `Compare::IgnoreCase` and every owner, login and label comparison use it, and it is Unicode-aware, so `Ärger` is `ärger` everywhere.

The corollary `fjo milestone` established holds here too: an **ambiguous** title is refused, not guessed. Forgejo does not require titles to be unique — real testing found two milestones called `1.0` on the same repository — and `fjo milestone` answers that by listing the colliding ids and naming the `fjo api` routes that rename or delete one by id (a name-based `edit` or `delete` would be refused the same way); it will not guess which was meant. `fjo project` lists the matches the same way, and adds the one thing `fjo milestone` does not have: `--id` is accepted as a single escape hatch, so an ambiguous project or column can be pinned to one of the ids the error just listed instead of requiring a rename.

## Flags every command shares

Inherited from `GlobalOpts`; **do not redeclare them**:

`-R/--repo`, `--host`, `--login`, `--json`, `--csv`, `--jq`, `--template`, `--color`, `--sudo`, `--otp`, `--debug`, `--paginate`, `--limit`, `--page`, `--output`, `--force`, `--no-retry`, `--max-retries`, `--insecure-skip-tls-verify`, `--dry-run`, `--no-input`, `--cwd`.

This is not a style rule. **clap answers a duplicate long name with a panic, not an error**, so a command redeclaring one of these crashes on an ordinary command line instead of printing usage. Pick a different name: `repo edit --as-template`, `repo create --from-template` and `quota rules create --bytes` all exist for exactly this reason, and [gh-differences.md](gh-differences.md) records why. Do not reach for clap's `global` suppression instead — it is tree-wide, so one command suppressing `--limit` deletes the global `--limit` everywhere else in the tool. `crates/fjo/tests/porcelain_cli.rs` walks the whole tree through clap's own consistency checks and is what catches this.

## Flags with fixed meanings

Copy these exactly. A flag that means something different here than in `gh` is worse than a missing flag, because it fails silently in a script someone adapted.

| Flag | Meaning |
| --- | --- |
| `-b/--body <text>` | Body text inline |
| `-F/--body-file <path>` | Body from a file; **`-` means stdin** |
| `-e/--editor` | Open the editor (`FJO_EDITOR` → config → `GIT_EDITOR` → `core.editor` → `VISUAL` → `EDITOR` → `vi`, resolved only by `support::interact::EditorCmd`); **first line is the title, the rest is the body** |
| `-w/--web` | Open in a browser instead of acting. Prints the address in a pipe, and writes it to `--output`'s file on a terminal too (`Interact::open`). The address carries every flag Forgejo's page has a query parameter for (`support::ListPage` for issue and pull request lists); `support::left_behind` names the rest on stderr |
| `--title` | Title. **There is no `-t`** — `-t` is the global `--template` |
| `-l/--label` | Repeatable |
| `-a/--assignee` | Repeatable; `@me` means the authenticated user |
| `-m/--milestone` | By title, not id — resolve it for the user |
| `-s/--state` | `open` \| `closed` \| `all`, default `open` for list commands |
| `--owner <ORG>` | Organisation or user board instead of the repository board |
| `-L <n>` | Maximum items, default 30. The short form of the global `--limit`; **do not declare it** |
| `--yes` | Skip a destructive confirmation |
| `--add-X` / `--remove-X` | Edit commands mutate; they never replace a whole set |

`--owner` exists because Forgejo exposes the same project routes twice: once under `/{owner}/{repo}/projects/...` for a repository board, and once under `/{owner}/-/projects/...` for an organisation or user board. Same verbs, one flag picks which. It does not collide with any global flag — `--owner` is not among `GlobalOpts`'s names.

`--add-label`/`--remove-label` rather than `--label` on `edit` is `gh`'s convention and it matters: replace-semantics on an edit silently discards labels someone else added.

The same value in both lists (`--add-label bug --remove-label bug`) is a usage error, exit 2, refused before any request: it has no answer a script could rely on. Every pair goes through `support::SetEdit`, which validates it and computes the edited set; the caller picks the comparison (`Compare::IgnoreCase` for labels and logins, `Compare::Exact` for webhook event names). Labels are named by name but attached by id, so a label edit goes through `support::resolve::plan_label_change`: it keeps the attached labels by id, resolves only the added names, and removes by name among the attached labels. A removed name no attached label has is looked up too: a label that exists is a note (nothing to remove), and a name no label has is refused, before any write, as a typo would otherwise be ignored.

## Global behaviours every command inherits

Several global flags change what a command does without the command asking for them. Each has **one typed entry point**, and a command uses that entry point or nothing at all; reaching around it is how a flag ends up honoured by forty commands and silently ignored by the forty-first.

| Behaviour | What a new command does | Enforced by |
| --- | --- | --- |
| `--dry-run` | **Nothing**, if every change it makes is an API request through `Runtime` (or `runtime::client_builder`), a web-route request through `crate::web::request`, or a `git` command through `rt.git()` / `rt.git_in(dir)`. All three seams withhold writes and the command stops at its first one. | `cmd/dry_run_tests`: every porcelain leaf must be a write with a `Case`, listed in `cmd::policy::READ_ONLY`, or refused |
| `--csv` | **Nothing**, if its JSON output goes through the shared triad (`support::Emit`, `support::machine::Triad`). CSV is an encoding of the `--json` pipeline over the same field table. | `tests/globals.rs`, `output::csv` |
| `--limit`, `--paginate`, `--page` | A list fetches through `support::fetch` (an `ItemStream` plus its `_page` twin, asked for the banner's total only when the list came back full) or drains through `support::Window` (`Window::whole` when the server answers the whole list at once, `Window::pages` for a search route that wraps its pages in an object), and is added to `cmd::policy::PAGED`. The same window is what makes all three right: never send `--limit` as a page size and take one response for the answer. | `cmd::policy::check` refuses `--page` on every other leaf; `cmd/dry_run_tests/lists.rs` runs every list against a server that answers two items at a time, and fails for a read that is in neither `PAGED` nor its `NOT_LISTS` |
| `--output` | Print through the command's `Emit` and draw with `emit.term()` (the terminal, or a pipe when `--output` names a file), never with `rt.term()`, which is the terminal the command runs on and is for stderr notes, prompts and the browser. | `support::testing::printed_and_saved` (a leaf's output, saved from a colour terminal, equals what it pipes) |
| `--no-input` | Ask whether it may prompt through `support::can_prompt(rt)` / `support::may_prompt()` (both go through `interact::prompting`, which returns a typed `Prompting` with the reason). Never test a TTY yourself. | `interact::prompting`; an explicit `--editor` is refused by `cmd::policy` |
| `FJO_ERROR_FORMAT` | **Nothing**: return a `forgejo_core::Error`. `exit::report` writes it as text or as one JSON line. | `exit::ErrorFormat` |

`fjo schema` must list a command that takes `--json`: add a row to `cmd::schema::SCHEMA` naming the same field table it resolves `--json` against. `tests/schema.rs` runs every command's bare `--json` and fails on a missing or disagreeing row.

A command that prints no document refuses `--json`, `--csv`, `--jq` and `--template` before it does anything: give it `FieldTable::REPORTS` (its result is a note on stderr), `FieldTable::MESSAGE` (it prints a line for a person) or a `FieldTable::Prose` naming what it prints, or call `support::no_document` when it has no table. There is no way to ignore the flags: `tests/schema.rs` runs every command without a row with each of them. `--web` refuses them for every command, in `cmd::policy::check`. Under `--dry-run` a write's `--json` and `--jq` ask for the report and never reach the command.

### Writing a command that honours `--dry-run`

- **API writes and `git` writes need no code.** Build clients only with `Runtime::new` or `runtime::client_builder`, and run `git` only through `rt.git()` or `rt.git_in(dir)`. A client built with `Client::builder` directly bypasses the dry run. The one exception is the OAuth refresh, which builds with `runtime::upkeep_client_builder`: renewing a token is credential upkeep a read-only command performs too. Nothing that changes what a command acts on may use it.
- **Do not write local state before the first API write** (a draft file, a config entry), or skip it when `crate::session::dry_run()` is `Some` — `pr create`'s recovery draft is the example.
- **An error handler around a write must let a withheld write through untouched**: match `forgejo_core::dry_run::withheld(&err)` first and return it, rather than treating it as a failure to report or recover from (`issue create`'s draft rescue is the example).
- **A loop over independent targets may carry on past a withheld write** — check `withheld(&err)`, print nothing for that target, and continue — so the report lists every write the run would have made.
- **A side effect that is neither HTTP nor `git`** (`config.toml`, the keyring, a file download, a browser) cannot be withheld: add the leaf to `cmd::policy::DRY_RUN_REFUSED` with the reason, and list in its `unless` any flag under which it only reads (`browse -n`, `upgrade --check`). A flag with that kind of effect (`--web`, `--editor`) is refused for every leaf there too, in `cmd::policy::DRY_RUN_REFUSED_FLAGS`; a test requires each entry to name an argument some command really has.
- Add a `Case` for the leaf in `crates/fjo/src/cmd/dry_run_tests/`, or, if it reads, list it in `cmd::policy::READ_ONLY` — which is also what keeps its `--json` its own under `--dry-run`. A read that a flag turns into a write (`notification list --mark-read`) names that flag's id in its entry's `writes_with`, and has a `Case` giving the flag (or refuses a dry run with it). `cmd::policy::Effect::of` is the one classification, `fjo api`/`fjo web` by method included.
- Under `--dry-run --json` (or `--jq`) on a write, stdout is the JSON report alone: `output::stdout()` (and so the output facade) sends the command's own output to stderr while the command runs. Print through the facade or `output::stdout()` as usual; never `println!` or `io::stdout()`, which a source scan refuses.

## Interaction rules

- **Prompt only when stdin *and* stdout are both terminals** and prompting is not disabled (`--no-input`, `--dry-run`, `FJO_PROMPT_DISABLED`, or `prompt = "disabled"` in config). `support::interact::prompting` is the one place that decides.
- An editor (`-e`, and every editor fallback) is opened only through `support::Interact::edit`, which applies one rule. If stdin and stdout are both terminals, the editor inherits them. Otherwise, on Unix, it runs on `/dev/tty` when that opens, so `-e --json | jq` works. Otherwise, if stdin is a terminal or the editor was chosen for fjo or git (`FJO_EDITOR`, `editor` in config.toml, `GIT_EDITOR` or `core.editor`; `interact::EditorSource` records which), it inherits fjo's streams and runs, because a chosen editor may be a GUI one (`code --wait`) that needs no terminal. With no terminal at all and only `VISUAL`, `EDITOR` or the platform default (`vi`, or `notepad`) to run, it is a usage error naming `-b/--body` and `-F/--body-file`: CI images export `VISUAL` and `EDITOR` without meaning anything by them. Apart from that, it is refused for exactly what refuses a prompt: a dry run of a write, `--no-input`, `FJO_PROMPT_DISABLED`, or the host's `prompt = "disabled"` (`interact::refusal` decides both). The editor value runs as git runs `core.editor`: through `sh -c '<editor> "$@"'` on Unix, and on Windows split on whitespace with double quotes honoured and backslashes left alone.
- When a required value is missing and prompting is unavailable, **error naming the flag** — never hang, never guess. Every `support::interact` question takes a `Needed` (`Needed::Flag("--host")`, or `Needed::Value("the redirect URL")` where no flag exists), and both the refusal and a failed prompt name that, not the prompt's wording.
- Destructive actions confirm on a terminal and require `--yes` otherwise, through `support::confirm(args.yes, Action::Fragment("delete webhook 4"))` (or `Action::Question` for a whole sentence): the leaf flattens `args::YesArg`, "no" is exit 130, and with nobody to ask the refusal names `--yes`.
- The editor opens through `support::Interact::of(rt).edit(seed, ext)`: `Ext::Markdown` for the text of an issue, a pull request, a comment or a review, which drops what the editor added (carriage returns, a byte order mark, the newline at the end), and `Ext::Page` or `Ext::Shell` for a file kept in git (a wiki page, a hook), which is sent byte for byte (`wiki create -e` takes off only the title line); a page through `Interact::open(&WebUrl)`; build the address with `support::WebUrl` (`WebUrl::root(rt).repo(&slug).segment("pulls").query(..)`), never with `format!`.
- `@me` is resolved for any user-valued flag, an owner that may be a user included: type the flag as `fjo::args::UserArg` and resolve it with `UserArg::resolve`, `UserArg::resolve_opt` for one that is only there when given, or `args::resolve_users` (one `GET /user` however many say `@me`).

## Output

Every command routes through `fjo::output`. Never `println!` a result directly.

- Provide a human renderer using the shared `Table` (`output::table`), and pass the field table from `forgejo_client::fields` so `--json` works and bare `--json` can list names.
- Render cells with `cmd::support::render`: `ago`, `date`, `local_time`/`when` and `rfc3339` for timestamps (an unset Forgejo timestamp becomes the `Blank` you pass, never `1970-01-01` or `55 years ago`), `yes_no` for booleans, `state_cell` for state words, `label_chip` and `markdown`. Keep the `Blank` and `YesNo` form the command already prints; a column's blank and yes/no wording is part of its output.
- **Human output goes to stdout; progress and warnings go to stderr.** A `Showing N of M` banner is terminal-only.
- An empty list is **exit 0** with an empty table (or `[]` under `--json`), plus a one-line "no results" note on stderr for a terminal. Emptiness is not an error.
- Never invent field names. `--json` names are the API's own, snake_case — see [output.md](output.md) for why.

## Errors

- Report through `forgejo_core::Error`. Do not build strings and do not print your own diagnostics: `error::render` owns presentation, and it guarantees every error carries a "what to do" section.
- If a call fails in a way the taxonomy cannot express, **add a variant** rather than degrading to `Usage` or a bare message. The taxonomy is the product here.
- Never swallow a server message. `tea`'s worst UX bug is printing `failed to merge PR, is it still open?` for every refusal while discarding the actual reason.

## Repository context

Take a resolved `RepoContext` from `Runtime`. Never call `resolve_repo` yourself, and never parse a remote URL in a command — that logic lives in `forgejo_core::context` and has a seven-form test table behind it.

A web URL on the command line or in a server's answer (a pull request, a run, a comment, a commit status's `target_url`) names an instance as well as a repository. Parse it with `forgejo_core::types::InstanceUrl::parse`, never by splitting the string: the repository and page it names are reachable only through `InstanceUrl::on(rt.host())`, which refuses a URL on another instance as a usage error, so a URL from `other.example` can never act on the same-named repository here.

Commands that genuinely work without a repository (`fjo auth`, `fjo search`, `fjo api`, `fjo org list`) must not trigger resolution at all, so they work outside a checkout.

## Newtyped ids

Use `IssueIndex` for what users type as `#42`, and `IssueId`/`CommentId` for database ids. The API is inconsistent about which a path wants, and mixing them silently operates on a *different, real* issue. The newtypes make that a compile error; do not `.get()` your way around them.

A flag or positional typed as a `forgejo_core` type (an id, `HexColor`, `AbbrevSha`, `RepoRef`) takes `value_parser = crate::args::refusing::<T>`, and a type of `fjo`'s own refuses with `args::Refusal`, so the refusal reads in the type's own words. Every value clap refuses, whichever parser refused it (a number, a path, a boolean, one of a closed set of values), is `fjo`'s usage error, exit 2, and JSON under `FJO_ERROR_FORMAT=json`: `args::Refusal::of_clap` rewords a refusal of clap's own to name the flag and what it takes (`--limit <N> takes a whole number, not "abc"`). A test walks every argument of every command, `fjo raw`'s leaves included, to hold this.

## Tests

Per command, at minimum:

- A `FakeTransport` unit test for the request it builds — method, path, query, body.
- An `insta` snapshot of human output, and one of `--json` output.
- An integration test in `crates/fjo-itest` for anything with more than one API call.
- A test naming any bug the command's logic exists to prevent.

Golden rule for test names: `merges_with_squash_when_asked`, not `test_merge_2`.
