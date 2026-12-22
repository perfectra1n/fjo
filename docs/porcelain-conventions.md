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

## Building a command

Every leaf is the same handful of steps on the same shared modules. Write it this way and `--json`, `--csv`, `--output`, `--dry-run`, `--no-input`, `--page` and `FJO_ERROR_FORMAT` work without the leaf mentioning them.

### The skeleton

```rust
pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // 1. Output flags, before anything else: a bare `--json` lists the fields here and the
    //    command stops, with no host, no token and no request. A bad `--jq` is exit 2 here.
    let Prepared::Ready(emit) = Emit::prepare(globals, fields_for(&args.command))? else {
        return Ok(());
    };
    // 2. Checks that need no runtime (a `SetEdit` pair, a parsed `-f key=value`), so a
    //    contradiction is a usage error before any credential lookup.
    // 3. One runtime, one `Api`, one bound `Emit`. `support::in_runtime(globals, emit, ..)` is
    //    exactly these lines, for a group with nothing to capture between 1 and 3.
    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let api = support::api(&rt);
        let mut emit = emit.bind(rt.term());
        match &args.command {
            Cmd::Close(a) => close(&rt, &api, &mut emit, globals, a).await,
            // … one arm per subcommand, no `_ =>`
        }
    })
}

async fn close(rt: &Runtime, api: &Api, emit: &mut Emit, globals: &GlobalOpts, a: &CloseArgs) -> Result<()> {
    let slug = &rt.repo(globals)?.slug;
    // 4. Resolve. Flags arrive typed (`IssueIndex`, `StateFilter`, `UserArg`, …); names become
    //    ids through `support::resolve`. Close, reopen and delete check every target first.
    let plan = Plan::resolve(&a.numbers, async |n: &IssueIndex| {
        api.issue().get_issue(&slug.owner, &slug.name, n.get()).await
    })
    .await?;
    // 5. Ask: one confirmation for every target, refused naming `--yes` when nobody can answer.
    plan.confirm(a.yes, |issue| format!("close issue #{}", issue.number))?;
    // 6. Act, and print each result through the one `Emit`. A failure is an `Error`, returned.
    plan.run(async |issue| {
        let closed = api.issue().edit_issue(&slug.owner, &slug.name, issue.number, &CLOSE).await?;
        emit.one_text(&closed, |_| format!("Closed issue #{}\n", closed.number))
    })
    .await
}
```

A leaf that edits text opens the editor between 4 and 6 (`BodyOpts::resolve`, or `Interact::of(rt).edit(seed, Ext::Markdown, holds)`); a `-w/--web` leaf builds a `WebUrl` and hands it to `Interact::open` instead of acting. A list replaces 4–6 with `support::fetch` and `emit.list`.

### Need X, use Y

