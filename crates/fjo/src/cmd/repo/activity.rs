//! `fjo repo activity` — a repository's feed, through the same renderer as `fjo activity`.

use clap::Args as ClapArgs;
use forgejo_core::Result;

use crate::args::RepoArg;
use crate::cmd::activity::feed::{self, FeedArgs, Scope};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show what happened in a repository, newest first: pushes, issues and pull
requests opened, closed and merged, comments, reviews, releases.

--date keeps one day, in the server's time zone. Piped output is TSV.

  fjo repo activity
  fjo repo activity acme/core --date 2026-10-11
  fjo repo activity -L 100 --json op_type,act_user,created")]
pub struct Args {
    /// `owner/name`, a bare name in your own account, or a URL. Defaults to this checkout's
    #[arg(value_name = "REPOSITORY")]
    pub repo: Option<RepoArg>,

    #[command(flatten)]
    pub window: FeedArgs,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let slug = super::target(rt, globals, &api, args.repo.as_ref()).await?;
    let scope = Scope::Repo(slug);
    let fetched = feed::fetch(&api, globals, &scope, &args.window).await?;
    feed::show(emit, &fetched, &scope)
}
