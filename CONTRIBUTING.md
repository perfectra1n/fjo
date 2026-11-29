# Contributing to fjo and gea

## Two tools, one source

This repository holds two tools: `fjo`, for Forgejo, and `gea`, for Gitea. They are separate binaries with separate versions, releases, installers and images. They are built from **one Cargo workspace** (one `Cargo.lock`, one `.mise/config.toml`, one CI pipeline) and from **one copy of the hand-written code**: a fix is made once and both tools get it. `gea/` holds what is gea's alone and is not code: its README, changelog, installers, Dockerfile and user docs.

```
crates/forge-core/      runtime          src/                 forgejo-core, gitea-core
crates/forge-raw/       layer 2          src/                 fjo-raw, gea-raw
crates/cli/             the binaries     src/, tests/         fjo, gea
crates/xtask/           the generator    src/                 xtask (`cargo xtask`), xtask-gea (`cargo xtask-gea`)
crates/itest/           live tests       src/, tests/         fjo-itest, gea-itest
crates/forgejo-model/   crates/forgejo-client/    generated from spec/forgejo/
crates/gitea-model/     crates/gitea-client/      generated from spec/gitea/
```

### One source directory, two packages

A shared crate is one source directory compiled twice. Next to `src/` sit two directories that hold a `Cargo.toml` and nothing else:

```
crates/cli/src/                 the source
crates/cli/tests/               the integration tests
crates/cli/forgejo/Cargo.toml   package fjo:  [lib] path = "../src/lib.rs", default = ["forgejo"]
crates/cli/gitea/Cargo.toml     package gea:  [lib] path = "../src/lib.rs", default = ["gitea"]
```

Both manifests declare both features and turn on exactly one; `lib.rs` (`main.rs` in xtask) refuses to build with both or neither. Because the sources are outside the package directory, Cargo discovers no targets: each manifest names its `[lib]`, its `[[bin]]` and one `[[test]]` per file in `tests/`. **A new file in `crates/cli/tests/` needs a `[[test]]` entry in both manifests**, and a unit test in `crates/cli/src/lib.rs` fails until it has one. `crates/itest`, the live suites, is laid out the same way and has the same rule and the same test.

`env!("CARGO_MANIFEST_DIR")` is the package directory (`crates/cli/forgejo`), one level below the sources and three below the repository root.

Three rules keep one source correct for both tools.

- **Where the forges differ, the code says so with a feature.** `#[cfg(feature = "forgejo")]` / `#[cfg(feature = "gitea")]`, on the smallest unit that differs: an item, a statement, a match arm, a struct field.
- **Sibling crates have neutral names in code.** Every member depends on its siblings under a rename (`forge_core = { package = "gitea-core", ... }`), so the source says `forge_core::`, `forge_model::`, `forge_client::`, `forge_raw::` and means the right package in each build. A binary or integration test that needs its own package's library aliases it once at the top: `#[cfg(feature = "forgejo")] use fjo as cli;` / `#[cfg(feature = "gitea")] use gea as cli;`.
- **Names a user reads come from `forge_core::identity`.** Never write `fjo`, `gea`, `Forgejo` or `Gitea` in a string; a comment may.

| Macro | Constant | Forgejo build | Gitea build |
| --- | --- | --- | --- |
| `tool!()` | `TOOL` | `fjo` | `gea` |
| `tool_upper!()` | `TOOL_UPPER` | `FJO` | `GEA` |
| `forge!()` | `FORGE` | `Forgejo` | `Gitea` |
| `forge_lower!()` | `FORGE_LOWER` | `forgejo` | `gitea` |

The macros expand to string literals, so they work inside `concat!`, attributes and `const` contexts; the constants are for `format!("{TOOL} ...")`. Two places need the macro form:

```rust
// clap reads only literal doc comments, so help that names the tool is an attribute.
#[command(about = concat!("List the pull requests ", forge_core::tool!(), " can see"))]

// thiserror: pass the name as an extra argument, or build the message with concat!.
#[error("{} refused the token", forge_core::forge!())]
```

Use `long_about` / `long_help` when the doc comment had more than one paragraph. The generator has the same set, plus `xtask!()` (`cargo xtask` or `cargo xtask-gea`), in `crates/xtask/src/forge.rs`.

