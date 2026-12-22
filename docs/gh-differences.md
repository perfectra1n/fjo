# Deliberate divergences from `gh`

`fjo` is shaped like `gh` on purpose: transferable muscle memory is most of the value of copying a tool's UX. So every place the two differ is a decision, and every decision has a reason. They are collected here so that none of them later looks like a bug.

If you are coming from `tea` rather than `gh`, jump to [`-R` means something else in `tea`](#-r-means-something-else-in-tea).

## Summary

| Topic | `gh` | `fjo` | Short reason |
| --- | --- | --- | --- |
| `--json` field case | `headRefName` | `head_branch` | `gh`'s rule is *the API's own names*; Forgejo's REST API is snake_case |
| bare `--json` | stderr, exit 1 | stdout, exit 0, no request sent | It is a successful answer to a question |
| `-R/--repo` | `owner/name` | `owner/name` | Same as `gh`. `tea` uses `-R` for `--remote`; we do not |
| template repo flag | `--template` | `--as-template` / `--from-template` | `--template` is the global output formatter |
| quota limit flag | n/a | `--bytes` | `--limit` is the global pagination cap |
| `--title` short | `-t` | none | `-t` is `--template` |
| list cap | `-L/--limit` | `-L/--limit`, global | Every list takes both |
| tables | padded columns | padded columns | Same, and deliberately no box drawing |
| exit codes | 0–4 | 0, 1, 2, 4 identical, plus 3 and 5–8 | More failure modes deserve distinct codes |
| self-update | none (use the package manager) | `fjo upgrade` | `fjo` is installed by a script, so there is no package manager to ask |
| dry run | per command (`--dry-run` on a few) | global `--dry-run` | Withheld at the transport, so every write command has it |
| `--page`, `--csv`, `--no-input`, `--cwd` | not in `gh` | global flags | See 9 below |
| editor | `GH_EDITOR` → config → `GIT_EDITOR` → `VISUAL` → `EDITOR` → `nano` | `FJO_EDITOR` → config → `GIT_EDITOR` → `core.editor` → `VISUAL` → `EDITOR` → `vi` | git's own order after fjo's settings; see 10 below |
| `--paginate` | `gh api` only | every list too | One way to say "all of it"; see 11 below |
| `--web` in a pipe | opens a browser | prints the URL | A script has no browser; see 11 below |
| accounts, teams, keys | none | `admin user`, `team`, `user gpg-key verify` | Edits merge, the owners team is guarded, passwords come from files; see 12 below |
| package upload | none | `fjo package upload`, generic registry only | Other registries have their own clients; see 13 below |
| webhook URLs | none | redacted for humans, `--reveal-url` shows them | A receiver's URL is often its credential; see 13 below |
| `--select` on `repo list` | none | pick a row, then act on it | See 8 below |
| `doctor` | not in `gh` | `fjo doctor`; exits 1 when a check fails, `--json` or not | One command that says what is wrong with this setup; see 22 below |
| completion of values | a few, through cobra | every value `fjo` can name, from the configuration and the instance; `--static` for a script that never runs `fjo` | See 23 below |
| activity feeds | `gh api` | `fjo activity`, `fjo repo activity` | See 8 below |
| import credentials | none | files, stdin or a prompt only | A value on the command line lands in shell history; see 14 below |
| updating what exists | `label create --force` | `--update-existing` | `--force` is a global flag; see 15 below |
| replacing a release asset | deletes, then uploads | uploads, then deletes and renames | A failed upload leaves the old asset; see 16 below |
| Actions logs | with timestamps | without, unless `--timestamps` | See 18 below |
| runners | none | `fjo runner` | See 19 below |

Details below. Divergences 1–3 are also covered in [output.md](output.md), which owns the full output contract; this document adds the flag-level ones.

## 1. `--json` field names are snake_case

`gh` prints `headRefName`, `isDraft`, `createdAt`. `fjo` prints `head_branch`, `draft`, `created_at`.

This looks like broken compatibility, and it is worth being precise about why it is not. `gh`'s camelCase is not a style choice — it is fidelity to GitHub's **GraphQL** schema, which is camelCase. `gh`'s actual rule is *"field names are exactly the API's field names."* Forgejo's REST API is snake_case. Applying `gh`'s rule to Forgejo yields snake_case; copying `gh`'s *output* instead would be cargo-culting the surface while abandoning the principle.

Two concrete payoffs:

**One expression works at every layer.** These are the same filter, and all three work:

```bash
fjo api 'repos/{owner}/{repo}/pulls' --jq '.[].head.ref'
fjo raw repo list-pull-requests myorg myrepo --jq '.[].head.ref'
fjo pr list --json head --jq '.[].head.ref'
```

Under camelCase, layer 1 would pass the API through untouched (`head_repo`) while layers 2 and 3 said `headRepo`. That trap would be permanent and would fire in exactly the situation where someone is debugging.

**Forgejo's own documentation is directly usable.** Every snippet copied from Forgejo's docs or its Swagger UI refers to snake_case names.

And a translation layer would have to be **bijective** for `--json` to round-trip. Is `html_url` `htmlUrl` or `htmlURL`? `ssh_url`? `oid`? Every contested camelization is a bug waiting to be filed. Zero translation means zero of those bugs.

There is deliberately no `--json-case` flag. If you need camelCase, `--jq 'with_entries(...)'` is the documented route — see [output.md](output.md).

## 2. Bare `--json` prints to stdout and exits 0

`gh pr list --json` prints the valid field names to **stderr** and exits **1**. `fjo` prints them to **stdout** and exits **0**.

The user asked what fields exist and received a correct, complete answer. That is success. And treating it as failure makes the most natural discovery workflow impossible:

```bash
fjo pr list --json | fzf --multi | paste -sd,   # pick fields interactively
fjo pr list --json | grep -i url                # which URL fields are there?
```

It also **short-circuits before the HTTP request**, so discovery needs neither authentication nor a network:

```console
$ fjo pr list --json | head -4
additions
allow_maintainer_edit
assignee
assignees
```

On a terminal the listing gains aligned type and description columns; piped, it is bare names one per line, so the pipelines above work. An unknown field gets a Levenshtein-1 "did you mean" plus the full list, and exits 2.

## 3. `-R` means something else in `tea`

`fjo` follows `gh`: `-R/--repo` takes `owner/name` (and also `host/owner/name` or a full URL).

```bash
fjo pr list -R myorg/myrepo
fjo pr list -R git.example.org/myorg/myrepo
fjo pr list -R https://git.example.org/myorg/myrepo
```

`tea` spells `-R` as `--remote` and gives it a git remote *name*. Those two meanings are close enough to be dangerous: `fjo pr list -R origin` is a repository named `origin` with no owner, not the `origin` remote.

So `--remote` is answered, not ignored. Typing it anywhere gets an explanation naming `-R owner/name` and `fjo repo set-default`, instead of clap's generic "a similar argument exists: `--repo`". It is hidden, and it is deliberately **not** a global flag: every global is propagated into every subcommand, clap answers a duplicate long name with a *panic*, and `--remote` already exists with its real meaning on `pr create`, `repo create` (also `-r`) and `repo fork`. A global copy would crash all three. Instead there is a non-global copy on the root, which catches `fjo --remote origin pr list`, plus a check that recognises clap's own unknown-argument refusal, which catches `fjo pr list --remote origin` — where a `tea` user actually puts it. Neither path can reach a command that has a real `--remote`, because clap accepts it there and never errors. See `crates/fjo/src/main.rs`.

`--hostname` **is** accepted as a hidden alias of `--host`, so `gh`'s spelling works.

The hidden `tea` command aliases exist too: `pull` → `pr`, `labels` → `label`, `ms` → `milestone`, `login` → `auth login`, `whoami` → `auth status`. They are hidden in the strict sense — they work, and they appear in no `--help`, no completion, and no `fjo alias list`; `gh`'s names remain the only names the tool advertises. They live in one table, `fjo::cmd::alias::BUILTIN`, and are applied by the same argv rewrite that expands your own aliases, which is why two of them can expand to two words. Your own alias of the same name wins:

```bash
fjo alias set whoami 'api user --jq .login'   # replaces the built-in
```

## 4. Three flags renamed because a global owns the name

clap answers a duplicate long name with a **panic**, not an error. A command declaring a flag a global already owns would therefore crash on an ordinary command line instead of printing a usage message — which is how all three of these were found, by a test that walks the whole command tree through clap's own consistency checks.

| Command | Spelling | Instead of | Because |
| --- | --- | --- | --- |
| `repo edit` | `--as-template` | `--template` | `-t/--template` is the global Go-template output formatter |
| `admin repo create` | `--as-template` | `--template` | same |
| `repo create` | `--from-template <owner/name>` | `--template` | same |
| `quota rules create`, `quota rules edit` | `--bytes <size>` | `--limit` | `--limit` is the global pagination cap |
| `admin quota rule create`, `admin quota rule edit` | `--bytes <size>` | `--limit` | same |

```bash
fjo repo edit myorg/myrepo --as-template
fjo repo create myorg/newrepo --from-template myorg/template-repo
fjo quota rules create small --bytes 1GiB --subject size:all
```

The fix is deliberately a per-command rename rather than suppressing the global for that subtree: clap's `global` suppression is tree-wide, so one command declaring `--limit` would delete the global `--limit` everywhere else in the tool.

Three short flags are reserved by globals for the same reason:

- **no `-t` for `--title`** anywhere. `-t` is `--template`. `fjo pr create --title x`, `fjo issue create --title x`.
- **`-L/--limit` is global**: `fjo pr list -L 50` and `fjo -L 50 pr list` are the same command, and every list takes it.
- **`-f` has no long form** on `repo sync`. `fjo repo sync -f` resets a diverged local branch; the global `--force` means "allow binary output to a terminal", which is a different thing.
- **`repo list` and `search repos` take filters `gh` lacks**, beside `gh`'s own, with the same meanings on both: `--no-mirrors` leaves pull mirrors out (`--source --no-mirrors` is "neither a fork nor a mirror"), and `--mirror` keeps only them. `--source` means "not a fork", as in `gh`. `--visibility` takes `public` and `private` only: a Forgejo repository has no `internal` of its own.

`fjo upgrade --force` is the global `--force`, read by that one command as "reinstall even if this version is already installed". `upgrade` writes no response body, so the flag's usual meaning has nothing to apply to there, and `--force` is the word every self-updating tool uses for it. `fjo upgrade --help` says so, because the global's own help line still describes binary output.

## 5. `fjo reaction add -1` is a reaction, not a flag

`-1` is one of the two most common values `fjo reaction add` takes — Forgejo's thumbs-down — and clap read it as a flag. It is parsed as a value.

```bash
fjo reaction add --issue 42 +1
fjo reaction add --issue 42 -1
```

## 6. No box-drawing, one table implementation

Output is space-padded columns with no borders, which is `gh`'s look. There is exactly one `Table` implementation, shared by the default human renderer and the `tablerender` template helper — two width algorithms would inevitably drift, and `--template` output would stop lining up with default output for the same data. Widths use `unicode-width`, so CJK and emoji align.

## 7. Exit codes 0, 1, 2 and 4 match `gh`; 3 and 5–8 are additions

| code | meaning |
| --- | --- |
| 0 | success — **including an empty result set** |
| 1 | generic failure |
| 2 | usage error |
| 3 | a newer release is available (`fjo upgrade --check`) |
| 4 | authentication or authorization required |
| 5 | not found |
| 6 | network or transport failure |
| 7 | server error (5xx) |
| 8 | no result yet: rate limited, checks or CI still pending |
| 130 | interrupted |

An empty list is success, exactly as in `gh`: `fjo pr list --json number` on a repository with no open pull requests prints `[]` and exits 0, so `if fjo pr list ...` tests reachability rather than emptiness.

`gh` gives 3 no meaning, so using it disturbs nothing ported from `gh`. It is not a failure: see [output.md](output.md#exit-codes) for why "an update is available" needs a code that no failure shares.

## 8. Things `gh` has no equivalent of

- **`fjo raw`** — a complete, generated command for every one of the 512 API operations. `gh` has `gh api` and nothing between it and the porcelain. See [layers.md](layers.md).
- **`fjo admin`** — instance administration. `gh` has no admin surface at all, because GitHub Enterprise administration is not in the API `gh` targets.
- **`fjo ci`** — CI for a pull request, branch or commit (or the branch you are on), keyed by the commit rather than by run id: `fjo ci`, `fjo ci logs`, `fjo ci watch`, `fjo ci rerun`. `gh` splits this between `gh pr checks` and `gh run`, which works on GitHub because a pull request's runs carry its branch. Forgejo files a `pull_request` run under the pull request instead (its ref reads `#12`), so finding it by branch silently misses it; `fjo ci` resolves every target to a SHA and lists runs by `head_sha`. It exits 1 when a run failed and 8 while one is running, like `gh pr checks`; `fjo ci watch` also exits 8 when no run appears within `--appear-timeout`. `fjo ci rerun` reruns the failed jobs of every failed run, and `fjo run rerun` reruns one run, its failed jobs (`--failed`) or one job (`--job`), as `gh run rerun` does. Both need Forgejo 17, the first release with rerun routes. It has no route for "the failed jobs", so `--failed` and `ci rerun` rerun each failed job in turn.

- **`fjo pr threads`, `reply`, `resolve`, `unresolve`**, and `pr review --line PATH:LINE=TEXT` — the inline half of a review. `gh` has none of these: replying to a review comment is a raw `gh api …/comments/{id}/replies`, and resolving a thread is a GraphQL `resolveReviewThread` mutation. Forgejo's API has neither route, as of 17.0.1. `fjo` replies by adding a comment to the thread's review on the thread's line, which the UI renders in the same conversation. It resolves through the web UI's own `resolve_conversation` route, so `resolve`, `unresolve` and `reply --resolve` need a web session (`fjo auth login --with-password`, or `FJO_WEB_SESSION` in CI). Resolving a *reply* leaves the conversation open, because only the thread's first comment carries its state, so `fjo` maps any comment id or comment URL to its thread first. They keep `gh`'s shape: the positional is the pull request (`[<number> | <url> | <branch>]`, inferred when left out), and the comment is a flag, `--to` on `reply` and a repeatable `--comment` on `resolve` and `unresolve`. A comment URL pasted from the web UI names both, so `fjo pr resolve https://…/pulls/42#issuecomment-7` works on its own. `pr threads --review ID` lists one review's threads, your pending review's included.

- **`fjo activity` and `fjo repo activity`** — the activity feed of you, a user, an organization (`fjo activity acme`), a team (`--team acme/core`) or a repository, one line per event in words ("pushed to", "opened issue") with what it touched ("2 commits to main: Fix x", "#12 Crash on start"). `gh` has no feed command; GitHub's events API is reached through `gh api`. `--date` keeps one calendar day in the server's time zone, because that is what the routes filter by; `--json` passes the server's own `Activity` objects through.

- **`--select` on `repo list`** — pick one row from the list on a terminal (typing filters), see it, and choose what to do next: clone it, fork it, open it in the browser. `gh` has no picker. The follow-ups are ordinary `fjo` command lines (`fjo repo view o/r`, `fjo repo clone o/r`) that fjo runs for you once the list has finished, with the list's instance and every identity or transport global (`--login`, `--sudo`, `--cwd`, `--color`, `--debug`, the retry and TLS flags; not `--otp`, a one-time code a follow-up asks for itself), so they behave exactly as if you had typed them. It needs a person: `--json`, `--csv`, `--jq`, `--template`, `--web`, `--paginate`, `--dry-run` and `--no-input` are refused with it, and so are `--output` and a pipe.

- **`fjo upgrade`** — replaces the running binary with a release from GitHub: the newest, or a version you name, including an older one. `gh` is installed by a package manager and leaves updating to it; `fjo` is installed by `install.sh` into `~/.local/bin`, where nothing else would ever update it. It runs only when asked — no background check, no notice under other commands — sends no token, and refuses where something else does own the binary (`cargo install`, the container image, a directory you cannot write). `fjo upgrade --check` exits 3 when a newer release exists.

- **`fjo commit`** — commits: `list`, `view`, `diff`, `compare`, `status`, and `pr`, which shows the pull request that was merged as a commit. `gh` has no commit group. Without a REF, a verb acts on the branch you are on as the server has it (or on the commit a detached HEAD is at), and outside a checkout of the repository on the default branch. `HEAD` as a REF, there and in `branch create --source` and `tag create --target`, is the commit checked out here, not the server's `HEAD`, and must have been pushed. Where a branch and a tag have one name, a read says on stderr which commit it went by, `branch create` and `tag create` refuse, and `heads/NAME` or `tags/NAME` chooses. `fjo commit status` prints the table of `fjo pr checks` and exits the same way: 1 when a check failed, 8 while one is pending. `fjo pr checks` also exits 8 while a check the base branch requires has not reported at all, which `gh pr checks` does not say. `fjo commit compare` takes `BASE...HEAD` and refuses `BASE..HEAD`, which Forgejo would answer as if it had three dots. It takes a fork's ref as `OWNER:REF`; the compare page's `OWNER/REPO:REF` has no counterpart in the API. `fjo commit pr` finds the merge commit, the squashed commit or the last rebased one, which is what Forgejo records, not every commit a pull request brought in.

- **`fjo branch`** — branches on the server: `list`, `view`, `create`, `rename` and `delete`. `gh` has no such group. `list` marks the default and the protected branches; `delete` takes several names, checks them all before it deletes any, and refuses the default branch and protected ones. Forgejo closes the open pull requests from a deleted branch and into it, so `delete` leaves a branch that has any in this repository, in the one it was forked from or in a fork, and names them. It also leaves one when it cannot find out, as when the server fails to answer; for a repository that you may not see it says so and goes on. `--close-prs` deletes the branch all the same, which `--yes` alone does not. `protect` and `unprotect` change the protection rules, and `protection list` and `view` show them. A rule is named by the branch or pattern it protects (`fjo branch protect main`, `fjo branch protect --pattern 'release/*'`); a rule for one branch escapes the glob characters in its name, because Forgejo reads every rule name as a glob. On an existing rule only the settings a flag names change, and the lists change through `--add-pusher`/`--remove-pusher` and `--add-status-check`/`--remove-status-check`, so nothing another administrator set is dropped. `unprotect` takes the exact name, upper and lower case included: a repository can have the rules `main` and `Main`, and an `unprotect` typed twice would otherwise remove both. Forgejo applies one rule to a branch, a plain name before any glob and then the older glob, so a branch a glob already protects gets no rule of its own unless `--separate-rule` asks for one, which starts from the settings of the glob's; a `--pattern` that an older rule comes before is warned about, and after a write the branch is read again to see that it has the rule. A new rule requires one approval and allows no direct pushes unless the flags say otherwise, where Forgejo's own default is no approval.

- **`fjo tag`** — tags on the server: `list`, `view`, `create` and `delete`, and the rules that say who may create and delete them: `protect`, `unprotect` and `protection list`. `gh` has no such group. A rule is named by its pattern (`fjo tag protect 'v*'`), never by the id Forgejo's routes take, and must allow somebody, because one that allows nobody blocks every matching tag for everybody. `fjo tag create --message` makes an annotated tag; there is no `-m`, which means milestone everywhere in `fjo`. A tag a release has is refused by `delete`, which names the `fjo release delete` that takes both.

And several groups have no GitHub counterpart to copy from, so their shape is `fjo`'s own following the same verbs: `times`, `stopwatch`, `wiki`, `quota`, `mirror`, `package`, `transfer`, `nodeinfo`, `block`.

`fjo pr merge` also takes two styles `gh pr merge` has no counterpart for: `-s fast-forward-only`, and `-s manually-merged --commit <SHA>`, which records a pull request whose change already reached the base branch outside Forgejo as merged by that commit. The repository has to allow manual merges first (`fjo repo edit --allow-merge-style manually-merged`), and `--commit` takes a commit id, full or abbreviated (`git rev-parse origin/main`), not a branch name. `fjo` expands an abbreviated id to the full one before sending it. Forgejo's manual path skips the usual checks and the auto-merge schedule and deletes no branch, so `--auto`, `--subject`, `--body` and `-d` are refused with it. Delete the head branch yourself once anything based on it is retargeted: `git push <remote> --delete <head>`.

`--insecure-skip-tls-verify` is a global flag with no `gh` counterpart: it turns certificate verification off for one command, for an instance behind a self-signed certificate. It covers the API, the web session, and git's own clone, fetch and push of that instance's repositories. For git that means the configured instance URL, and the address the instance's clone URLs use if that is the same host name with another scheme, port or path. A clone URL on a different host name is not covered, because the answer naming it was itself unverified: git checks that host's certificate as usual. Nor does git follow redirects while the flag is on, since it would follow them unverified to any host, so a remote that still uses a renamed repository's old address fails until you update it. The exception is your own git configuration: `http.<url>.followRedirects` for a URL more specific than the instance's still wins. It also does not reach the `fjo` credential helper: git runs that, not fjo, so an OAuth session renewal there uses only the host's stored settings. If the renewal fails on the certificate, the helper says so and hands git the old token; trust the CA (below), or log in with a token instead of OAuth. It warns on stderr every time it is used, and `fjo upgrade`, which downloads from GitHub, always verifies. The flag is never stored, by `fjo auth login` either. Trusting the instance's CA, in the operating system or with `ca_file`, is the better fix.

`fjo auth setup-git --all` configures every host with a login, as `gh auth setup-git` does without `--hostname`; without it `fjo` configures one. Two flags `gh` lacks: `--local` writes the repository's own configuration (the one `--cwd` names) instead of the global one, and `--keep-helpers` adds fjo's helper after the host's others, where `gh` and fjo's default replace them. git hands every helper the credential one of them answered, so a kept helper that saves credentials (`store`, `osxkeychain`) keeps a copy of your token. The host's `ca_file` and client certificate are written for git as well, with `followRedirects=false` beside them (so a remote with a renamed repository's old address needs `git remote set-url`), and `sslVerify=false` never is, even for a host set to `insecure`.

`fjo auth login --with-password --create-token` makes an API token with the account's password (and `--otp` for an account with two factors) and stores it like a pasted one, where `--with-password` alone gets a web session. `--scopes` (or `--scope`) chooses what the token may do, with `read:user` added when nothing named grants it, since the login is checked with `GET /user`; without the flag it gets write on every area but `admin`, said on stderr. `--token-name` names it, by default `fjo`, this machine's name and the time. The password goes to that instance alone and is not kept, and neither it nor the token is printed. An account with a security key cannot use this: Forgejo then takes no password on its API.

`fjo auth login --ssh-key FILE` and `--ssh-agent-key [FINGERPRINT]` log in without a token: every API request is signed with an SSH key that is on the account, which Forgejo looks up by its fingerprint. `gh` has nothing like it. A key file must be ed25519 (an encrypted one asks for its passphrase); an RSA key signs through ssh-agent only, and Forgejo cannot verify ECDSA, DSA or security keys. What the key signs has the account's full rights, so `--scopes` does not apply. Forgejo reads signatures on its API alone, so such a login has no token for `fjo auth token` or git over HTTPS (use SSH remotes), and cannot use the package registries (`fjo package upload`) or read a private release's attachments. A signature is for one method, path, query, `Sudo` and one-time code, and is good for about twenty seconds. It names the `Host` and a digest of the body too, but Forgejo compares neither with anything, so they protect nothing: a server you log in to this way can pass a signature on to any other Forgejo that has the same key, with another body if it likes, and act there as you. If you are a site administrator there, it can add a `Sudo` header of its own, which no signature rules out, and act as any account. So use a key that is only on this one instance, as the login says. fjo signs only what you asked for: it sends signatures to the API of its own instance and nowhere else, and follows a redirect of a signed request only to the same path and query (over `https`, or with a slash more or less at the end). A renamed repository is an error that gives the new name. Over plain `http` anyone on the way can do the same, which the login warns about. Three things break it: a proxy in front of Forgejo that changes `Host` or rewrites the path beyond removing the instance's own prefix; a proxy that takes in the whole of an upload before passing it on (nginx does, unless `proxy_request_buffering` is `off`), when that takes longer than the signature is good for; and a clock that is more than ten seconds off, which fjo sees from the answer and reports instead of using it. Forgejo treats a signature it does not accept as no login at all, so a key removed from the account shows as a 401, or a 404 for something private. SSH certificates are not supported.

Per-host connection settings have no `gh` counterpart either. `fjo auth login --ca-file`, `--client-cert`, `--client-key` and `--header`, or `fjo config set ca_file|client_cert|client_key|headers|insecure VALUE --host HOST`, store how to reach one instance on its entry in `hosts.toml`: a CA to trust on top of the system's, a client certificate for an instance that requires one, headers an access proxy in front of it wants (a `$NAME` value is read from the environment each run), and `insecure = true` to skip certificate checks for that instance alone, warned about on every command. Each host gets its own, so `auth status` checking two hosts sends each only its own certificate and headers. Headers never reach git, nor the other server a download may be redirected to; any other redirect that leaves the instance is an error, except that `fjo api` follows one for a read, with a warning. Names fjo sets itself (`Authorization`, `Cookie`, `Sudo`, `Host` and the like) are refused. `http_timeout` in `config.toml` bounds how long a request may go with nothing moving in either direction, not how long it may take, so a large upload may take as long as it needs. The whole contract is under "Instance settings" in `fjo help environment`.

`fjo config path` prints where `config.toml` and `hosts.toml` live, and `fjo config get KEY --show-source` prints the value in effect and where it came from (`host`, `config`, `instance`, `default`, `env NAME` for an environment variable that decides it, or `git core.editor`). `gh` has neither. Bare `config get` prints the stored value only, so an unset key is an empty line.

`fjo alias set` refuses to replace an alias that expands to something else unless `--clobber` is given, and `fjo alias delete` takes `--all`, as in `gh`; setting the same expansion again succeeds quietly. `fjo alias delete` also takes several names, checking all of them before deleting any, and `--all` asks first, so it needs `--yes` when there is no terminal.

`git_protocol` is `gh`'s key with `gh`'s values (`https`, `ssh`; per host with `--host`). It chooses the URL of the remotes `repo clone`, `repo fork` and `repo create` add, and `--ssh` or `--https` on those commands overrides it for one run; `gh` has neither flag.

`ssh_host` has no `gh` counterpart, because GitHub's SSH host is fixed. An instance is often reached over SSH through an `~/.ssh/config` alias (`git@work-forge:o/r.git`), which names no instance by itself. `fjo config set ssh_host work-forge --host git.example.org` says which: such remotes then resolve to that instance, and the SSH remotes `fjo` writes use the alias too, on the instance's advertised SSH port unless `ssh_host` names one (`work-forge:22`), since a port written in the remote outranks a `Port` in `~/.ssh/config`. `~/.ssh/config` itself is not read.

## 9. Global flags `gh` does not have

- **`--dry-run` is global and stops at the first write.** `gh` has `--dry-run` on a handful of commands, each implemented separately. In `fjo` the API client and the `git` runner withhold every write, so any command can be previewed; the command stops at its first write, because the steps after it usually depend on the server's answer (the number of the pull request it would have created). The report is printed and the exit code is 0. Commands whose effect is local — `config set`, `auth login`, `upgrade`, `release download`, `run download`, `browse` — refuse `--dry-run` rather than pretending. For a single `fjo raw` operation, `--dry-run` describes the request and sends nothing at all, reads included.
- **`--page N`** shows the Nth slice of `--limit` items, counted by items rather than by the server's pages (Forgejo clamps page sizes, so its page 3 is not the same items on every instance). Every list takes it; a command that is not a list refuses it.
- **`--csv FIELDS`** writes the `--json` fields as CSV.
- **`--no-input`** never prompts and never opens an editor; a missing value is a usage error naming its flag. `FJO_PROMPT_DISABLED` does the same from the environment.
- **`--cwd DIR`** runs git in DIR: the checkout is found there, and a path that names a checkout (the directory `repo clone` or `repo fork --clone` clones into, `pr checkout --worktree`, `repo create --source`) is relative to it. Files a command reads or writes (`-F file`, `--output`) stay relative to the shell's directory.
- **`FJO_ERROR_FORMAT=json`** reports a failure as one line of JSON on stderr. `FJ_FALLBACK_HOST` (which the `fj` client reads too) names the instance as a last resort, and inside a Forgejo Actions job `FORGEJO_SERVER_URL` is where the job's token goes. See "Which instance a command talks to" in `fjo help environment` for the whole order.

## 10. The editor follows git's order, `core.editor` included

`fjo` opens the first of `FJO_EDITOR` → `editor` in `config.toml` → `GIT_EDITOR` → `git config core.editor` → `VISUAL` → `EDITOR` → `vi` (`notepad` on Windows). `gh` reads `GH_EDITOR`, its config, then `GIT_EDITOR`, `VISUAL` and `EDITOR`, and falls back to `nano`; it never reads `core.editor`. `fjo` works on git checkouts and opens the editor for text that often ends up in a commit or a pull request, so after its own two settings it follows git's documented order exactly (`git help var`), and an editor configured once for git is the one `fjo` opens. The last resort is git's too: `vi`.

## 11. `--paginate` on every list, `--web` in a pipe

In `gh`, `--paginate` belongs to `gh api`, and a list is read in full by giving `-L` a number large enough. In `fjo` it is a global flag: `fjo issue list --paginate` reads to the last page, as `fjo api --paginate` does.

`--web` opens a browser when stdout is a terminal. When it is not, there is nobody to look at one, so `fjo pr view 42 --web | cat` prints the address instead, and `--output FILE` writes it to the file. `gh` opens the browser either way.

## 12. Accounts, teams and keys: what `fjo` asks and refuses

`gh` has no account administration, teams or GPG verification commands. These are `fjo`'s own, and where they differ from what the API would let you do, it is on purpose:

- **Verbs.** Another account's SSH keys are `fjo admin user key list|add|delete`, matching `fjo user ssh-key`.
- **`admin user rename` asks first** (`--yes` off a terminal): the account's repositories move with it, and the confirmation says how many.
- **Passwords from a file.** `admin user create` and `edit` take `--password-file FILE`, of which only the first line is the password, so a file written by `echo` works; `--password-file -` reads one line of stdin. `--password` still works but lands in shell history, and says so. `create` with neither asks twice on a terminal, and off one refuses, naming `--password-file`: stdin is read only when `--password-file -` asks for it.
- **`team edit --unit` merges.** `--unit repo.code=write` changes that unit and leaves the others at their levels; `--unit repo.wiki=none` takes one away. A bare `--unit repo.code` takes `--permission`'s level, and that is all `--permission` does beside `--unit`; alone, it changes every unit the team reaches. Each unit whose level changed is printed with the old and the new one. Units are checked before anything is sent: an unknown unit, `admin` as a unit's level (it is `--permission admin`), or `write` on an external tracker or wiki (they can at most be read) is a usage error. So is `team create` without a unit or `--permission admin`, which Forgejo answers with a server error.
- **`team edit --no-all-repositories` takes no repository away.** Forgejo only stops adding new ones to the team; `fjo` says so and names `fjo team repo remove`. That command is refused while the team still has every repository, and says when the team had no access to begin with; Forgejo answers success to both.
- **The owners team is guarded.** Changing its permission, units, repository access or name, deleting it, and `team repo remove` on it are refused before any request, with no override: Forgejo ignores access changes to that team and finds it by name, so the alternatives are a silent no-op or an organization without owners. Its description can be edited.
- **`org member publicize|conceal`** default to your own membership, the only one Forgejo lets you change: not even an owner of the organization or a site administrator may publicize another member. A refusal says so. A site administrator can act as the member with `--sudo`.
- **Keys are viewed by id or by name**: `user ssh-key view` takes an id or a title, `user gpg-key view` an id or the GPG key id, matched ignoring case with an exact match winning.
- **`user gpg-key token` and `verify`** prove a GPG key is yours in one pipe: `fjo user gpg-key token | gpg -a --default-key KEY-ID --detach-sig | fjo user gpg-key verify KEY-ID -`.

## 13. Packages: generic upload only; webhooks: redacted URLs and no secret on edit

`gh` has neither a package registry nor webhook commands, so these follow Forgejo:

- **`fjo package upload NAME VERSION FILE…` uploads to the generic registry only.** Every other registry type has its own client (`cargo publish`, `npm publish`, `docker push`), and `fjo` does not wrap them. The generic registry is a plain HTTP `PUT` with no client of its own, so `fjo` is that client.
  - A file cannot be changed once a version holds it. A file name the version already has (compared ignoring case, as Forgejo does) with other content is refused before anything is sent, and one with the same size and SHA-256 is skipped as already stored. Upload a new version instead, or delete the old one with `fjo package delete NAME VERSION`.
  - Names the registry refuses are refused before any request, so an upload never stops halfway on one: a package name beyond ASCII letters, digits and `-_+.`, a file name beyond those, spaces and `=:;()[]{}~!@#$%^&`, and a leading or trailing space. So is a name or version starting with `-`, which every command `fjo` prints naming it would read as a flag.
  - `--sudo` is refused: Forgejo reads it only on `/api/v1`, so the registry would store the file as the token's own user.
  - Each file is one `PUT`, sent once and never retried or redirected. Only the registry's own `201 Created` counts as stored; any other answer, a login page's 200 included, is a failure, and any failure is checked against the version's listing. If one fails after others are stored, the error lists what the version now holds and the command that uploads the rest.
  - A dry run takes each file's size from its metadata and never opens it, so a file of the same name and size already in the version is previewed as sent; the real run compares SHA-256.
- **A package's name is matched as it is stored before a write.** `package delete`, `link` and `unlink` refuse a name that is found only in another case, since Maven keeps two such names apart and Forgejo may leave one out of a listing without a type. `--type` settles it for every other registry. The commands that read use the package found and say how it is spelled.
- **`fjo package delete NAME --all` deletes every version**, and asks you to type `OWNER/NAME` unless `--yes` is given. Forgejo has no route for a whole package, so it is one request per version. A version that is already gone, which a new listing has to confirm, is no failure. When one cannot be deleted, the error names each version that was, and the same command run again deletes what is left.
- **Webhook delivery URLs are redacted in human output.** A receiver's URL is often its credential, so `webhook list`, `webhook view`, and the hook printed after `create` and `edit` show a URL on any other host than the instance as `scheme://host/<redacted>`, whatever the hook's type; a URL on the instance itself loses any `user:password@` and shows a query as `?…`. `fjo webhook view ID --reveal-url` shows the URL whole. `--json` is the API's document and keeps the URL as the server sent it.
- **`fjo webhook edit` refuses a new signing secret.** Forgejo reads a hook's secret only when the hook is created, and ignores one in an edit without a word. `webhook edit --secret-file`, and `-f secret=…` on edit, are therefore usage errors that say to delete and recreate the hook. `webhook create --secret-file FILE` reads the secret from a file, and `--authorization-header-file FILE` the header, on `edit` too (`-` reads stdin, at most one `-` per command), so they stay out of your shell history.
- **`fjo webhook edit` asks before it ends "All events".** A webhook set to all events on the web loses that setting with any edit through Forgejo's API, and with it the events the API cannot switch on again (`package`, and those of action runs, workflow runs and workflow jobs). The API shows the setting only as every event, so a webhook given all of them by name looks the same, though it keeps them. An edit of either is refused, naming the webhook's page on the web, unless `--unset-all-events` is given; the events it switched off are then named on stderr.
- **A webhook's events are checked after the write.** Forgejo answers success for an event it does not know, and for the few its API cannot change on an existing hook, so `fjo` compares the hook it gets back with what you asked for, and exits 1 naming each event that was left as it was. The hook itself is made or changed all the same. `issues` and `pull_request` stand for every event of their kind; `issues_only` and `pull_request_only` for the bare one.

## 14. `repo migrate` takes source credentials from a file, stdin or a prompt, never a value

`gh` has no import command. `fjo repo migrate` copies a repository from another server, and Forgejo does the copying, so a source that asks for a login has to be given one. There are two ways, and neither is a value on the command line, which lands in shell history and in the process list:

- `--auth-user USER`, with the password from `--auth-password-file FILE`, a hidden prompt, or the first line of a pipe.
- `--auth-token-file FILE` or `--with-token` (a hidden prompt, or a pipe), for a `--service` with an API. A plain git source and OneDev take a user and a password only, because Forgejo has no use for a token there. Forgejo signs in to the API of Pagure and of Bitbucket Data Center with a token only, so `--auth-user` alone is refused when issues or pull requests are asked for. With a token, it imports only the private issues of a Pagure project, and `fjo` warns of it.

`-` as the file is stdin, so `pass show github | fjo repo migrate URL --service github --auth-token-file - --private` works. Under `--dry-run` nothing is read, and the report shows a mask where the secret would go.

An address with credentials in it (`https://user:pass@host/…`) is refused, because Forgejo refuses a user in the address and stores and shows the rest of it. So is any address with an unencoded `@` anywhere in it, for `repo migrate`, `repo create --mirror-from` and `--lfs-endpoint` alike: programs disagree about which `@` ends a username. A literal `@` in a path is written `%40`, which Forgejo decodes. `mirror add` warns instead, except about an ssh address whose `@` ends a bare login (`git@host:o/r`).

What to copy besides the git data is asked for (`--issues`, `--wiki`, `--releases`, …). Forgejo cannot import everything from every forge, and says nothing of what it leaves out, so `fjo` refuses to ask for it: from OneDev and Pagure there are no releases, from Gogs no pull requests or releases, and from Bitbucket Data Center only pull requests. Forgejo switches the wiki off in a repository imported with its releases only, and the releases off in one imported with its wiki only; `fjo` says so, with the command that switches them on.

Visibility follows `fjo repo create`: `--public` or `--private`, or the prompt, never a default.

## 15. Labels: files, several at once, and no silent duplicates

- **`fjo label export` and `fjo label import FILE`** write and read a label file, one label per line: `#rrggbb name ; description ; exclusive,archived`. The flags are read from the third field on, so a description may be the word `archived`; `#rrggbb name ; ; archived` sets a flag and leaves the description alone. Its first two fields are the plain-text format of Forgejo's own label templates and of `tea labels create --file`, so their files import here, and an export of labels with neither flag is a file they read. The flags field and `#` comments come from Gitea's CLI (`gt label import`); Forgejo and `tea` would read a flags field as part of the description. `gh` has `gh label clone` only. Every row is checked before the first label is written, and an error names the line, as does a name given twice. Names that differ only in case are two labels to Forgejo: `import` makes both, `export` says so on stderr, and `fjo label clone` copies the one whose exact name the target has, or else the first. Importing the same file again changes nothing; `--update-existing` updates the labels that are there, in the fields each row sets.
- **`--update-existing`** updates instead of leaving alone or refusing, on `label create`, `label import` and `label clone` (which called it `--overwrite`, still accepted). Without it, `label create` refuses a name the scope already has, ignoring case. Forgejo would accept the duplicate, and `fjo` addresses labels by name. `gh label create --force` updates in the same way; `--force` is a global flag in `fjo`.
- **`fjo label list -S/--search TEXT --sort created|name --order asc|desc -w`** filter and sort after reading every label, because Forgejo's label routes have no search and cannot sort by creation. `gh label list` has the same flags.
- **`fjo label delete a b`** takes several labels. All of them are looked up before the first is deleted.
- **`fjo label edit` and `fjo label delete` take the exact name**, upper and lower case included, and suggest the close one. A repository can have `bug` and `Bug`, and a `delete` typed twice would otherwise take the other one. GitHub has no two such labels.

## 16. Releases: names, assets and drafts

- **`fjo release view` and `fjo release download` without a tag** use the latest release that is neither a draft nor a prerelease, as in `gh`, and name it on stderr.
- **`fjo release download -p`** takes a name in any case first, and a glob when no asset is called that: `*`, `?` and `[a-z]` as in `gh`, and `{deb,rpm}` as well. `\` before one of these characters takes it literally, so a pattern for a name with brackets, braces or a backslash in it is written `*\[1\].pdf`, `a\{x\}*` or `c\\d*`; without that, `*[1].pdf` is `x1.pdf` and not `x[1].pdf`. `fjo issue attachment download` reads its names in the same way.
- **A release is found by its exact tag.** Forgejo ignores case when it looks one up, so it can answer `V1` with `v1`. `fjo` refuses that answer and names the tag it found. For the same reason `fjo release create V1` is refused when there is a tag `v1`, and `fjo tag delete` and `fjo release delete --cleanup-tag` when another tag, or the tag of another release or draft, differs only in case. The refusal gives the `git push --delete` that deletes the one tag, and says what Forgejo does to the other afterwards: its release becomes a draft, which `fjo release edit --draft=false` publishes again.
- **`fjo release edit-asset TAG NAME --name NEW-NAME`** renames an asset. `gh` has no such command.
- **`fjo release upload --clobber`** uploads the new file under a temporary name, `fjo-replacing-NAME`, deletes the old asset and then renames the new one. `gh` deletes first, so a failed upload leaves the release without the asset. If a later step fails, `fjo` prints the commands that finish the replacement. An asset called `fjo-replacing-NAME` that is there already is what an interrupted replacement left; the next one deletes it with the old asset, once the new file is uploaded. Both files are on the server for a moment, so under a storage quota there must be room for both.
- **`fjo release delete v1 v2` and `fjo release delete-asset v1 a.tgz b.tgz`** take several, and look all of them up before the first is deleted. `delete-asset` and `edit-asset` take the exact name, upper and lower case included: a release can hold `a.tgz` and `A.tgz`, and a `delete-asset` typed twice would otherwise take the other one.
- **`fjo release edit TAG -e` and `fjo release create TAG -e`** open the notes in the editor. `gh` does so only from its prompts. `fjo release edit` refuses empty notes or an empty title, because Forgejo ignores them and reports success.
- **`fjo release list --order asc`** reads every release and reverses the list, because Forgejo has no order parameter.

## 17. Boards: no API behind them

`gh project` drives GitHub's Projects API. Forgejo has none, so `fjo project` uses the routes of the web interface, with the session that `fjo auth login --with-password` saves (see [layers.md](layers.md)).

- **`fjo project edit TITLE --title/--description/--card-type`** changes a board. The form behind it replaces all three together, so `fjo` reads it first and sends back what you did not name. An empty description is refused, because Forgejo ignores it and reports success. Forgejo also opens a closed board of an organisation or a user when it is edited, so `fjo` closes it again.
- **`fjo project create`** refuses a title that a board already has, ignoring case. `--update-existing` changes that board's description and card type instead.
- **`fjo project card remove ISSUE`** takes an issue off its board. An issue is on at most one, so naming it is optional; `--project` makes sure it is the one you mean. `gh project item-delete` takes an item id.
- **`fjo project close|reopen|delete A B`** take several boards, and find all of them before the first is changed. `delete` and `edit` take the exact title, upper and lower case included, for the same reason as `fjo label delete`.
- **The card type is shown by the board's edit form only**, so `fjo project view --json` does not have it.

## 18. Actions runs: finding, waiting for, downloading and cancelling them

- **RUN may be left out** on `run view`, `logs`, `jobs`, `watch`, `rerun`, `cancel` and `download`: on a terminal you pick one, as in `gh`; anywhere else it is a usage error.
- **A run is named by its id (`6442`), its number (`'#3623'`) or its URL.** The web UI shows the number, which starts at 1 in each repository.
- **`fjo run list -W/--workflow`** takes a workflow's file or its name (`-w` is `--web` everywhere in `fjo`). `--commit` takes a short SHA or a revision such as `HEAD`. `--user` and the time flags filter here, because Forgejo has no such filter.
- **Logs have no timestamps** unless `--timestamps` asks for them; `--tail N` keeps the last lines of each job. `run logs --failed` prints only the steps that failed. `run logs --follow` prints a job's log as it is written, which `gh` cannot do.
- **`fjo run watch --timeout` and `run logs --follow --timeout`** exit 8 with the command that resumes the wait. `run watch --expect-head REV` exits 1 when the run is of another commit, before any wait. A wait rides out an instance that is unreachable for a while.
- **`fjo run download`** unpacks artifacts as `gh run download` does. `--zip` keeps the archives, and `--logs` saves the archive of the run's logs. Nothing is written unless everything can be, and an archive with a path outside the directory is refused whole. `-p/--pattern` is not there; `-n` is repeatable.
- **`fjo run cancel`** refuses a run that has ended, where Forgejo answers success. There is no `--force`: Forgejo cannot cancel a run any harder.
- **`fjo run rerun` deletes the run's artifacts**, because Forgejo does, whatever part of the run is rerun.

## 19. Runners, workflows, secrets and variables

- **`fjo runner list|view|create|delete|token`** works on this repository's runners, or with `--org`, `--user` or `--admin` on an organization's, yours or the instance's. `gh` has no such group. A runner is named by its id or its name; a name two runners share is refused with both ids. `delete` takes the exact name, upper and lower case included. Bare digits are an id: only `view` falls back to a runner with that name, and says so, so `delete 12` never takes the runner named 12 (`name:12` does). `create` prints the token one runner connects with, and Forgejo shows it only once. `token` prints the older registration token, which Forgejo 15 deprecated. Forgejo cannot rename, enable or disable a runner.
- **`fjo user token delete`** takes a name or an id. A token can be called `2024`, which Forgejo reads as an id, so `fjo` looks a value that starts with a digit up first, and refuses one that is the name of one token and the id of another.
- **A workflow is named by its file or its name** on `workflow view`, `run`, `enable`, `disable` and `run list -W`. Two workflows of one name are refused with their files.
- **`fjo workflow enable` and `disable` need a web session** (`fjo auth login --with-password`), because Forgejo's API has no route for them, and none that says which workflows are disabled. A disabled workflow can still be started with `workflow run`.
- **`fjo workflow run --follow`** prints the logs of the run it started, then exits 1 unless the run passed, or 8 at `--timeout`. On a terminal, inputs that were left out are asked for, as in `gh`, but not those the workflow gives a default: Forgejo applies it.
- **`fjo workflow run` refuses an input the workflow does not declare**, and a value its choice does not list. Forgejo drops the one and takes the other without a word. Where a workflow's `on:` is written in YAML `fjo` does not read (an anchor, `{…}`), it warns instead, and `workflow list` shows `?` under DISPATCH.
- **`fjo secret set` and `variable set` take `-f/--env-file`**, as `gh` does, and check every name before the first is set. Names Forgejo keeps for itself (`FORGEJO_…`, `GITEA_…`, `GITHUB_…`, and `CI` for a variable) are refused before a request. Forgejo keeps no description of either.

## 20. Issues and pull requests

- **A filter on a name that does not exist is an error.** Forgejo leaves out a label or milestone it does not know and answers with every issue. So `fjo issue list` looks the names of `-l` and `-m` up first, and refuses one that is not there (exit 2). Upper and lower case differ in both filters, and the error says which name is close. A user who does not exist is an error too (exit 5), also for `fjo pr list`.
- **`--kind issues|pulls|all`** on `fjo issue list`. Forgejo's issue route holds pull requests too; `fjo issue list` leaves them out unless asked. With `all`, a `KIND` column tells them apart. `gh` has `is:pr` in its search syntax, which Forgejo's does not know.
- **`--no-assignee`** has no filter on the server, so `fjo` applies it while it reads: `-L 5 --no-assignee` is five unassigned issues.
- **`--since` and `--until`** compare the time an issue was last updated, the only time Forgejo filters by. A bare date given to `--until` includes that day.
- **`fjo issue close`, `reopen`, `delete`, `lock` and `unlock` take several issues**, and the `fjo pr` verbs of the same names several pull requests. All are looked up before any is changed. `gh` takes one.
- **`fjo issue close`, `reopen`, `delete`, `lock` and `unlock` refuse the number of a pull request**, and name the `fjo pr` command. Forgejo's issue routes accept it, and `gh issue close` closes it. The other issue commands take it, `comment` and `attachment` among them, since a pull request is an issue to Forgejo there.
- **`lock` needs a reason** (`-r`). Forgejo requires one and shows it on the conversation. It takes free text besides the four that `gh` knows, so `-r 'moved to the forum'` works.
- **`fjo pr close -d` keeps a head branch that another open pull request uses**, and says so. Forgejo closes every open pull request that has a deleted branch as its head or its base, also one in the repository yours was forked from or in a fork. So `fjo` asks those as well. It cannot ask a private fork, and asks none when there are more than 50: then it deletes the branch and says in how many forks it could not look. The default branch, a protected branch, and a branch that has other commits than the pull request was closed with are kept too.
- **`fjo issue timeline` and `fjo pr timeline`** list what happened: comments, labels, references, pushes and the rest, one row each. `gh` has no command for it. All of it is shown unless `-L` or `--page` cuts it.
- **Due dates, dependencies and a branch.** `create` and `edit` of both take `--deadline DATE`; `create` takes `--blocked-by` and `--blocks`, and `edit` an `--add-` and a `--remove-` form of each; an issue also has `--ref BRANCH`, which must be there (a tag is `refs/tags/NAME`, and a commit its full SHA). `gh` has none of these. A due date is a day: the date as you write it, wherever you and the server are. `fjo` sends the end of that day in the server's time zone, up to two hours early because of daylight saving, and shows the day the server has. A token that can read neither the repository nor an issue of it does not get the time zone; a message then says that the date ends up to a day early. `fjo milestone` reads a bare date the same way. `--json` gives the instant in UTC, which may be the day after.
- **Dependencies are made after the issue exists**, one request each. When one fails, the rest are still made, and the error prints the `fjo issue edit` command for what is left.
- **An issue is on one project board.** So `-p/--project TITLE` on `edit` moves it there from the board it is on, and `--remove-project` takes it off; `gh` has `--add-project` and `--remove-project TITLE`. The title is looked for among the repository's boards, then its owner's, closed ones too. A title that matches exactly comes before one that differs in case, and several that are left are refused with their ids. A note on stderr says which board it was. Forgejo has no API for boards, so this needs a web session (`fjo auth login --with-password`), which is checked before anything is written.
- **Files can be attached to issues, pull requests and comments** with `fjo issue attachment` and `fjo pr attachment` (`list`, `upload`, `download`, `edit`, `delete`), and to a new issue or a comment with `--attachment`. GitHub's API has no way to do this. Forgejo accepts several files of one name; `upload` refuses to add another, or replaces it with `--clobber`, and `--id` picks one of several. `edit` and `delete` take the exact name, upper and lower case included. A file that the instance does not take, because it has attachments turned off or by its list of extensions, is refused before the issue or the comment is written.
- **`fjo issue comment` and `fjo pr comment` also edit and delete by id**: `--edit ID` and `--delete ID`, beside `gh`'s `--edit-last` and `--delete-last`. The id must be of a comment on the issue or pull request you name. `--attachment FILE` adds files to the comment. There is no `--create-if-none`.
- **`fjo milestone`** has no counterpart in `gh`. Milestones are named by title. Upper and lower case count for `edit` and `delete`: titles that differ only in case are two milestones to Forgejo, so a `delete` typed twice could take the other one. `view` shows one with its progress, `issues --kind pulls` or `--kind all` lists the pull requests in it, and `issue add TITLE NUMBER…` and `issue remove` put issues and pull requests in and take them out. Forgejo accepts two milestones of one title; `create` refuses to make a second, or changes the one there is with `--update-existing`. It warns when the new title differs from another only in case.
- **What Forgejo leaves out is said.** Somebody who cannot write to the repository may open an issue, and Forgejo then drops its labels, milestone, assignees and due date without an error. `fjo issue create` warns about it, and `fjo issue edit` and `fjo pr edit` fail, naming what did not change, or the milestone somebody else chose at the same moment. For a token's scopes, labels and dependencies are parts of an issue: `fjo pr edit` needs `write:issue` to change them, or to clear the milestone, and `write:repository` for the rest. Forgejo also ignores new assignees and a new due date on a locked issue, for administrators too; the error says to unlock it first. `fjo pr edit -B` refuses a pull request that is merged already. Of two labels of one exclusive scope (`prio/low` and `prio/high`) Forgejo keeps one, so naming both in one command is refused.

## 21. Pull requests: what `fjo` adds to `gh pr`

- **`pr list --local`** lists the branches of this clone instead, each with its pull request, its state and its checks. An open pull request comes before a closed one. It lists every branch, unless `-L` is given. `--json` has its own fields here: `branch`, `current`, `commit`, `number`, `state`, `title`, `url`, `head_sha` and `checks`.
- **`pr list --milestone`, `--draft`, `--no-assignee` and `--sort`.** Forgejo's list knows neither drafts nor assignees, so `fjo` picks those out of what it answers, looks at ten pull requests for each one asked for, and says when it stopped there. Several `-l` mean all of them. A user or label nobody has is an error, not an empty list.
- **`pr create -r ORG/TEAM`, `pr edit --add-reviewer` and `--remove-reviewer`** ask a user or a team, spelled as `gh` spells it, and add to who was asked before. Only a team of the organization that owns the repository can review: Forgejo passes over any other without a word, so `fjo` refuses it before it opens or changes anything, and looks at the list of reviews afterwards to see that each request is there, also after a request that failed: Forgejo asks one after another. The author of the pull request cannot be asked, and `pr create` refuses them before it opens anything. `requested_reviewers` in `--json` is Forgejo's own field, which keeps whoever has given a verdict; those still asked are the `REQUEST_REVIEW` entries of `pr review list`.
- **`pr create --maintainer-edit`, and `pr edit --maintainer-edit` and `--no-maintainer-edit`.** On GitHub maintainers may push to the head branch unless you say no. On Forgejo they may not unless you say yes, and the repository's own default for it (`fjo repo edit --default-allow-maintainer-edit`) goes for the web page only. `pr create --no-maintainer-edit` is there for scripts written for `gh`. Only the author can change it.
- **`pr diff --path`, `--exclude`, `--name-status` and `--stat`** (also on `commit diff`) pick files out of a diff, or list them. A pattern is a file, a directory (`docs/`), or a glob read as `.gitignore` reads one: with no `/` in it, it matches the file name at any depth (`*.rs`); a leading `/` ties it to the root (`/*.rs`). `docs/` alone is the root's, while `{docs/,src/}`, which is a glob, is such a directory anywhere. A file name with a line end, a quote or a control character in it is printed in quotes, as git prints it. The files picked keep their exact bytes, so they still apply. `gh pr diff --exclude` takes globs only. `pr diff --web` opens the changed files.
- **`pr checks --required` and `--watch` read the checks as Forgejo's merge gate does.** A check the base branch requires is pending until it reports, and fails on a `warning`, on which Forgejo does not merge; a skipped one passes. `--required` lists a missing check as a pending row, also in `--json`, where `state` and `total_count` are then about the required checks alone, and fails when the protection rule cannot be read. `--watch` stops at the first failure, as `gh pr checks --watch --fail-fast` does. It follows the pull request when someone pushes, waits for the first check to report, and exits 8 when `--timeout` (an hour by default) comes first. With `--match-head-commit SHA` a push ends the wait with exit 1 instead; `current` is the head as it is at the start, and `--json sha` prints it. The pull request being merged or closed ends the wait too, with exit 1. `pr status` and `pr list --local` count a missing required check as pending too.
- **`pr merge` merges the head it read.** If somebody pushes in between, nothing is merged; `--match-head-commit` is for the commit you looked at. A pull request that is merged already is no failure. Forgejo ignores without a word a message for `-s rebase` and `-s fast-forward-only`, which write no commit, and a style the repository does not allow when it only schedules the merge; `fjo` refuses both. It says what holds a merge back where Forgejo does not: a draft, a dependency that is still open, a conflict. With `-e`, a first line you leave as it is lets Forgejo write its own subject, from the repository's template if there is one.
- **`pr merge -d`** has Forgejo delete the branch, which first makes the pull requests into it go into the base. A branch another open pull request comes from, the default branch and a protected one are kept, there and here, and so is a local branch with commits that were not merged. When the merge went through and the deletion did not, the error says so and names the command that is left. That is `pr merge -d` again: on a pull request that is merged already it deletes the branch by the same rules, in a fork as well.
- **`pr merge --auto`** has Forgejo merge later, whatever the head is by then. Forgejo looks at it again only when a check succeeds or a review approves, and without a required check it merges at the first of those; `fjo` says when that is how it stands. `--disable-auto` takes it back. To merge only what you see now, name it both times: `fjo pr checks --watch --match-head-commit SHA && fjo pr merge --match-head-commit SHA`. Without that, `pr checks --watch` follows a push, and the merge takes commits nobody looked at.
- **`pr clean`** deletes the branches of a pull request that is merged or closed already, here and on the server; `gh` has no such command. The local branch is found by its name, by the pull request `pr checkout` made it for, or by the head commit (`--ignore-sha` leaves that out). Nothing at all is deleted when the local branch has commits the pull request does not, when the branch on the server has moved since the merge, or when another open pull request uses it. A fork's branch, a protected one and the default branch stay on the server. One that was closed without a merge is confirmed first, or needs `--yes`.
- **`pr backport 42 --to release/1.2`** cherry-picks what the merge left on the base branch, whatever style it was merged with, onto a new branch from each `--to`, pushes it, and opens a pull request with the labels and milestone of the merged one. `gh` has no such command. Your checkout is not touched: the work is done in a worktree under `.git/fjo`. A backport that conflicts is undone and the others are still made; with `--keep` it stays for you to resolve and `git add`, and `fjo pr backport --continue` picks what is left and finishes it, or one that could not be pushed. A backport that lacks one of the commits, because its pick was given up in the worktree, is not pushed without asking: `fjo` names the missing ones and how to pick them, and `--yes` pushes it without them. It needs the branch of the backport checked out in the worktree, with no rebase or other operation under way. The worktree is removed only when everything in it is committed and pushed: a file that is not, an ignored one among them, keeps it, and `fjo` says where it is. Changes that somebody made in a merge commit, such as a conflict resolved by hand, are not picked; a warning names the commit and the files. It is refused in a shallow clone, which may lack some of the commits.
- **`pr review list`, `view`, `submit`, `delete`, `dismiss` and `undismiss`**, and `pr review --pending`, `--in-editor`, `--comments-file` and `--commit`. `--in-editor` opens the diff, and you write a comment below the line it is about; what you wrote is kept when it cannot be sent. Forgejo has one pending review for each person, and makes every other review of theirs part of it, so `fjo` refuses to approve or comment over one you have and names the commands that finish or delete it. Inline comments stand in for the text of a comment only: Forgejo wants one with a change request. `submit` sends the text the pending review has, unless you give another. When Forgejo answers that a review is not in the state that was asked for, the command fails with exit 1 and names the one that shows the review. A line that the diff of the commit under review does not show is refused, since Forgejo would file the comment where nobody finds it. A branch named like one of the verbs is `fjo pr review -a -- list`.
- **`pr update-branch`** has Forgejo bring the head up to date with its base, by a merge or with `--rebase`. Forgejo answers success for a head that has everything already, so `fjo` compares the head before and after and says which it was. Your checkout is not touched; when it is on the head branch, a note says how to bring it level.
- **`pr pin`, `pr unpin`** put a pull request at the top of the list, at `--position N`. Forgejo allows three by default; one more is refused with that as the reason. The position printed is the one it got: past the last place, Forgejo gives the last.
- **A pending review is not always private.** Forgejo's API sends a pending review to everybody who watches the pull request the moment it is started, text and inline comments, by mail, notification and feed, although it stays pending. So `pr review --pending` with inline comments alone starts it the way the web page does, which tells nobody and needs a web session (`fjo auth login --with-password`), and adds later comments over the API route that tells nobody either. Its text is given to `pr review submit`. With a body, only the loud way is left: `fjo` says so and asks, and `--yes` answers for a script. A comment that mentions an issue (`#12`, `owner/repo#12`, or its URL) is read by others too: Forgejo shows it on that issue at once, to everybody who can read the issue, so `fjo` asks about it as well. When you submit the review elsewhere while `fjo` adds to it, `fjo` sends no more, and says when a comment became public.
- **A verdict is for the commit you looked at.** An approval or a change request names the head `fjo` read, and is refused when somebody pushed before it goes out. `pr review submit` refuses one also when the head is not the commit the pending review was started on, since Forgejo would record it for the new head. `--match-head-commit SHA`, the flag `pr merge` has, says which head you mean. `--commit SHA` reviews an older commit; an approval of one counts for the head too, unless the base branch ignores stale approvals, so `fjo` asks before it sends a verdict on one. After a push, Forgejo shows the old diff for a moment: `fjo` waits for it, refuses a verdict on a diff that is not the head's, and `pr diff` says when it shows one. A closed pull request keeps its last diff, and a review with inline comments is of that commit.
- **`pr delete`** removes pull requests for good, with their comments and reviews; the branches stay. Every one named is found before the first is deleted.
- **`pr checkout` never moves work it cannot put back.** A pull request from a fork, one that arrived over AGit, or one whose head is named like the base branch is checked out as `pr/NUMBER`, since a fork's `main` is not yours; `gh` names the local branch after the head. So is a head such as `fix/a` when a branch `fix` is in its way. Run again, it fast-forwards the branch, also the one you are on. A branch with commits of its own is refused without `-f`; `-f` refuses over uncommitted files, and nothing replaces an ignored file. In the middle of a rebase, merge, cherry-pick, revert or bisect it is refused altogether. Commits you made on a detached HEAD are named when you leave them, with the command that keeps them. `--worktree` leaves your checkout alone.
- **A command without a number acts on the branch you are on**: the pull request `pr checkout` made the branch for, or else the one whose head it is. A fork's branch of the same name counts only when your branch tracks it or is at its commit. Name one with `OWNER:BRANCH`.

## 22. `fjo doctor`

`gh` has no doctor. `fjo doctor` checks `config.toml` and `hosts.toml`, the environment, which host a command here would use and why, that host's connection settings (`ca_file`, `client_cert`, `headers`, `insecure`, `http_timeout`), whether the instance answers and is a Forgejo of the version `fjo` was built for, whether the credential works (a token, an OAuth session, an SSH key that signs, and the web session beside it), the repository, git and whether `fjo` is its credential helper for the host, where SSH remotes connect (`ssh_host`), and whether the installed completion scripts came from this version. `fix` is a command that clears what a check found and can be handed to a shell, or null. Where the way out depends on something `fjo` cannot see (whether an unknown remote is a Forgejo, whose name an SSH alias is), `detail` says what and names the command. A variable to clear is only named, since each shell has its own command for that. Of an instance saved under two names, the second entry has a `fix` that removes it only when all it holds is in the first one too.

It checks only the host a command here would use, chosen as every command chooses it; `fjo auth status` checks every saved login. In a checkout that is on either of two saved hosts for all `fjo` can tell, that is what it reports, with the commands that settle it. A login that `$FJO_USER` chose is shown as such. It writes nothing: an OAuth session is reported, never renewed, the web session is read and not tried, `hosts.toml` is not rewritten, and nothing is asked, so an encrypted key or a locked keyring is said to be one and not unlocked. The instance is asked for its version without the credential, so a credential that does not work is not blamed on it. A `git` that has not answered in five seconds is given up on. `fjo upgrade --check` looks for a newer `fjo`; the doctor contacts nothing but the host.

The report is a list of checks (`name`, `status`, `detail`, `fix`), so `--json`, `--csv`, `--jq` and `--template` work on it as on any list. It exits 1 when a check failed, with `--json` too, as `fjo pr checks` does. A warning alone exits 0.

## 23. Shell completion asks `fjo`, and the instance

`gh completion` prints a script that calls back into `gh`, and a few commands complete values. `fjo completion` does the same with clap's engine, and completes values wherever it can tell what an argument names: `fjo raw` operations and their flags, hosts, logins and aliases from the configuration, git remotes and branches, `--json`/`--csv` field names, and from the instance issue and pull request numbers, labels, milestones, branches, tags, releases, workflows, runs, secrets, variables, boards, users, organizations, teams, quota rules and groups, webhooks, wiki pages and more.

**Which host is asked.** The one a command on that line would use, and only when `hosts.toml` saves it (or the environment names it, as in CI) and there is a credential for it. A half-typed `--host` or `-R host/…` is never contacted, and neither is any host in a checkout that could be on two of them. Whether to ask at all is settled from the configuration before a credential is read. `fjo config set api_completion disabled` turns lookups off, for every instance or with `--host` for one.

**What a TAB may do.** One round of requests, each a page of at most 50, not repeated; what has answered within a second and a half is offered. That time is for `git`, the keyring and the instance together, and an instance is asked nothing when `git` did not answer. Nothing is written, printed or asked: no token is renewed, a locked keyring is left locked, and a login that signs with a key in ssh-agent asks nothing, since using that key may want a touch or a PIN. Boards have no API, so they are read from the web pages with the saved web session, and a lapsed one is not renewed. Any failure is simply no candidates. The scripts read the words on the line and never have the shell evaluate them, so a TAB does not carry out a redirection or a `$(…)` you have typed. A line `fjo` is run with is only taken for a TAB in the form the scripts use, so `FJO_COMPLETE` left set in a shell changes no command.

**Which values.** Issues, pull requests, milestones and boards come in the state the command acts on (closed ones for `reopen`, open ones for `close` and `merge`). Labels, secrets and variables come from the scope the line names (`--org`, `--user`, else the repository). `owner/` completes that owner's newest repositories and `owner/na` searches them for `na`; other users than a repository's assignees are searched for by name once something is typed.

**What reaches the shell.** A name a server sent is data, never part of the command: one with a space, a quote, a `$(…)` or a `*` is quoted for the shell it goes to, and for the quotes already open in bash. One with a line break, another control character or a mark that reorders text is left out, and so is one that starts with `-`, except after `--flag=`, where it can only be a value. fish does not escape a leading `~`, so names that start with one are left out there, with the same exception. Every such name is read back in bash 5.3, zsh 5.9, fish 4, PowerShell 7 and elvish 0.21. Windows PowerShell 5.1 has not been tried: the script keeps to what 5.1 has too, but a name with letters outside ASCII may be garbled there, because 5.1 reads a program's output in the console's code page.

`fjo completion <shell> --static` prints the self-contained script clap generates instead, for a shell that should never run `fjo` while completing: it covers commands, flags and `fjo raw` group names only. Every script ends with a comment that says its kind, the version that wrote it and a checksum. A script that was changed since is yours: `fjo upgrade` and `fjo doctor` leave it alone and say so. Otherwise they keep a script's kind, and take one without the comment for a static one, as every earlier `fjo` wrote. The upgrade *to* the first version with these scripts is run by the older `fjo` and installs the dynamic kind; `fjo completion <shell> --static` writes the static one again.

A user alias that has the name of a command added later (`doctor`) no longer runs, typed or reached through another alias: the command does, and each such run says how to rename the alias.
