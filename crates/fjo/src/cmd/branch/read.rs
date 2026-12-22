//! `fjo branch list` and `view`.

use clap::Args as ClapArgs;
use forgejo_client::query::RepoListBranchesQuery;
use forgejo_core::error::{Resource, Result};
use forgejo_core::http::encode;
use forgejo_core::types::CommitSha;
use forgejo_core::types::sha::abbreviate;
use forgejo_model::Branch;

use crate::args::RefName;
use crate::cmd::support::render::{Blank, YesNo, ago, dash, yes_no};
use crate::cmd::support::{self, Emit, Window, not_found, resolve};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the repository's branches, marking the default and the protected ones.

  fjo branch list
  fjo branch list -S release
  fjo branch list --json name,protected --jq '.[] | select(.protected) | .name'")]
pub struct ListArgs {
    /// Only branches whose name contains this text, in any case
    #[arg(short = 'S', long, value_name = "TEXT")]
    pub search: Option<String>,

    /// Open the repository's branches page in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a branch: its tip, its protection, and whether you may push to it or merge into it.

Without BRANCH, shows the branch you are on, or the default branch outside a checkout.

  fjo branch view
  fjo branch view main --json name,protected,user_can_push
  fjo branch view release/1.2 -w")]
pub struct ViewArgs {
    /// The branch. Defaults to the branch you are on
    #[arg(value_name = "BRANCH")]
    pub branch: Option<RefName>,

    /// Open the branch in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub async fn list(rt: &Runtime, globals: &GlobalOpts, a: &ListArgs, emit: &mut Emit) -> Result<()> {
    let slug = &rt.repo(globals)?.slug;
    if a.web {
        support::left_behind("branches page", &[("--search", a.search.is_some())]);
        return support::Interact::of(rt)
            .open(&support::WebUrl::root(rt).repo(slug)?.segment("branches")?);
    }
    let api = support::api(rt);
    let ops = api.repo();
    let query = RepoListBranchesQuery::default();
    let window = Window::new(globals);
    let stream = ops.list_branches(&slug.owner, &slug.name, &query);
    let branches = match &a.search {
        // The route has no filter, so all of them are read.
        Some(text) => {
            let text = text.to_lowercase();
            let mut all = Window::ALL.drain(stream).await?;
            all.retain(|b: &Branch| b.name.to_lowercase().contains(&text));
            window.of_whole(all)
        }
        None => {
            support::fetch(globals, window, stream, |p| {
                ops.list_branches_page(&slug.owner, &slug.name, &query, p)
            })
            .await?
        }
    };
    // Only the human view marks the default branch, so only it pays for asking which that is.
    let default = if emit.machine() || branches.items.is_empty() {
        String::new()
    } else {
        resolve::default_branch(&api, slug).await?
    };
    emit.list(&branches.items, branches.counted("branches"), |table| {
        table.headers(["BRANCH", "COMMIT", "UPDATED", ""]);
        for b in &branches.items {
            let commit = b.commit.as_ref();
            table.row([
                b.name.as_str(),
                commit.map(|c| abbreviate(&c.id, CommitSha::SHORT)).unwrap_or_default(),
                &ago(commit.and_then(|c| c.timestamp.as_ref()), Blank::Empty),
                marks(b, &default),
            ]);
        }
    })
}

/// The last column of the list.
fn marks(b: &Branch, default: &str) -> &'static str {
    match (b.name == default, b.protected) {
        (true, true) => "default, protected",
        (true, false) => "default",
        (false, true) => "protected",
        (false, false) => "",
    }
}

pub async fn view(rt: &Runtime, globals: &GlobalOpts, a: &ViewArgs, emit: &mut Emit) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = &ctx.slug;
    let api = support::api(rt);
    let name = match &a.branch {
        Some(b) => b.to_string(),
        None => resolve::current_or_default_branch(rt.git(), &api, ctx).await?,
    };
    if a.web {
        return support::Interact::of(rt).open(
            // A branch's `/` stays a `/`, as Forgejo writes its own links.
            &support::WebUrl::root(rt)
                .repo(slug)?
                .segment("src")?
                .segment("branch")?
                .path(&encode::path_like(&name)?),
        );
    }
    let branch = api.repo().get_branch(&slug.owner, &slug.name, &name).await.map_err(|e| {
        if e.answered_not_found() { not_found(Resource::Branch, &name, slug) } else { e }
    })?;
    emit.detail(support::to_value(&branch)?, branch_rows(&branch))
}

/// A branch as a detail view: its tip, its protection, and what the caller may do on it.
pub(super) fn branch_rows(b: &Branch) -> Vec<(String, String)> {
    let commit = b.commit.as_ref();
    let message = commit.and_then(|c| c.message.lines().next()).unwrap_or_default();
    let author = commit.and_then(|c| c.author.as_ref()).map(|u| u.name.as_str());
    let protected = match (b.protected, b.effective_branch_protection_name.as_str()) {
        (false, _) => "no".to_owned(),
        // Forgejo names the rule to the repository's administrators alone.
        (true, "") => "yes".to_owned(),
        (true, rule) => format!("by the rule {rule}"),
    };
    [
        ("branch", b.name.clone()),
        ("commit", commit.map(|c| c.id.clone()).unwrap_or_default()),
        ("message", message.to_owned()),
        ("author", author.unwrap_or_default().to_owned()),
        ("updated", ago(commit.and_then(|c| c.timestamp.as_ref()), Blank::Dash)),
        ("protected", protected),
        ("required approvals", b.required_approvals.to_string()),
        ("status checks", required_checks(b.enable_status_check, &b.status_check_contexts)),
        ("you can push", yes_no(b.user_can_push, YesNo::YesNo).to_owned()),
        ("you can merge", yes_no(b.user_can_merge, YesNo::YesNo).to_owned()),
    ]
    .map(|(label, value)| (label.to_owned(), value))
    .into()
}

/// The status checks a rule requires, in words. Forgejo keeps the list of a rule whose checks are
/// switched off, and requires none of it.
pub(super) fn required_checks(enabled: bool, contexts: &[String]) -> String {
    if enabled { dash(&contexts.join(", ")) } else { "not required".to_owned() }
}
