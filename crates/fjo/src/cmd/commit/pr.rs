//! `fjo commit pr`.

use clap::Args as ClapArgs;
use forgejo_core::error::{Resource, Result};
use forgejo_core::types::AbbrevSha;

use crate::cmd::pr::common;
use crate::cmd::support::{self, Emit, resolve};
use crate::global::GlobalOpts;
use crate::output::escape;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show the pull request that was merged as a commit, as `fjo pr view` shows it.

Forgejo records one commit for each merged pull request: the merge commit, the squashed commit,
or the last of the rebased ones. The other commits a pull request brought in find nothing.

  fjo commit pr f36d1a7
  fjo commit pr f36d1a7 --json number,title")]
pub struct Args {
    /// The commit: a full or abbreviated SHA
    #[arg(value_parser = crate::args::refusing::<AbbrevSha>, value_name = "SHA")]
    pub sha: AbbrevSha,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, a: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let ctx = rt.repo(globals)?;
    let slug = &ctx.slug;
    let local = crate::cmd::repo::is_checkout_of(rt.git(), ctx).unwrap_or(false).then(|| rt.git());
    let sha = resolve::expand_sha(local, &api, slug, &a.sha).await?;
    let pr = match api.repo().get_commit_pull_request(&slug.owner, &slug.name, sha.as_str()).await {
        Ok(pr) => pr,
        Err(e) if e.answered_not_found() => {
            let view = ctx.command_with("commit view", &[sha.as_str()]);
            return Err(support::not_found(
                Resource::Other("pull request merged as commit"),
                sha.short(),
                slug,
            )
            .with_hint(format!(
                "Forgejo finds a pull request by the commit it was merged as, not by the others it \
                 brought in; `{view}` shows this commit"
            )));
        }
        Err(e) => return Err(e),
    };
    let shown = escape::shown(emit.term(), pr.clone())?;
    emit.one_text(&pr, |term| common::detail(&shown, term, true))
}
