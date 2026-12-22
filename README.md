# fjo

A command-line interface for [Forgejo](https://forgejo.org), with commands similar to `gh`.

Use `fjo pr`, `fjo issue`, and `fjo repo` for common tasks. For other API operations, use `fjo raw` or `fjo api`. The generated `raw` commands cover all 512 operations in the bundled Forgejo 17.0.2 API specification, and every one that a single test instance can reach (502 of them) is driven against a real Forgejo by the integration suite.

## Install

### Linux and macOS

```bash
curl -fsSL https://raw.githubusercontent.com/perfectra1n/fjo/main/install.sh | sh
```

Installs to `~/.local/bin` (never needs `sudo`), verifies the published SHA-256, and installs shell completions (`fjo completion --help`: they call `fjo` back on each TAB, so issue numbers, labels, branches and other values complete from your instance; `fjo config set api_completion disabled` turns that off). It probes your system to choose between the glibc and the statically linked musl build, so older distributions get a binary that actually runs. Set `FJO_INSTALL_DIR` to install elsewhere, or `FJO_VERSION` to pin a release.

### Windows

```powershell
irm https://raw.githubusercontent.com/perfectra1n/fjo/main/install.ps1 | iex
```

### Container

```bash
docker run --rm -v "$PWD:/workspace" -e FJO_TOKEN ghcr.io/perfectra1n/fjo pr list
```

Images are published to `ghcr.io/perfectra1n/fjo` for `linux/amd64` and `linux/arm64`, tagged `latest`, `X.Y` and `X.Y.Z`. The image contains `git`, because `fjo` reads the checkout to work out which server and repository a command is for. Authenticate with `FJO_TOKEN`: a container has no keyring for `fjo auth login` to write to.

### Manual download

Archives for every supported target are attached to each [release](https://github.com/perfectra1n/fjo/releases), each with a `.sha256` beside it and shell completions inside. Releases after v0.3.4 also attach each target's binary on its own, which is what `fjo upgrade` downloads.

Pick `-gnu` on Ubuntu 22.04+, Debian 12+, or Fedora 36+. Pick the statically linked `-musl` on anything older, on Alpine, and on RHEL/Rocky/Alma 9 and Amazon Linux 2023 — those ship glibc 2.34, just below what the `-gnu` build needs. `install.sh` makes this choice for you.

### From source

```bash
cargo install --git https://github.com/perfectra1n/fjo --locked fjo
```

Requires Rust 1.95 or newer. The trailing `fjo` names the package to install: the workspace root is a virtual manifest, so cargo needs to be told which one. `--locked` builds against the committed `Cargo.lock` rather than re-resolving.

Then log in to your Forgejo server:

```bash
fjo auth login --host git.example.org
```

Run the commands below from a repository checkout, or pass `-R owner/repo` to select a repository.

```bash
fjo pr list
fjo pr create --fill                     # use the branch's commits for the title and body
fjo issue list --label bug --state all -L 50
fjo release create v0.1.0 ./dist/*        # create a release and upload its assets
fjo ci                                   # CI for the branch you are on; exit 1 red, 8 running
sha=$(git rev-parse HEAD)                # merge what you see once every check passed, and no later push:
fjo pr checks --watch --match-head-commit $sha && fjo pr merge -s squash --match-head-commit $sha
fjo commit status main                   # a commit's checks; exit 1 failed, 8 pending
fjo branch protect main --required-approvals 2 --add-status-check ci/build
fjo tag protect 'v*' --add-allowed myorg/release
fjo ci logs 42                           # logs of the failed jobs in pull request 42's CI
fjo run watch 1234 --exit-status         # wait for an Actions run to finish
```

Use `fjo --help` to list command groups, or add `--help` to any command.

## Updating

```bash
fjo upgrade              # install the newest release, if it is newer than this one
fjo upgrade --check      # only report: exit 0 if current, 3 if a newer release exists
fjo upgrade v0.3.5       # install exactly that version; an older one rolls back
fjo upgrade --force      # reinstall even if that version is already installed
```

`fjo upgrade` downloads the build for the platform the running binary was compiled for (a glibc build stays glibc, a musl build stays musl), checks its SHA-256, runs it once to confirm it starts and reports the right version, and then renames it over the installed binary. If anything fails, the installed binary is left as it was. Completion scripts that `install.sh` installed are regenerated; none are created. A binary you run through a symlink is replaced where the link points.

It only happens when you run it. `fjo` never checks for updates in the background, no other command prints an update notice, and nothing else contacts github.com. The requests are unauthenticated: no Forgejo token and no GitHub token is sent. If the release list cannot be read (GitHub allows 60 unauthenticated API requests an hour per address), that is reported as an error, never as "up to date"; `fjo upgrade v<version>` does not use the API.

The checksum is published in the same release as the binary, so it detects a corrupted or truncated download, not a compromised release. What is trusted is HTTPS to github.com, the same as `install.sh`.

`fjo upgrade` refuses, and says what to do instead, when:

- the binary was installed with `cargo install` (it is under `$CARGO_HOME/bin` or `~/.cargo/bin`): update it with `cargo install`;
- it is running in the container image, which sets `FJO_CONTAINER=1`: pull a newer image tag;
- its directory is not writable by you: whatever installed it there should update it. `fjo upgrade` never asks for `sudo`.

Releases up to v0.3.4 have no standalone binary, so `fjo upgrade v0.3.4` prints the `install.sh` command (with `FJO_VERSION`) that installs that version instead. `fjo upgrade --check` works everywhere, including where upgrading is refused.

## Status

`fjo` is under active development. Coverage is measured rather than described:

| Plane | Surface | Covered |
| --- | --- | --- |
| Request contract (hermetic) | generated operations | 512 / 512 |
| Against a real Forgejo | generated operations | 502 / 502 |
| Against a real Forgejo | porcelain commands | 268 / 268 |

The contract plane checks that every generated command composes the request its metadata declares — method, path substitution, per-parameter encoding, query keys, body types. It runs in the ordinary test suite and needs no Docker.

The live plane boots a throwaway Forgejo 17.0.2 and drives real lifecycles against it. It is the only thing that can show the server disagreeing with its own published specification, and it regularly does.

Ten operations are held unreachable in [`spec/live-coverage.toml`](spec/live-coverage.toml), each with a reason and what would unblock it: all ten are ActivityPub routes that need a second federating instance and HTTP-signed requests. No gap remains on either plane, and the coverage ratchet keeps it that way: a new command without a live test fails CI.

```bash
mise run test             # hermetic: contract plane included, no Docker
mise run itest            # the live plane (needs Docker)
mise run coverage-check   # both, then the ratchet that prints the table above
```

See [`crates/fjo-itest/tests/`](crates/fjo-itest/tests/) for the cases covered.

One known limitation: permission advice for `fjo api` infers the required token scope from the URL. It can differ from the scope recorded for the equivalent generated command.

## API access

### Common commands

Commands such as `fjo pr`, `fjo repo`, and `fjo issue` infer repository context, prompt for missing values, and format results as tables. Some combine several API requests. These hand-written commands are called *porcelain* in the contributor documentation.

### Generated commands: `fjo raw`

`fjo raw` provides typed flags for every operation in the bundled API specification. Each command's help shows its HTTP method and path. Path parameters can be positional arguments or flags.

```bash
fjo raw --help
fjo raw search pull request
fjo raw repo list-git-hooks myorg myrepo
fjo raw repo get-contents myorg myrepo src/main.rs
```

Use `--dry-run` to inspect a request without sending it:

```console
$ fjo raw repo create-pull-request myorg myrepo \
    --title "Fix typo" --head fix --base main --dry-run
Dry run: would send POST https://forgejo.example.com/api/v1/repos/myorg/myrepo/pulls
  {
    "base": "main",
    "head": "fix",
    "title": "Fix typo"
  }
```

`--body-file -` reads a JSON body from stdin. Individual field flags override values in that body. If an operation has its own `--repo` parameter, use `-R` for the global repository option.

### Direct requests: `fjo api`

Use `fjo api` for a specific path under `/api/v1`, including endpoints newer than the bundled specification. `{owner}`, `{repo}`, and `{branch}` use the resolved repository context.

```bash
fjo api version
fjo api user --jq .login
fjo api 'repos/{owner}/{repo}/pulls' --paginate --jq '.[].number'
fjo api -X POST -f title=hi 'repos/{owner}/{repo}/issues'
fjo api -i repos/myorg/myrepo             # include the status line and headers
```

`-f` sends string values. `-F` accepts JSON types or reads a file when the value starts with `@`; `@-` reads stdin.

## Output

Tables use aligned columns in a terminal and tab-separated values when piped. Piped tables have no headers or padding and preserve empty cells. Progress and warnings go to stderr.

```bash
fjo pr list
fjo pr list | cut -f2
fjo pr list --json number,title,head_branch
fjo pr list --json number --jq '.[].number'
fjo pr list --json                       # list available fields without a network request
fjo pr list --json number,title,updated_at \
  --template '{{range .}}{{tablerow .number .title (timeago .updated_at)}}{{end}}'
```

JSON field names match the API, usually in `snake_case`. `--jq` runs in-process; no separate `jq` installation is needed. `--template` supports Go-style templates and table helpers.

Use `--paginate` to fetch all pages, `--limit N` to cap the total number of items, or `--page N` for the Nth slice of a list. `--csv number,title` writes the same fields as CSV, and `fjo schema` lists the fields of every command except the `fjo raw` operations as JSON. See [Output](docs/output.md) for formatting rules, pagination, and exit codes.

Any command that changes something can be previewed with `--dry-run`: it reads what it needs, stops at its first write, and prints that request (or `git` command) instead of sending it. `--no-input` turns every prompt into an error naming the flag to pass instead, and `FJO_ERROR_FORMAT=json` reports failures as one line of JSON. `fjo help environment`, `fjo help exit-codes` and `fjo help formatting` cover the rest, and `fjo man` prints man pages.

## Differences from `gh`

| Option | `fjo` behavior |
| --- | --- |
| `--json` fields | API names such as `head_branch`, not `headRefName` |
| `--json` without fields | Lists available fields on stdout and exits successfully, without a request |
| `-R/--repo` | Selects `owner/repo`, not a Git remote name |
| `--template` | Formats output; use `repo edit --as-template` or `repo create --from-template` for template repositories |
| `--limit` | Caps result counts; use `quota rules create --bytes` for storage limits |

`-t` is reserved for output templates, so titles use `--title`. `-L` is short for `--limit`, on every list; `repo sync` uses `-f` to force a sync. See [Differences from gh](docs/gh-differences.md) for details.

## Accounts and authentication

You can configure multiple servers and multiple accounts per server:

```bash
fjo auth login --host codeberg.org             # paste a token
fjo auth login --host codeberg.org --web       # or log in through your browser
fjo auth status
fjo auth switch --host codeberg.org
fjo pr list --host git.example.org
```

Which server a command talks to is decided in this order: `--host` (or `$FJO_HOST`/`$FORGEJO_HOST`), then a host named inside `-R host/owner/name`, then the current checkout's git remote, and only then the `active` host. So `fjo pr list` inside a clone of `code.example/them/proj` talks to `code.example` no matter which host `fjo auth switch` selected last. Of a checkout's remotes, only those on the instance `--host` names count then; with none there, a command that needs a repository asks for `-R owner/name`. `fjo repo set-default` settles a checkout with several plausible remotes. `--debug` prints the host and the repository it was chosen for, so you can always see why.

`--web` uses Forgejo's own OAuth2 provider: your browser opens, you click Authorize, and no secret crosses the clipboard. The session renews itself and lapses after about 30 days, so CI should keep using a token, which does not expire. Over SSH, add `--no-browser`. See [OAuth login](docs/oauth.md).

Tokens are stored in the OS keyring when available. Without a keyring, use `FORGEJO_TOKEN` or explicitly choose file storage. Token files use `0600` permissions.

An instance behind a private CA, one that requires a client certificate, or one behind an access proxy that wants headers is set up once, and every later command (API, web and git) uses the settings:

```bash
fjo auth login --host git.internal --ca-file corp-ca.pem --with-token < token.txt
fjo config set client_cert ~/me.pem --host git.internal
fjo config set headers 'CF-Access-Client-Secret: $CF_SECRET' --host git.example.org
```

A bot that has only a password can get a scoped token without a browser: `printf '%s' "$PASS" | fjo auth login --host git.example.org --login bot --with-password --create-token --scopes write:repository`.

Instead of a token, a login can sign every API request with an SSH key that is on your account: `fjo auth login --host git.example.org --ssh-key ~/.ssh/id_ed25519`, or `--ssh-agent-key` to have ssh-agent sign (RSA keys too). Git over HTTPS, the package registries and private release attachments still need a token.

`fjo auth setup-git` registers a Git credential helper so Git can use your saved token. The helper ignores Git's credential-removal requests, so a rejected push does not remove your `fjo` login. `--all` configures every host you have a login for, `--local` writes the current repository's configuration instead of your global one, and `--keep-helpers` keeps the host's other helpers and adds fjo's after them.

## Forgejo features

```bash
fjo pr create --agit --topic fix-typo
fjo pr backport 42 --to release/1.2
fjo pr clean 42
fjo times add 42 1h25m
fjo stopwatch start 42
fjo wiki list
fjo quota status
fjo quota rules create small --bytes 1GiB --subject size:all
fjo mirror add https://github.com/example/repo --interval 8h
fjo package list myorg --type cargo
fjo transfer start newowner
fjo admin user list
```

AGit creates a pull request by pushing to `refs/for/<branch>/<topic>`, without a fork or new branch. Push the same topic to update the request. Use `--force-push` after rewriting the commits.

Repository Git hooks are available through `fjo git-hook list`, `view`, `edit`, and `disable`. Disabling a hook clears its script; it does not remove the hook from Forgejo's fixed set.

## Errors

Errors include a description, relevant details, and suggested commands. Server error messages are preserved, with secrets redacted.

When something does not work and the error does not say why, run `fjo doctor`. It checks the host a command in this directory would use (its connection settings, whether it answers, whether your credential works, the repository), git and its credential helper, SSH remotes and the installed completion scripts, and prints the command that fixes a problem where there is one. It contacts only that host and changes nothing; `fjo auth status` checks every saved login.

For repository-related 404 responses, `fjo` checks whether the repository is accessible before reporting a missing resource. If the repository itself is inaccessible, the error lists possible causes rather than assuming it was deleted.

## Limitations

- `~/.ssh/config` is not read, so an SSH `Host` alias in a remote (`git@work-forge:o/r.git`) resolves only once the instance's `ssh_host` names it: `fjo config set ssh_host work-forge --host git.example.org`. `fjo repo set-default` also selects the repository without parsing the remote.
- No third-party extension commands or TUI.
- No translated messages.
- No persistent cache of GET responses. Instance capabilities are cached for the current process.
- `--sudo` is a global option, not a separate per-command option.

## Development

[mise](https://mise.jdx.dev) installs the pinned toolchain and tools from `.mise/config.toml`. Local checks and CI use the same tasks:

```bash
mise run build-release
mise run test             # unit and snapshot tests; no Docker required
mise run test-doc
mise run codegen-check    # check generated code against the bundled specification
mise run itest            # integration tests; requires Docker
mise run ci               # all CI checks
```

`mise tasks` lists available tasks. To run Cargo directly:

```bash
cargo build --release
cargo nextest run --workspace --locked
cargo test --workspace --doc --locked
cargo xtask codegen --check
cargo xtask itest
```

`rust-toolchain.toml` pins the Rust version for Cargo users. The nextest configuration excludes Docker integration tests from the default run; `cargo xtask itest` builds the CLI and runs them against a temporary Forgejo instance.

CI also checks code-quality counts, startup time, and binary size. When a count drops, lower its budget in the same change. See [Ratchets](docs/ratchets.md).

## Project layout

| Crate | Contents |
| --- | --- |
| `forgejo-core` | HTTP, authentication, pagination, errors, configuration, and Git context |
| `forgejo-model` | Generated API types and deserializers |
| `forgejo-client` | Generated client methods and metadata |
| `fjo-raw` | Generated-command CLI built from metadata |
| `fjo` | CLI commands and output formatting |
| `xtask` | Code generation and development tasks |
| `fjo-itest` | Integration tests against Forgejo |

`forgejo-core`, `forgejo-model`, and `forgejo-client` can also be used as a Rust SDK.

## Documentation

- [Upgrading](docs/upgrading.md)
- [API layers](docs/layers.md)
- [OAuth login](docs/oauth.md)
- [Output and exit codes](docs/output.md)
- [Differences from gh](docs/gh-differences.md)
- [Command conventions](docs/porcelain-conventions.md)
- [CI budgets](docs/ratchets.md)
- [Contributing](CONTRIBUTING.md)

## Related tools

- [`gea`](https://github.com/perfectra1n/gea): this project's sibling CLI, for Gitea.
- [`forgejo-cli`](https://codeberg.org/forgejo-contrib/forgejo-cli) (`fj`): another Forgejo CLI.
- [`tea`](https://gitea.com/gitea/tea): Gitea's CLI, also usable with Forgejo.

## License

AGPL-3.0-only. See [LICENSE](LICENSE).