### Adding something for one forge only

A command, module or file that exists for one forge is a cfg-gated `mod`, and its entry in the command enum and in the dispatch `match` carries the same attribute. `fjo quota` is the example in the tree (`crates/cli/src/cmd/mod.rs`):

```rust
#[cfg(feature = "forgejo")]
pub mod quota;

pub enum Porcelain {
    // ...
    #[cfg(feature = "forgejo")]
    #[command(name = "quota")]
    Quota(quota::Args),
}

// ...and in the dispatch:
            #[cfg(feature = "forgejo")]
            Self::Quota(a) => quota::run(globals, a),
```

The other tool's build never sees the module, so `gea quota` does not exist and nothing about gea's help, completions or binary changes.

Its snapshots land in the shared `snapshots/` directory beside the other tool's. Snapshot names are prefixed with the crate name (`fjo__...`, `gea__...`), so the two never collide; in `crates/cli/tests/`, where the prefix is the test file's name, give a snapshot that differs between the tools a per-tool name.

Per-forge data lives under a directory named for the forge: `spec/forgejo/` and `spec/gitea/`, and inside the shared crates `crates/xtask/src/<forge>/` (the generator's `overrides.toml`, and `stats.rs`, the verified counts for that forge's spec) and `crates/itest/src/<forge>/image.rs` (the image the integration tests boot). The two Rust files are pulled in by a cfg'd `#[path]` module. They are separate files for one reason: a spec bump edits them, and a commit releases only one tool when every file it touches is in that forge's own directories.

### Running things for one tool or both

- **`mise run ci` gates both tools.** Most tasks run workspace-wide: `build`, `test`, `test-doc`, `clippy`, `fmt`, `docs`, `deny` and the text-scan ratchets.
- **Tasks that name a binary, a generator or a spec take the forge from the environment**, `forgejo` by default: `codegen`, `codegen-check`, `update-spec`, `spec-diff`, `itest`, `coverage-check`, `build-release`, `budget-check` and the `dist-*` tasks.

  ```bash
  mise run codegen-check                # Forgejo
  FORGE=gitea mise run codegen-check    # Gitea
  ```

- **Each forge has its own generator command**: `cargo xtask` for Forgejo and `cargo xtask-gea` for Gitea (aliases in `.cargo/config.toml`). They are the same source built twice.
- **With bare Cargo, name the package**: `cargo test -p fjo`, `cargo test -p gea`. A change to shared source is not done until both pass.
- **They are released separately**, each by its own release-please configuration (`vX.Y.Z` for fjo, `gea-vX.Y.Z` for gea). A commit that touches only one forge's own directories (its spec, its generated crates, its package manifests, its `crates/xtask/src/<forge>/` and `crates/itest/src/<forge>/`, `gea/`) releases only that tool. A commit that touches anything else — shared source, a dependency, a root-level file — releases both. The comment at the top of [`release-please.yaml`](.github/workflows/release-please.yaml) has the exact rule.

The rest of this file is written about fjo. It holds for gea with the names swapped: `cargo xtask` is `cargo xtask-gea`, `spec/forgejo/` is `spec/gitea/`, and a per-forge `mise run` task takes `FORGE=gitea`. [gea/CONTRIBUTING.md](gea/CONTRIBUTING.md) lists the Gitea side of each.

## The boundary that matters: generated versus hand-written

About 60,000 of this repository's lines are generated, and they are committed. That is only tolerable because the boundary between generated and hand-written code is mechanical rather than conventional. Three guarantees hold it up, and a new contributor's first mistake is almost always one of them.

### 1. Generated code lives under a directory named `generated/`, and nothing else does

```
crates/forgejo-model/src/generated/     250 files,  ~8.1k lines   the 248 model types
crates/forgejo-client/src/generated/    202 files, ~54k lines     512 client methods,
                                                                  meta tables, field tables
```

