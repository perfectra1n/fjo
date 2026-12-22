//! `fjo pr diff` — the diff, with escape sequences defanged: see [`crate::cmd::diff_view`].
//!
//! Note that `--color` is the **global** flag: it already means "when to colourise", it is
//! propagated into every command, and declaring a second `--color` here would be a duplicate long
//! name, which clap answers with a panic. So `fjo pr diff --color never` works, and there is no
//! per-command flag to keep in step with it.

use std::io::Write as _;

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::http::{Request, encode};

use futures::StreamExt;

use super::common;
use crate::args::PrSelector;
use crate::cmd::diff_view::{self, Look};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a pull request diff.

On a terminal, and in colour, escape sequences are displayed as caret notation.
--allow-escape-sequences disables this protection; use it only for trusted content.
A pipe or an --output file gets the exact bytes of the diff.
Color is controlled by the global --color option.

  fjo pr diff
  fjo pr diff 42 --name-only
  fjo pr diff --patch > change.patch
  fjo pr diff --color always | less -R")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    /// List the changed file names instead of the diff
    #[arg(long, conflicts_with = "patch")]
    pub name_only: bool,

    /// Produce a `git am`-applicable patch rather than a diff
    #[arg(long)]
    pub patch: bool,

    /// Include binary file changes, so the diff applies with `git apply`
    #[arg(long)]
    pub binary: bool,

    /// Print escape sequences in the diff verbatim. See this command's help for why you would not
    #[arg(long)]
    pub allow_escape_sequences: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    if args.allow_escape_sequences {
        crate::session::allow_escapes();
    }
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let look = Look::new(emit.term(), args.allow_escape_sequences);
    if args.name_only {
        let query = forgejo_client::query::RepoGetPullRequestFilesQuery::default();
        let mut stream = api.repo().get_pull_request_files(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            &query,
        );
        let mut out = emit.whole()?;
        while let Some(item) = stream.next().await {
            // Sanitised as well: a *filename* can carry an escape sequence just as a hunk can,
            // and this is the path that would otherwise print it raw.
            let file = item?;
            writeln!(out, "{}", look.text(&file.filename))?;
            out.flush()?;
        }
        return Ok(out.finish()?);
    }

    let mut query = forgejo_client::query::RepoDownloadPullDiffOrPatchQuery::default();
    if args.binary {
        query = query.with_binary(true);
    }
    let path = format!(
        "/repos/{}/{}/pulls/{}.{}",
        encode::seg(&found.slug.owner)?,
        encode::seg(&found.slug.name)?,
        found.index(),
        diff_view::kind(args.patch),
    );
    diff_view::show(rt, emit, query.apply(Request::get(path)), look).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--name-only` and `--patch` are two different outputs; accepting both would silently pick one.
    #[test]
    fn name_only_and_patch_are_mutually_exclusive() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        assert!(
            <Harness as clap::Parser>::try_parse_from(["fjo", "--name-only", "--patch"]).is_err()
        );
    }
}
