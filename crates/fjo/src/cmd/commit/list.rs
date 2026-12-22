//! `fjo commit list`.

use clap::Args as ClapArgs;
use forgejo_client::query::RepoGetAllCommitsQuery;
use forgejo_core::error::{NotFound, Result};
use forgejo_core::http::encode;

use super::target::{self, At};
use crate::args::RevArg;
use crate::cmd::support::resolve::{self, SameName};
use crate::cmd::support::{self, Emit, Fetched, Window};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List commits, newest first.

REF is a branch, a tag or a commit SHA. Without one, lists from the branch you are on, or the
default branch outside a checkout.

  fjo commit list
  fjo commit list v1.2.0 -L 5
  fjo commit list main --path src/lib.rs
  fjo commit list feature --not main
  fjo commit list --json sha,commit --jq '.[].sha'")]
pub struct Args {
    /// Branch, tag or commit to list from. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,

    /// Only commits that changed this file or directory
    #[arg(long, value_name = "PATH", value_parser = crate::args::repo_path)]
    pub path: Option<String>,

    /// Leave out the commits this ref also has
    #[arg(long, value_name = "REF")]
    pub not: Option<RevArg>,

    /// Open the commit history in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, a: &Args, emit: &mut Emit) -> Result<()> {
    // The path is one from the repository's root: git reads a leading `/` as outside it.
    let path = a.path.as_deref().map(|p| p.trim_matches('/')).filter(|p| !p.is_empty());
    // Refused here for `.` and `..`, which name nothing in a repository.
    let page_path = path.map(encode::path_like).transpose()?;
    let api = support::api(rt);
    let ctx = rt.repo(globals)?;
    let slug = &ctx.slug;
    let at = target::at(rt, &api, ctx, a.rev.as_ref()).await?;
    if a.web {
        support::left_behind("history page", &[("--not", a.not.is_some())]);
        // By kind: at `/commits/<name>` alone, Forgejo shows the default branch's history for a
        // name it does not know.
        let (kind, name) = match at {
            At::Commit(sha) => ("commit", sha.into()),
            At::Branch(branch, _) => ("branch", branch),
            At::Default => ("branch", resolve::default_branch(&api, slug).await?),
        };
        let mut url = support::WebUrl::root(rt)
            .repo(slug)?
            .segment("commits")?
            .segment(kind)?
            .path(&encode::path_like(&name)?);
        if let Some(path) = page_path {
            url = url.path(&path);
        }
        return support::Interact::of(rt).open(&url);
    }
    // Looked up like REF: Forgejo answers for one it lacks with a 500, or with `--path` a 404 that
    // reads as the path's.
    let not = match &a.not {
        Some(not) => Some(resolve::commit_of(rt.git(), &api, ctx, not, SameName::Say).await?),
        None => None,
    };
    // By id, not by name: of a branch and a tag of one name, git takes the tag.
    let from = match at {
        At::Commit(sha) | At::Branch(_, sha) => Some(sha),
        At::Default => None,
    };
    // Whether the server has said that it knows the repository.
    let reached = from.is_some() || not.is_some();
    // Stats, files and signatures cost the server work for every commit listed, so they are asked
    // for only when they will be printed. The signature is in `commit`.
    let query = RepoGetAllCommitsQuery {
        sha: from.map(Into::into),
        path: path.map(str::to_owned),
        not: not.map(Into::into),
        stat: Some(emit.selects("stats")),
        files: Some(emit.selects("files")),
        verification: Some(emit.selects("commit")),
        ..Default::default()
    };
    let ops = api.repo();
    let window = Window::new(globals);
    let fetched = support::fetch(
        globals,
        window,
        ops.get_all_commits(&slug.owner, &slug.name, &query),
        |p| ops.get_all_commits_page(&slug.owner, &slug.name, &query, p),
    )
    .await;
    let commits = match fetched {
        Ok(commits) => commits,
        // Forgejo's answer for a path no commit changed. Until something else has been found in
        // the repository, it may be the repository that is missing.
        Err(e)
            if path.is_some()
                && (e.not_found() == Some(NotFound::Object)
                    || (reached && e.answered_not_found())) =>
        {
            Fetched { items: Vec::new(), total: None, window }
        }
        Err(e) => return Err(e),
    };
    let mut shown = commits.counted("commits");
    if let Some(path) = path
        && !window.skips()
    {
        shown = shown.when_empty(format!("no commit changed {path}"));
    }
    emit.list(&commits.items, shown, |table| super::table(table, &commits.items))
}