There are exactly two such directories per forge (`crates/gitea-model` and `crates/gitea-client` are Gitea's). If a path does not contain `/generated/`, it is hand-written and yours to edit. If it does, it is not.

### 2. `cargo xtask codegen` deletes and rewrites the whole tree

Not "updates". The emitters render every file into a staging directory, format it there, and then reconcile: anything on disk under a generated root that the run did not produce is stale and is removed. A file left behind by an operation the spec no longer has cannot linger, and neither can your edit.

Every generated file opens with the same header:

```rust
// @generated by `cargo xtask codegen` from spec/forgejo/forgejo-v17.0.2.json
// (sha256:2f5cc4f0ca1e3a7e). DO NOT EDIT — your changes will be deleted on the next run.
//
// To change this file, change the generator (the `emit` module of crates/xtask) or
// the spec in spec/forgejo/, then run `cargo xtask codegen`. See CONTRIBUTING.md.
```

It records the *spec's* sha256 and never a timestamp, hostname or path, so a no-op regeneration produces a no-op diff.

### 3. CI regenerates and diffs, so a hand-edit fails the build

```bash
cargo xtask codegen --check    # renders into $TMPDIR, formats, diffs against the tree
```

It never touches the working tree — a failing check must not dirty the checkout it is reporting on. This runs in CI on every push and pull request. A hand-edit under `generated/` fails there, which is precisely what makes 60k lines of committed generated code trustworthy.

`.gitattributes` marks the trees `linguist-generated=true -diff`, so they collapse in review. Use `git diff --text` when you do want to read them.

### Behaviour *about* a generated type goes in a sibling module, via a trait

Never add an inherent `impl` to a generated struct — the next `codegen` run deletes it.

```rust
// crates/cli/src/cmd/pr/view.rs  — hand-written, not under generated/
impl Render for forge_model::PullRequest {
    // ...
}
```

If the *generator* is what needs to change, change the generator: `crates/xtask/src/ir/` for a lowering decision, `crates/xtask/src/emit/` for how it is rendered, `crates/xtask/src/forgejo/overrides.toml` (or `gitea/overrides.toml`) for a per-operation or per-field exception. A generator change applies to both forges, so run `codegen-check` for both. All decisions happen in lowering; emitters are dumb, may not resolve a `$ref`, may not do string casing, and may not read `overrides.toml`.

## Formatting: `cargo fmt --all` is correct, and here is the trap it used to be

**Run `cargo fmt --all`.** CI runs `cargo fmt --all --check` *and* `cargo xtask codegen --check`, and both pass today. That was not free, and the reason is worth knowing before you change anything about formatting.

`cargo xtask codegen` renders with `prettyplease` and then runs `rustfmt` over the result itself, with this repository's own config:

```
rustfmt --edition 2024 --config-path rustfmt.toml <every generated file>
```

Both steps are load-bearing:

- **`prettyplease` makes emission correct.** It always breaks a long line. `rustfmt` silently gives up on a line over `max_width` and leaves it alone, which in generated code means the occasional 400-column line — defeating the point of committing the output.
- **`rustfmt` makes it canonical.** `prettyplease` has no configuration, and `rustfmt.toml` sets `use_small_heuristics = "Max"`, which collapses the wide `FieldSpec { … }` initializers onto single lines. Without the second pass the generated tree is formatted differently from every hand-written file, so `cargo fmt --all` reformats ~400 generated files and `cargo xtask codegen --check` then fails. The two gates could not both be green.

**You cannot fix that by keeping `cargo fmt` away from the generated files.** rustfmt follows `mod` declarations, so formatting `lib.rs` formats its entire module tree regardless of which paths you name on the command line. (`rustfmt.toml`'s `ignore` key and `--skip-children` would both work and are both nightly-only.) Not naming the files does not exclude them — that is the trap, and it is why the generator finishes the job itself instead.

Two consequences:

- **Generated output depends on the rustfmt version**, which is why `rust-toolchain.toml` pins the toolchain. If `codegen --check` fails on a clean checkout, confirm you are on the pinned toolchain before looking anywhere else.
- **Changing `rustfmt.toml` or the pinned toolchain requires re-running `cargo xtask codegen`** in the same commit. Otherwise the next contributor's `cargo fmt --all` reformats 400 generated files and the two gates disagree again.

## Where things live

| Directory | Forgejo package | Gitea package | Published | Contents |
| --- | --- | --- | --- | --- |
| `crates/forge-core` | `forgejo-core` | `gitea-core` | yes | Hand-written runtime: HTTP, auth, pagination, errors, config, git context, identity |
| `crates/<forge>-model` | `forgejo-model` | `gitea-model` | yes | Generated types, plus the `open_enum!` macro and lenient deserializers |
| `crates/<forge>-client` | `forgejo-client` | `gitea-client` | yes | Generated client, metadata tables and `--json` field tables |
| `crates/forge-raw` | `fjo-raw` | `gea-raw` | no | Layer 2: builds clap commands at runtime from those tables |
| `crates/cli` | `fjo` | `gea` | no | The binary: `fjo api`, the porcelain, the output system |
| `crates/xtask` | `xtask` | `xtask-gea` | no | The generator. Never a dependency of the binary |
| `crates/itest` | `fjo-itest` | `gea-itest` | no | Integration tests against a real forge |

`forgejo-core` deliberately does **not** depend on `forgejo-model`, so the two largest units compile in parallel. Do not add that dependency; if `forgejo-core` needs to read a response body, hand-write the small struct it needs.

Three crates per forge are published, so their public API is under semver from day one: `#[non_exhaustive]` on every public enum, doc comments that survive `RUSTDOCFLAGS=-D warnings`, and no new public type without thinking about the next spec bump.

## Adding a porcelain command

Read [docs/porcelain-conventions.md](docs/porcelain-conventions.md) first — it is binding, not advisory. The short version:

- Layer 2 already reaches every endpoint, so a layer-3 command must earn its place by inferring context, orchestrating several calls, prompting, or rendering better than JSON. A command that is a renamed `fjo raw` call is not worth its maintenance.
- Verbs are `gh`'s: `list`, `view`, `create`, `edit`, `close`, `delete` — not `get`/`update`/`remove`.
- Never redeclare a global flag (`-R/--repo`, `--host`, `--login`, `--json`, `--jq`, `--template`, `--color`, `--sudo`, `--otp`, `--debug`, `--paginate`, `--limit`, `--force`, `--output`). **clap answers a duplicate long name with a panic, not an error**, so the command would crash on an ordinary command line rather than printing usage. Rename yours instead — `--as-template`, `--from-template`, `--bytes` all exist for this reason, and [docs/gh-differences.md](docs/gh-differences.md) records why. Do not reach for clap's `global` suppression: it is tree-wide, so one command suppressing `--limit` deletes it everywhere else.
- `crates/cli/tests/porcelain_cli.rs` walks the whole tree through clap's own `debug_assert` consistency checks. It is what catches the panics above. Keep it passing.
- Route output through `crate::output` and pass the generated field table, so `--json`, bare `--json`, `--jq` and `--template` all work without per-command effort.
- Report failures as `forge_core::Error`. If the taxonomy cannot express the failure, **add a variant** — a test asserts every variant renders a "what to do" section.

## Changing the API surface

```bash
cargo xtask update-spec --version v17.0.1   # fetch, de-template, canonicalize, write lock.toml
cargo xtask spec-stats                       # assert the new spec parses to a sane shape
cargo xtask codegen                          # regenerate
git diff --stat crates/                      # this diff is the API changelog
```

Command names are a contract, recorded in `spec/forgejo/name-lock.toml`. If a spec bump would rename a command, codegen **fails** rather than silently changing something users have scripted against:

```bash
cargo xtask codegen --accept-renames     # rewrites the lock, prints a changelog-ready diff
cargo xtask codegen --accept-removals    # for an endpoint that disappeared (breaking)
```

### Seeing what moved upstream before you bump

```bash
mise run spec-diff -- --tag v17.0.1      # a release: what would `update-spec` change?
mise run spec-diff -- --branch forgejo   # the development branch: what is coming?
```

`spec-diff` canonicalizes the upstream document exactly as `update-spec` does and prints a Markdown report — operations added, removed and changed, parameter changes, **response status and schema changes**, shared-response changes with the operations that use them, and definition property changes — instead of an 850 KB JSON diff. It exits 3 when the two differ, which is what the automation below branches on.

The left-hand side defaults to the vendored spec and moves with `--baseline-tag`, `--baseline-branch` or `--baseline-file`. That is how you ask the question the vendored comparison cannot answer — *has upstream released this yet?*

```bash
mise run spec-diff -- --baseline-tag v17.0.1 --branch forgejo   # what main has and no release does
```

Both sides are canonicalized against the *vendored* version, so `info.version` never shows up as a difference no matter which two refs you compare.

### The automation

[`spec-drift.yaml`](.github/workflows/spec-drift.yaml) runs daily and splits upstream's changes by whether they are **released**, because that is what decides whether there is anything to do:

- **unreleased** — it diffs the latest release tag against the `forgejo` branch, so the report holds only what no release has. That goes into one tracking issue labelled `spec-drift`, rewritten on every run and closed when the branch stops being ahead of upstream's own latest release. Nothing is bumped, because there is no tag to vendor: it is an early warning that a response shape is moving.
- **released** — it diffs the vendored spec against the latest release tag. On any difference, or on a newer tag with an identical spec, the workflow runs the three commands above (`update-spec --no-verify`, `spec-stats`, `codegen`) and opens a pull request on `spec/bump-<tag>`, labelled `spec-bump`. If codegen refuses because a command was renamed or removed, it retries with the accept flags and labels the PR `breaking`; the rename report is in the PR body.

The issue names both refs in its title and leads with a table saying which side each change came from, so "upstream is only thinking about this" never reads as "you are behind".

A newer tag whose spec is identical to the vendored one is still a bump — `lock.toml`, the canonical file name and the itest image all carry the version — so that PR is labelled `spec-version-only` and says plainly that no operation, definition or field moved. Without that it looks alarming: the two specs differ by one line (`info.version`), but every generated file's `@generated` header names the spec it came from, so a few hundred files change by two header lines each. A PR that does change the API is labelled `spec-api-change`.

`crates/xtask/src/forgejo/stats.rs` is where the automation stops. Its expected counts are the loader's independent self-test — *if the numbers disagree, the loader is wrong, not the expectations* — so CI must never write them from the loader's own output. On a real API change the PR body carries the new `spec-stats` table and a checklist item to transcribe it. The one exception is the version-only bump: the API did not change, so every count still holds and only `EXPECTED_VERSION` is stale. CI moves that single constant and then runs `cargo xtask spec-stats` **with** verification; the job fails if it does not agree, which is what keeps the oracle honest.

A `SPEC_BOT_TOKEN` repository secret (a fine-grained PAT with contents and pull-requests write) makes CI run on the bot's PR; without it, GitHub's rule that `GITHUB_TOKEN` cannot trigger workflows means the PR needs a close/reopen or a push first.

## mise is the source of truth for tools and tasks

Every tool version and every gate lives in `.mise/config.toml`. [mise](https://mise.jdx.dev) installs the pinned Rust toolchain, `cargo-deny` and `hyperfine` from it, and every task is run as `mise run <task>`:

```bash
mise tasks                # list them
mise run test
mise run clippy
mise run ratchets         # every ratchet gate in one go
mise run ci               # the full local gate, in CI's order
```

**CI invokes the same tasks.** `.github/workflows/ci.yaml` contains `run: mise run fmt-check`, `run: mise run clippy`, `run: mise run budget-check` and so on — it never restates a command. That is deliberate: the previous shape, where the workflow spelled out `cargo` invocations that also appeared in the docs, is the shape in which a local gate and a CI gate silently come to mean different things. Change a gate in `.mise/config.toml` and CI follows on the same commit; there is nowhere else for it to drift to.

`rust-toolchain.toml` pins the same toolchain for anyone running bare `cargo` without mise. Bump the two together — a mismatch is silent, because rustup honours the toolchain file and mise honours its own.

## Ratchets, and the contract that makes them work

Six of the gates are **ratchets**: `panic-check`, `exit-check`, `support-check`, `zero-check`, `complexity-check` and `budget-check`. Each keeps one budget per tool. Read [docs/ratchets.md](docs/ratchets.md) before you touch one — it is the part people get wrong.

Each is a **count budget with an aspirational threshold**, not a threshold sized to the worst offender. Set `cognitive-complexity-threshold` at whatever the worst function scores and the gate is green *and now permits every new function up to that score*: a number meant to describe the debt has become a licence to write more of it. Freezing the *count* instead keeps the threshold where it belongs, so a new offender fails on the commit that introduces it while the legacy ones are still being paid down.

Two rules follow, and both halves are load-bearing:

1. **Over budget fails, and the message says how to fix the code — never how to raise the budget.** A gate whose failure message explains how to silence it is a gate that will be silenced. The `error:` blocks in `.mise/config.toml` name the construct to use instead: *return an `ErrorKind`*, *move the shared plumbing up a level*, *restore the lazy path*.
2. **Under budget prints a note telling you to ratchet the budget DOWN.** This is the half that stops a ratchet becoming a ceiling. Without it, a budget only describes the codebase on the day it was written — somebody removes four unwraps, nobody lowers the number, and four new unwraps can be added for free. The gate is still green, still running, and no longer gating anything.

So the loop is: fix something, run the check, **read the note, and lower the `BUDGET=` line in the same commit.** Do not skip that step because the gate is already green; green is what the note is warning you about.

## What CI runs

Every row is `mise run <task>`; the commands live in `.mise/config.toml` and nowhere else.

| Job | Task | What it is |
| --- | --- | --- |
| Format | `fmt-check` | `cargo fmt --all --check` |
| Lint | `clippy` | `cargo clippy --workspace --all-targets -- -D warnings` |
| Test | `test`, `test-doc` | `cargo nextest run --workspace`, then the doctests |
| Codegen drift | `codegen-check` | regenerate into `$TMPDIR` and diff, once per forge |
| Docs | `docs` | rustdoc for the published crates, `RUSTDOCFLAGS=-D warnings` |
| Licences and bans | `deny` | `cargo deny check` |
| Ratchets | `panic-check`, `exit-check`, `support-check`, `zero-check`, `complexity-check` | count budgets, one per tool |
| Budgets | `budget-check` | `fjo --version` under 25 ms, `fjo raw repo create-pull-request --help` under 40 ms, stripped release binary under `SIZE_BUDGET`; once per forge |
| Integration | `itest` | boots a throwaway Forgejo or Gitea in Docker, at the vendored spec's version |

The budget job exists because layer 2 holds 512 commands. They are built lazily from a `const` data table by a two-phase parse in `main`, and if that ever regresses to eager construction, `fjo --version` is where it shows up first. The size half of the same job measures the same decision from the other side: ~61k generated lines with zero type generics and no macros-with-logic, so nothing monomorphises per call site.

## Releases, and why your commit subject decides whether one happens

Releases are cut by release-please, which reads commit subjects. A commit that is not `type(scope): subject` is invisible to it — no changelog line, and if it is the only commit since the last release, no release at all. This fails silently, which is the whole trap: nothing errors, the release PR simply never appears.

Merging to `main` opens (or updates) a `release: x.y.z` pull request (`release: gea x.y.z` for gea) holding the version bump and the `CHANGELOG.md` entry. Merging *that* tags the commit and creates the GitHub Release; `release.yaml` then builds the five archives and attaches them.

Two details are worth knowing before they surprise you.

- **The version lives in `.release-please-manifest.json`, not in any `Cargo.toml`.** release-please runs as release-type `simple`. Its Rust strategy cannot be used here: it calls `CargoToml` on the workspace root, which throws on a manifest with no `[package]` section, and this root is virtual. So the crates stay at their own versions and `fjo --version` lags the tag. `release.yaml`'s verify job reads the JSON file for the same reason.
- **`release.yaml` is dispatched, not triggered.** GitHub refuses to start a workflow from an event raised by `GITHUB_TOKEN`, so the tag release-please pushes reaches nothing on its own. `release-please.yaml` therefore calls `createWorkflowDispatch` at the new tag. Changing `release.yaml`'s triggers without reading that comment will produce releases with no binaries.

While the version is below 1.0, `bump-patch-for-minor-pre-major` and `bump-minor-pre-major` shift everything down a level: `feat` bumps the patch, and a breaking change (`!` or a `BREAKING CHANGE:` footer) bumps the minor rather than the major.

## Known rough edges, so you do not lose an afternoon

- **Two renderers used to disagree with themselves, and the cause will recur.** `timeago` had a hand-rolled copy in `cmd/issue/shared.rs` beside the documented `output::template::funcs::timeago` helper, and its own doc comment predicted they would drift "in the first week". They did — `about 3 minutes ago` against `3 minutes ago`, `just now` against `less than a minute ago`, and no future case at all — so a column and `--template '{{timeago .updated_at}}'` printed different words for the same field of the same response. It survived because the only snapshots exercising `timeago` used hour offsets, the one bucket range where the two happened to agree. The column now delegates to `timeago_between`. **If a renderer is reachable as a documented template helper, that helper is the implementation** — matching its vocabulary by hand is what failed. The same argument is why `tablerender` shares the default renderer’s width algorithm instead of linking `comfy-table`.
- **`infer_scope` is still a live fallback, not dead code.** A 403's `needs:` line now prefers the scope the generator recorded: `Request::scope` carries it, generated call sites pass a literal, layer 2 assigns `OpMeta::scope`, and `error_from` feeds it to `ClassifyCtx::with_op_scope`. But `fjo api` takes a path the user typed and has no operation to look up, so it carries no scope and `infer_scope` answers instead. The two rules disagree on 37 of the 512 routes — every pull-request route, which the spec tags `repository` while the path reads as `issue` — so do not delete the fallback and do not assume the two agree.
- **The shared output plumbing lives at `crate::cmd::support`, and reaching elsewhere for it is a gate failure.** Six modules — `admin/support.rs`, `auth/common.rs`, `issue/shared.rs`, `pr/common.rs`, `repo/shared.rs`, `run/emit.rs` — once each reinvented some of `usage`/`note`/`confirm`/`limit`/`split_editor_text`, because `cmd/mod.rs` was frozen while six implementation waves ran in parallel and no wave could add a shared module without colliding. Eleven modules outside the admin group ended up importing `crate::cmd::admin::support`, so the shared emitter lived behind an admin-shaped name. That is consolidated and `mise run support-check` is at zero. **Do not add a seventh**, and when the next shared file is contended, add a module under `cmd/support/` rather than reaching into the nearest existing home — that is the exact mechanism the gate exists to refuse.
- **Verification is measured, not asserted.** `mise run coverage-check` prints how many of the 512 generated operations and 267 porcelain leaves have been driven against a real Forgejo, and `cargo xtask coverage-check --list` names any that have not. A green `cargo test` still is not evidence that the wire format is right — it never was, and that is what the live plane is for. If you add a command, add a live test for it in the same change; the ratchet will tell you if you forget.
- **A live test declares what it drove.** `cover!(porcelain: [..], hits: [..])` inside the test body, after `instance_or_skip!`, is what the ratchet counts — see [the design note](docs/superpowers/specs/2026-09-16-command-coverage-design.md) for why the count comes from a runtime journal rather than a source scan. Claim only what the test really exercised: an honest uncovered count is the product, and an id that names nothing fails the gate rather than quietly crediting zero.

## Conventions

- **Doc comments explain *why*, not what.** A comment that restates the line below it is noise; one that records the bug a line prevents is the most valuable thing in the file.
- **Tests name the bug they prevent.** `go_zero_time_is_none`, not `test_timestamp_2`.
- **`BTreeMap`, never `HashMap`, in `xtask`.** `clippy.toml` enforces it. A `HashMap` iteration inside a generator makes generated output move between runs for no reason.
- **Tests are hermetic by default.** `FakeTransport` and `FakeGit`; no network, no real keyring, no port binding in unit tests. The Docker suite is the only exception and is gated behind `cargo xtask itest`.
- **Never swallow a server message.** `tea`'s worst UX bug is printing `failed to merge PR, is it still open?` for every refusal while discarding the real reason.

## Running things

```bash
mise run build
mise run clippy
mise run fmt
mise run codegen-check        # the generated tree still matches the spec (FORGE=gitea for gea)
mise run ratchets             # every count budget, for both tools
mise run budget-check         # startup latency and binary size
mise run itest                # boot a throwaway Forgejo in Docker and test against it
mise run coverage-check       # itest, plus the ratchet over what it actually drove
mise run ci                   # all of the above, in CI's order
```

`cargo xtask spec-stats` sanity-checks the vendored spec and has no task of its own. Everything else is a one-line `cargo` invocation you can read in `.mise/config.toml` if you would rather run it directly.