| Need | Use |
| --- | --- |
| `--json` fields | `FieldTable::Op("opId")` or `Model(FIELDS_…)`; `Local` only for a document `fjo` computes; `None`/`Prose`/`Ignored` to refuse or skip |
| Print a result | `Emit::one` / `one_text` / `detail` (one object), `list` / `list_value` (a collection, with `Shown::counted` or `Shown::truncated`), `line` (one line of prose), `text` (verbatim text), `done` (stderr confirmation) |
| A note or warning | `support::note(term, ..)` (stderr, terminal only), `support::warn(..)` (stderr, always) |
| A list under `-L`, `--limit`, `--paginate`, `--page` | `support::fetch(globals, a.limit, stream, \|p\| ops.x_page(.., p))` → `Fetched::counted(noun)`; `Window::new(..).drain(stream)` with no `_page` twin; `Window::pages` for `{data}` / `{total_count}` routes |
| A state flag | `args::StateFilter` (`open`/`closed`/`all`), `OpenClosed`, `PrStateFilter` + `PrState`, `ThreadState` |
| An Actions status | `args::ActionsOutcome` → `RunStatus` / `Conclusion`; `RunStatusFilter` for `--status` |
| A flag whose values the spec enumerates | `value_parser = args::open_enum::<E>()` (passes unknown values through) or `known_enum::<E>()` (rejects them, as `value_parser = [..]` did) |
| A pull request positional | `args::PrSelector` (`PrRef::{Number, Url, Branch}`); a `PrRef::Url` is read only through `url.on(rt.host())?` |
| A user flag that takes `@me` | `args::UserArg`; `UserArg::resolve` / `resolve_or_me`, or `args::resolve_users` for a list (one `GET /user`) |
| A repository argument | `args::RepoArg` + `RepoArg::complete(host, api, DefaultOwner::Me \| Org(..))` |
| A run positional | `Option<RunRef>` and `run::pick::run_or_pick(.., Pickable::…)`, which asks on a terminal; one that must be typed: `RunRef` and `resolve_run` |
| A workflow by file or name | `workflow::named_or_file` for its file, `workflow::id_of` to filter runs by |
| A `NAME=value` file | `secret::read_env_file(file, check_name)` and `secret::set_each` |
| Repo, org, user or instance scope | `args::OwnerScope::from_flags(org, mine, global, \|\| repo)` |
| A deadline or a time window | `args::DueDay` or `args::Deadline` (bare date = the end of that day where the server is), `args::TimeBound` (bare date = local midnight) |
| A tracked-time duration | `args::WorkDuration` (`1h25m`); `args::duration::format` to print one |
| A value parser's refusal | `args::Refusal` as the `FromStr::Err`, so clap reports it as a `fjo` usage error |
| `--yes` | flatten `args::YesArg`; `support::confirm(a.yes, Action::Fragment("delete webhook 4"))`, or `confirm_typed` for the one action with no undo |
| Close, reopen, delete | `support::targets::Plan::resolve` → `plan.confirm` → `plan.run` |
| A commit id, a colour, an id | `forgejo_core::types::{CommitSha, AbbrevSha, HexColor}` and `types::ids::{IssueIndex, IssueId, LabelId, …}` as clap value types |
| Compare two repositories | `RepoSlug::same_repo` (Forgejo ignores case) |
| Read a web URL (a pull request, a run, a comment, a status's `target_url`) | `types::InstanceUrl::parse(url, markers, read)`, then `.on(rt.host())?` for its repository and page: a URL on another instance is a usage error |
| Compare two names ignoring case (labels, boards, logins, owners) | `support::resolve::same_name_ci(a, b)`, the one rule (Unicode-aware) `pick`'s `Matching::IgnoreCase` and `Compare::IgnoreCase` apply |
| A label, milestone or team by name | `support::resolve::{label, label_ids, milestone, milestone_id(.., IdFallback::Refuse), team}`; any other name: `resolve::pick(items, name, key, Matching::…)` and `Miss::into_error` |
| The branch to act on | `resolve::current_branch(git, "-H/--head")`, `current_or_default_branch`, `default_branch`; its pull request: `resolve::pr_for_branch` |
| A branch or tag name, new or not | `args::RefName`, held to `git check-ref-format` |
| A branch, tag or commit to look up on the server | `args::RevArg` as the clap value type, then `resolve::commit_of(api, slug, &rev)`, which names a missing one as typed |
| A user or a team, as `USER` or `ORG/TEAM` | `args::Principal` (`@me` included); `protection::check_teams` before any write, then `protection::AllowListEdit::resolve(api, set_edit, flag)` and `.apply(users, teams)` |
| A branch, tag or commit, as one REF | `args::RevArg`, then `resolve::commit_of(git, api, ctx, rev, same)`: `HEAD` is the checkout's, and `SameName` says whether a name both a branch and a tag have is refused (a write) or said (a read) |
| A protection rule by name | `protection::RulePattern` (`glob`, `exactly`, `of_tags`), then `protection::find` or `require` over the rules with a `RuleLookup`; only a branch name falls back to the escaped rule. Which rule Forgejo applies to a branch is `protection::applied`, and `protection::before` lists those that come before a pattern |
| The commit you are on | `resolve::here(git, instead)` in a checkout `repo::is_checkout_of` the repository; then for a branch `resolve::branch_tip` and `resolve::note_if_local_differs`. `cmd::commit::target` does all of it, with the default branch anywhere else |
| A short SHA a user typed | `forgejo_core::types::AbbrevSha`, then `resolve::expand_sha(local, api, slug, &short)`, with the local `git` only when it is the repository's |
| A commit's checks, exit 0/1/8 | `cmd::status_checks::show(rt, emit, api, Checked { host, slug, sha, subject })`; for a summary in a view, `combined` and `summary` |
| A diff | `cmd::diff_view::show(rt, emit, request, Look::new(emit.term(), allow_escapes))` |
| `--add-X` / `--remove-X` | `support::SetEdit::new(&add, &remove)`, `.validate(flag, Compare::…)` before the runtime, `.apply(current, ..)` for a replace-only route |
| `--x` / `--no-x` | two `bool` fields with `overrides_with` each other, read with `args::Switch::from_flags(on, off).get()` |
| A title and body | flatten `support::BodyOpts` (`-b`, `-F`, `-e`) and `resolve(rt, seed)`; other flag names: `editor::BodySource` |
| Open the editor | `Interact::of(rt).edit(seed, Ext::Markdown, holds)` (the editor is `interact::EditorCmd`'s choice) |
| `-w/--web` | `Interact::of(rt).open(&WebUrl::root(rt).repo(&slug).segment("issues").segment(&n.to_string()))`; prints the URL in a pipe |
| Ask a question | `support::interact::{ask, ask_with_help, select, secret, read_secret}`, each with a `Needed::Flag("--x")` |
| A value from a file, `-` meaning stdin | a `support::FileArg` flag; `value_file::read_value(flag, &file, Shape::…)`; `value_file::one_stdin` when two flags may both be `-`; a value nothing gave, from a pipe: `value_file::read_piped(missing, shape)` |
| A secret, a password | `interact::read_secret(given, &SecretAsk { .., piped, ask: Ask::Once \| Confirmed, in_dry_run: InDryRun::Mask })`: the flag's value, its file, a hidden prompt, a pipe, in that order |
| Table cells | `support::render::{ago, date, local_time, rfc3339, yes_no, state_cell, label_chip, markdown, dash}` |
| Poll until something finishes, `-i/--interval` | `support::Interval` as the flag type (bare seconds or `5s`, `1m`); `poll::changes` for `name: before → after` lines |
| Wait for a run or its jobs | `run::wait::Wait` (its clock, `--timeout`, outages and resume hint), `run::watch::poll`, `run::follow::Follow`; a run just started: `run::follow_to_its_end` |
| Print an Actions log | flatten `run::LogShape` (`--timestamps`, `--tail`); `run::fetch_logs` |
| Unpack an archive the server sent | `support::unzip::{spool, Unpack}`: every entry is placed before any is written |
| A usage error | `support::usage(..)`; a missing value that cannot be asked for: `support::missing(flag, what)` |
| A 404 that names what the user typed | `err.retarget_not_found(Resource::…, id, Some(slug))`; extra advice: `err.with_hint(..)`; a local miss: `support::not_found(Resource::…, id, slug)`; test with `err.is_not_found()` |
| Let the user pick a row of a list (`--select`) | flatten `support::select::SelectArg` (`cmd::policy` refuses what it cannot be combined with); `impl Selectable` for the row (its view and follow-up commands); `select::ensure_can_pick(rt)?` before fetching, then `select::pick(rt, &rows, noun, window, select::carry_globals(rt, globals))` inside the runtime, and run the returned `Picked` **after** `in_runtime` returns |
| A unit test of a whole command line | `testing::run_captured(argv, fake, testing::checkout)`; the group's whole output contract in one snapshot: `testing::output_report`; a fake server: `testing::{transport, on, one_page, calls, body}` |

### Values and secrets from a file or stdin

A flag that names a file takes `support::FileArg` (`-` is stdin) and is read by `value_file::read_value(flag, &file, shape)`. The `Shape` is the flag's documented contract, chosen once: `Verbatim` for a key or signature, `TrimNewline` for a token or value written by `echo`, `FirstLine` for a password (from stdin only that line is read). Stdin is read only from a pipe, so `-` on a terminal is a usage error and never a hang; a value that is not UTF-8, or is empty once shaped, is a usage error naming the flag. A secret goes through `interact::read_secret` instead, which tries the inline value, then the file, then a hidden prompt (`Ask::Confirmed` asks twice and refuses empty), then a pipe, then fails with the caller's `missing` message naming the file flag. Under a dry run of a write it reads nothing and returns the redaction mask, because the request it would travel in is withheld; `InDryRun::Read` is only for a password that authenticates a read the dry run really sends. Nothing else reads `std::io::stdin()` for a value, and a source scan holds the tree to that.

### Watch and follow loops

A loop that polls until something finishes takes `-i/--interval` as `support::Interval` (whole seconds, 1s to 1h, a bare number or the duration grammar) and sleeps on `tokio::time`, so its tests pause the clock instead of sleeping. No loop installs a `SIGINT` handler: Ctrl-C ends the process at once, wherever it is, and the shell sees 130. Under `--dry-run`, a watch or follow flag of a command that writes is refused by `cmd::policy` (`--follow` already is; a flag with another id, such as `--watch`, gets its own entry in `DRY_RUN_REFUSED_FLAGS`); a read-only watch leaf runs as usual.

### What a reviewer checks

- **No output or interaction outside its owner.** No `println!`, `print!` or `io::stdout()` outside `output/` (use `Emit`, or `output::stdout()` in the rare leaf that streams); no `inquire::` or `open::` outside `support::interact`; no `eprintln!` (use `support::note`/`warn`). `plumbing-check` and the source scan in `output/` fail the build on each, at a budget of zero (see [ratchets.md](ratchets.md)). The panic ratchet means no new `unwrap`/`expect`/`panic!` either.
- **Typed at the clap boundary.** A flag with a known set of values, or a structure, is a type from `fjo::args` or `forgejo_core::types`, never a `String` compared later. No `value_parser = [..]`, no `.as_str() == "open"` on a state.
- **One `Emit` per run**, prepared before the runtime and bound once. A verb takes `&mut Emit`; it does not build a second one or a `Pipeline`.
- **Dry runs need nothing new.** Do not check `--dry-run` to print "would …" yourself; the report is written for you. The only dry-run code a leaf may hold is what [Writing a command that honours `--dry-run`](#writing-a-command-that-honours---dry-run) lists.
- **`--page` only through `Window`.** A list that honours it is added to `cmd::policy::PAGED`; every other leaf refuses it for you.
- **Every new leaf comes with:** a live itest in `crates/fjo-itest/tests/live_*.rs` carrying `cover!(porcelain: ["group verb"])` (the porcelain coverage budget is zero); a dry-run `Case` in `cmd/dry_run_tests/`, or a `cmd::policy::READ_ONLY` entry for a read; and, if it takes `--json`, a `cmd::schema::SCHEMA` row naming the same `FieldTable`.
- **Long help goes in `long_about` on the arguments, and the one line of the list in `#[command(about = "…")]` on the variant.** A doc comment on the variant hides the `long_about` of what it holds. `cmd/long_help_tests.rs` checks that over the whole tree, and that every `fjo` line in a long help parses.

## Naming

- **Verbs match `gh`**: `list`, `view`, `create`, `edit`, `close`, `reopen`, `delete`, `comment`, `checkout`, `merge`, `diff`, `status`. Not `get`/`update`/`remove`.
- **Groups are singular**: `fjo pr`, `fjo issue`, `fjo label` — never `prs`, `issues`.
- `list` is plural in output but singular in the command name. `gh` does this; consistency beats grammar.
- Forgejo-only groups still follow the same verbs: `fjo times list`, `fjo wiki view`.
- **A verb must describe what the API does, not what its route is called.** Where the two differ, the route is the one that is wrong for a user. `fjo git-hook disable` exists rather than `delete` because `DELETE /repos/{o}/{r}/hooks/git/{id}` only empties the hook's script — the hook is one of a fixed set and survives. Copying the route's name there would be a silent lie about what just happened to a production repository.
- The built-in `tea` aliases are `pull` → `pr`, `labels` → `label`, `ms` → `milestone`, `login` → `auth login`, `whoami` → `auth status`. They are **hidden**: they work, and they appear in no `--help`, no completion script, and no `fjo alias list`. `gh`'s names are still the only names the tool advertises. They live in **one table**, `cmd::alias::BUILTIN`, applied by the same argv rewrite that expands user aliases — not scattered across the groups as clap aliases, which could not express the two that expand to two words. A user's own alias of the same name wins. Do not add more without a reason as concrete as `tea` muscle memory.

## Addressing by title, not id

`fjo project` follows a convention `fjo milestone` already set: **the user names things by title, never by numeric id.** Forgejo's project routes are all `/projects/{id}/{columnID}`, and nobody knows that a board called `Roadmap` is id 3 — the same reasoning that put the milestone lookup in `crates/fjo/src/cmd/support/resolve.rs` and is written out in full in `crates/fjo/src/cmd/milestone.rs`'s module doc. Every name-to-thing lookup (labels, milestones, teams, boards, columns, jobs) goes through that module's `pick`, under a `Matching` rule the caller states. Two names that are one name ignoring case are compared with `support::resolve::same_name_ci` and nothing else: `pick`'s `IgnoreCase`, `SetEdit`'s `Compare::IgnoreCase` and every owner, login and label comparison use it, and it is Unicode-aware, so `Ärger` is `ärger` everywhere.

The corollary `fjo milestone` established holds here too: an **ambiguous** title is refused, not guessed. Forgejo does not require titles to be unique — real testing found two milestones called `1.0` on the same repository — and `fjo milestone` answers that by listing the colliding ids and naming the `fjo api` routes that rename or delete one by id (a name-based `edit` or `delete` would be refused the same way); it will not guess which was meant. `fjo project` lists the matches the same way, and adds the one thing `fjo milestone` does not have: `--id`, on `view`, `edit`, `close`, `reopen` and `delete`, picks one of the ids the error just listed. The title is still given, and must be that board's: `--id` tells boards apart and never overrides what was typed. The commands without `--id` (`column` and `card`) print the `fjo project edit --id` that renames one of the boards.

Board titles match ignoring case and an exact match wins, as labels do; column titles match exactly. So does every name where a command deletes or renames what it names (labels, boards, milestones, runners, attachments, release assets): a second run must not take the one that differs only in case. `cmd/exact_name_tests.rs` holds every command that deletes, edits or renames to it, or has the reason why a twin cannot be taken. A command that would give a board a title another one answers to (`create`, `edit --title`) refuses, because Forgejo would accept it.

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
| `--yes` | Skip a destructive confirmation. Flatten `args::YesArg`, whose help is the same on every leaf |
| `--add-X` / `--remove-X` | Edit commands mutate; they never replace a whole set |

`--owner` exists because Forgejo exposes the same project routes twice: once under `/{owner}/{repo}/projects/...` for a repository board, and once under `/{owner}/-/projects/...` for an organisation or user board. Same verbs, one flag picks which. It does not collide with any global flag — `--owner` is not among `GlobalOpts`'s names.

`--add-label`/`--remove-label` rather than `--label` on `edit` is `gh`'s convention and it matters: replace-semantics on an edit silently discards labels someone else added.

The same value in both lists (`--add-label bug --remove-label bug`) is a usage error, exit 2, refused before any request: it has no answer a script could rely on. Every pair goes through `support::SetEdit`, which validates it and computes the edited set; the caller picks the comparison (`Compare::IgnoreCase` for labels and logins, `Compare::Exact` for webhook event names). Labels are named by name but attached by id, so a label edit goes through `support::resolve::plan_label_change`: it keeps the attached labels by id, resolves only the added names, and removes by name among the attached labels. A removed name no attached label has is looked up too: a label that exists is a note (nothing to remove), and a name no label has is refused, before any write, as a typo would otherwise be ignored.

## Global behaviours every command inherits

Several global flags change what a command does without the command asking for them. Each has **one typed entry point**, and a command uses that entry point or nothing at all; reaching around it is how a flag ends up honoured by forty commands and silently ignored by the forty-first.

| Behaviour | What a new command does | Enforced by |
| --- | --- | --- |
| `--dry-run` | **Nothing**, if every change it makes is an API request through `Runtime` (or `runtime::client_builder`), a web-route request through `crate::web::request`, or a `git` command through `rt.git()` / `rt.git_in(dir)`. All three seams withhold writes and the command stops at its first one. | `cmd/dry_run_tests`: every porcelain leaf must be a write with a `Case`, listed in `cmd::policy::READ_ONLY`, or refused |
| `--csv`, `--output` | **Nothing**, if its output goes through `Emit`. CSV is an encoding of the `--json` pipeline over the same field table, and `--output`'s file receives whatever stdout would have, opened once per run. | `tests/globals.rs`, `output::csv` |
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
- **A loop over independent targets may carry on past a withheld write** — check `withheld(&err)`, print nothing for that target, and continue — so the report lists every write the run would have made. `support::targets::Plan::run` does this for you.
- **A side effect that is neither HTTP nor `git`** (`config.toml`, the keyring, a file download, a browser) cannot be withheld: add the leaf to `cmd::policy::DRY_RUN_REFUSED` with the reason, and list in its `unless` any flag under which it only reads (`browse -n`, `upgrade --check`). A flag with that kind of effect (`--web`, `--editor`) is refused for every leaf there too, in `cmd::policy::DRY_RUN_REFUSED_FLAGS`; a test requires each entry to name an argument some command really has.
- Add a `Case` for the leaf in `crates/fjo/src/cmd/dry_run_tests/`, or, if it reads, list it in `cmd::policy::READ_ONLY` — which is also what keeps its `--json` its own under `--dry-run`. A read that a flag turns into a write (`notification list --mark-read`) names that flag's id in its entry's `writes_with`, and has a `Case` giving the flag (or refuses a dry run with it). `cmd::policy::Effect::of` is the one classification, `fjo api`/`fjo web` by method included.
- Under `--dry-run --json` (or `--jq`) on a write, stdout is the JSON report alone: `output::stdout()` (and so the output facade) sends the command's own output to stderr while the command runs. Print through the facade or `output::stdout()` as usual; never `println!` or `io::stdout()`, which a source scan refuses.

### Commands that only look: `fjo doctor` and shell completion

`fjo doctor` and the shell completion engine build their runtime with `Runtime::inspect`, never `Runtime::new`: it resolves the host and repository through the same `runtime::locate` (which also says *why* it chose the host: `Chosen::why`), and then writes nothing, structurally. An OAuth session is used as stored and never renewed, `hosts.toml` is not saved, nothing is asked (`interact::Why::Inspect`), every client and git context withholds what would write as a dry run does (`session::begin_inspect`), and warnings are kept for `take_warnings` instead of printed. Both contact only the selected host.

A doctor check is one function returning a `doctor::check::Check` (`name`, `Status::{Ok, Warning, Failed, Skipped}`, `detail`, `fix`), added to `CheckName` and to `doctor::collect`. A `Fix` may be handed to a shell, so it is a complete, quoted command that clears what was found whatever else is true, or there is none: `Fix::from_error` for a failure an `ErrorKind` explains (`error::remedy` says which kinds have one, and a snapshot lists them), `Fix::fjo` for a `render::Command`, `Fix::shell` for another program. A command that is right only if something holds that `fjo` cannot see goes in the detail, with the condition. A local check takes what it reads as arguments (`offline::Local`), so a test hands it the state it is about; a network check goes through the inspect runtime with one attempt and a 10 s bound. Details name things and places, never a secret.

### Completion: how an argument gets its values

`fjo completion`'s scripts call `fjo` back (`FJO_COMPLETE`, answered by `cmd::completion::engine` before anything else in `main`, and only for `fjo -- <words>`: a normal line with the variable set runs as usual). No script may have the shell evaluate the user's line, which a test checks. Values are attached to the tree by one walk, `completion::sources::annotate`, which asks its tables in order: `UNDER` (an argument id under one command or group, where an id means something particular there, such as `secret get NAME`), `VALUE_NAMES` (`OWNER`, `ORG`), `TYPES` (the argument's value type: `RepoArg`, `UserArg`, `PrSelector`, `Principal`, `TeamRef`, `RevArg`, `RepoRef`), and `IDS` (the id with `add_`/`remove_` and a plural taken off: `label`, `milestone`, `branch`, `team`, …). So a new leaf whose arguments are typed the usual way completes with no change here. An argument with its own possible values (a `ValueEnum`) or a path, directory or URL hint keeps clap's completion.

A test fails for every argument that takes a value and has no source, unless its value name says it is free text (`TEXT`, `DURATION`, `FILE`: `FREE_TEXT` in the test) or a table says why: `NO_SOURCE` for one that would otherwise get a source and must not (`branch create BRANCH` names a new branch), `UNLISTED` in the test for the rest. The `completion_sources` snapshot lists every argument's source, so a change to it shows in review.

A new source from a route that lists it whole is one `Listing` (path, and where the value and the text beside it are). Anything else is a `Source` variant: an offline one reads the configuration or git, an instance one adds its request to `completion::api::plan`. Instance sources go through `Runtime::inspect_if` on a worker thread. `Context::until` is the one end for a whole TAB, and git's share ends a little before it (`session::give_git_until`). They ask only the selected, saved host, and fail silently. The text beside a value is shown on a prompt others may see, so nothing that can be a credential goes there (a webhook's address). Values are quoted for the shell in one place, `engine::for_shell`; a source returns them as the server spells them.

## Interaction rules

- **Prompt only when stdin *and* stdout are both terminals** and prompting is not disabled (`--no-input`, `--dry-run`, `FJO_PROMPT_DISABLED`, or `prompt = "disabled"` in config). `support::interact::prompting` is the one place that decides.
- An editor (`-e`, and every editor fallback) is opened only through `support::Interact::edit` (or `BodyOpts`, which calls it), which applies one rule. If stdin and stdout are both terminals, the editor inherits them. Otherwise, on Unix, it runs on `/dev/tty` when that opens, so `-e --json | jq` works. Otherwise, if stdin is a terminal or the editor was chosen for fjo or git (`FJO_EDITOR`, `editor` in config.toml, `GIT_EDITOR` or `core.editor`; `interact::EditorSource` records which), it inherits fjo's streams and runs, because a chosen editor may be a GUI one (`code --wait`) that needs no terminal. With no terminal at all and only `VISUAL`, `EDITOR` or the platform default (`vi`, or `notepad`) to run, it is a usage error naming `-b/--body` and `-F/--body-file`: CI images export `VISUAL` and `EDITOR` without meaning anything by them. Apart from that, it is refused for exactly what refuses a prompt: a dry run of a write, `--no-input`, `FJO_PROMPT_DISABLED`, or the host's `prompt = "disabled"` (`interact::refusal` decides both). The editor value runs as git runs `core.editor`: through `sh -c '<editor> "$@"'` on Unix, and on Windows split on whitespace with double quotes honoured and backslashes left alone.
- **What is typed in an editor is never lost.** Look up everything the flags name (labels, a milestone, `@me`, the branch) before the editor opens, so that a mistake in them costs no text. Once it has closed, a command that fails saves the text in a private file and says how to send it (`interact::rescue`, for every command); call `support::interact::delivered()` as soon as the write that carries the text went through, or when the command saved its own draft (`--recover`).
- When a required value is missing and prompting is unavailable, **error naming the flag** — never hang, never guess. Every `support::interact` question takes a `Needed` (`Needed::Flag("--host")`, or `Needed::Value("the redirect URL")` where no flag exists), and both the refusal and a failed prompt name that, not the prompt's wording.
- Destructive actions confirm on a terminal and require `--yes` otherwise, through `support::confirm(args.yes, Action::Fragment("delete webhook 4"))` (or `Action::Question` for a whole sentence): the leaf flattens `args::YesArg`, "no" is exit 130, and with nobody to ask the refusal names `--yes`.
- `close`, `reopen` and `delete` go through `support::targets::Plan`, so a leaf that comes to accept several targets inherits this contract: `Plan::resolve` checks every target before any is changed (one target's failure is its own error; several are one `TargetsFailed` with `TargetsPhase::Check`, nothing is written, and the advice is to run the whole command again), `plan.confirm(args.yes, |t| fragment)` asks once, and `plan.run(async |t| ..)` acts on each and prints what the leaf prints for it, carrying on past a failure, which is listed once, in the `TargetsFailed` (`TargetsPhase::Act`) the command ends with. A failure every later target would meet too (`Error::stops_a_batch`: credential, transport, a 502/503/504 gateway error, rate limit, a prompt left with Ctrl-C) stops the checks or the batch, whichever it meets, and is the answer under its own exit code; a 403 or another 5xx can be about the one object, so the batch goes on. A batch whose every request shares one permission may stop on more: `fjo ci rerun` adds a 403 and every 5xx in its own predicate, which calls `stops_a_batch`. `TargetsFailed` exits with the code its failures share, or 1 when they differ; its `retry` is the command to run again, as a `render::Command`, when the caller can build one (`fjo ci rerun` passes its own), and the advice says it in words otherwise. A target whose step ended in `PartlyDone` is not named for another run: the advice gives the commands that finish it (`StepFailure::finish`), so a leaf prints none of its own. Under `--json`/`--jq`/`--template`/`--csv`, the documents the step prints through `Emit` for several targets come out as one array after the last (see `docs/output.md`), with nothing for the leaf to do; a dry run that withheld any write prints no array. With one target, the output, the confirmation and the exit code are what the leaf printed before it took several.
- The editor opens through `support::Interact::of(rt).edit(seed, ext, holds)`: `Ext::Markdown` for the text of an issue, a pull request, a comment or a review, which drops what the editor added (carriage returns, a byte order mark, the newline at the end), and `Ext::Page` or `Ext::Shell` for a file kept in git (a wiki page, a hook), which is sent byte for byte (`wiki create -e` takes off only the title line); a page through `Interact::open(&WebUrl)`; build the address with `support::WebUrl` (`WebUrl::root(rt).repo(&slug).segment("pulls").query(..)`), never with `format!`.
- `@me` is resolved for any user-valued flag, an owner that may be a user included: type the flag as `fjo::args::UserArg` and resolve it with `UserArg::resolve`, `UserArg::resolve_opt` for one that is only there when given, or `args::resolve_users` (one `GET /user` however many say `@me`).

## Output

Every command routes through `support::Emit`. Never `println!` a result directly.

- Give `Emit` the command's `FieldTable` (an operation id or a `forgejo_client::fields` table) so `--json` works and bare `--json` can list names, and fill the shared `Table` it hands the human view.
- Render cells with `cmd::support::render`: `ago`, `date`, `local_time`/`when` and `rfc3339` for timestamps (an unset Forgejo timestamp becomes the `Blank` you pass, never `1970-01-01` or `55 years ago`), `yes_no` for booleans, `state_cell` for state words, `label_chip` and `markdown`. Keep the `Blank` and `YesNo` form the command already prints; a column's blank and yes/no wording is part of its output.
- **Human output goes to stdout; progress and warnings go to stderr.** A `Showing N of M` banner is terminal-only.
- An empty list is **exit 0** with an empty table (or `[]` under `--json`), plus a one-line "no results" note on stderr for a terminal. Emptiness is not an error.
- Never invent field names. `--json` names are the API's own, snake_case — see [output.md](output.md) for why.

## Errors

- A write that Forgejo answers with success and does not make, as its answer or a read afterwards shows, is `support::not_made` (exit 1), never `usage`: the command line was right.
- Report through `forgejo_core::Error`. Do not build strings and do not print your own diagnostics: `error::render` owns presentation, and it guarantees every error carries a "what to do" section.
- A refusal made before any request is `support::usage`, exit 2. A 404 for something the user named keeps its kind, exit code, request and server message: re-point it with `retarget_not_found`, and add the command's own explanation with `with_hint` rather than rewriting the error.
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

- A `FakeTransport` unit test for the request it builds — method, path, query, body (`support::testing`: `transport`, `on`, `calls`, `body`).
- An `insta` snapshot of human output, and one of `--json` output: `testing::output_report` runs a list of command lines through `run_captured` into one reviewable snapshot.
- A live test in `crates/fjo-itest/tests/live_*.rs` with `cover!(porcelain: [..])`, for every leaf.
- A dry-run `Case` (or a `READ_ONLY` entry), and a `SCHEMA` row for a leaf with `--json`.
- A test naming any bug the command's logic exists to prevent.

Golden rule for test names: `merges_with_squash_when_asked`, not `test_merge_2`.
