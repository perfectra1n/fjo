# Contributing to gea

gea lives in the [fjo repository](https://github.com/perfectra1n/fjo) and is built from the same source as `fjo`: one Cargo workspace, one copy of the hand-written code, compiled once for Forgejo and once for Gitea. **[The repository's CONTRIBUTING.md](../CONTRIBUTING.md) is the guide for both tools.** It covers the layout, the generated/hand-written boundary, formatting, adding a command, spec bumps, the gates and releases. It is written with fjo's names; this page gives gea's.

This directory (`gea/`) holds what is gea's alone and is not code: this file, the README, the changelog, the installers, the Dockerfile and the user docs.

## The Gitea side of each name

| | fjo (Forgejo) | gea (Gitea) |
| --- | --- | --- |
| Binary and package | `fjo`, `crates/cli/forgejo/Cargo.toml` | `gea`, `crates/cli/gitea/Cargo.toml` |
| Cargo feature in shared source | `forgejo` | `gitea` |
| Generator | `cargo xtask` | `cargo xtask-gea` |
| Per-forge `mise run` tasks | default, or `FORGE=forgejo` | `FORGE=gitea` |
| Vendored spec and name lock | `spec/forgejo/` | `spec/gitea/` |
| Generated crates | `crates/forgejo-model`, `crates/forgejo-client` | `crates/gitea-model`, `crates/gitea-client` |
| Generator overrides | `crates/xtask/src/forgejo/overrides.toml` | `crates/xtask/src/gitea/overrides.toml` |
| Verified spec counts (`EXPECTED_VERSION`) | `crates/xtask/src/forgejo/stats.rs` | `crates/xtask/src/gitea/stats.rs` |
| Image the live tests boot (`FORGE_IMAGE`) | `crates/itest/src/forgejo/image.rs` | `crates/itest/src/gitea/image.rs` |
| Runtime and layer-2 packages | `forgejo-core`, `fjo-raw` | `gitea-core`, `gea-raw` |
| Live-test package | `fjo-itest`, `crates/itest/forgejo/Cargo.toml` | `gea-itest`, `crates/itest/gitea/Cargo.toml` |
| Environment variables | `FJO_*` | `GEA_*` |
| Upstream development branch for `spec-diff` | `forgejo` | `main` |
| Spec automation | `spec-drift.yaml` | `spec-drift-gea.yaml` |
| Release configuration and tags | `release-please-config.json`, `vX.Y.Z` | `release-please-config-gea.json`, `gea-vX.Y.Z` |
| Changelog | `CHANGELOG.md` | `gea/CHANGELOG.md` |

## Working on gea

Run everything from the repository root. There is no workspace in `gea/`.

```bash
cargo test -p gea                       # gea's unit, snapshot and CLI tests
mise run test                           # the hermetic suite for both tools
FORGE=gitea mise run codegen-check      # the generated Gitea crates still match spec/gitea/
FORGE=gitea mise run budget-check       # gea's startup latency and binary size
FORGE=gitea mise run itest              # boot a throwaway Gitea in Docker and test against it
FORGE=gitea mise run coverage-check     # itest, plus the ratchet over what it drove
mise run ci                             # every gate, for both tools
```

Bumping the Gitea spec:

```bash
cargo xtask-gea update-spec --version vX.Y.Z
cargo xtask-gea spec-stats
cargo xtask-gea codegen
```

## Changing code

Nearly every source file is compiled into both tools, so a change to gea is usually a change to fjo as well. Before you send one:

- **Behaviour that is Gitea's alone goes under `#[cfg(feature = "gitea")]`**, on the smallest unit that differs. A Gitea-only command is a cfg-gated module; see "Adding something for one forge only" in the repository guide.
- **Text a user reads names the tool through `forge_core::identity`** (`tool!()`, `forge!()`, `TOOL`, `FORGE`), never a literal `gea` or `Gitea`.
- **Run both tools' tests.** `mise run test` does. A snapshot that changes for fjo because of a gea change is a behaviour change for fjo: find out why before accepting it.
- **Releases follow the files touched.** A commit that touches shared source releases both tools; one that touches only Gitea's own directories (`gea/`, `spec/gitea`, `crates/gitea-*`, the `gitea/` package directories) releases only gea.

## Gitea's own gates

- **Live coverage.** `FORGE=gitea mise run coverage-check` carries gea's own budgets in `.mise/config.toml`, and `spec/gitea/live-coverage.toml` lists the operations no throwaway container can reach.
- **Ratchets.** Every count budget is kept per tool; gea's lines are the ones marked `[gitea]`. [docs/ratchets.md](../docs/ratchets.md) explains how shared files are counted.

## User documentation

The pages under [`gea/docs/`](docs/) describe gea's behaviour with gea's commands: [layers](docs/layers.md), [OAuth login](docs/oauth.md), [output and exit codes](docs/output.md), [differences from gh](docs/gh-differences.md) and [command conventions](docs/porcelain-conventions.md). When a change alters what both tools do, update the page under `docs/` and the one under `gea/docs/`.
