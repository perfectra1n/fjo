//! `fjo commit view`.

use clap::Args as ClapArgs;
use forgejo_client::query::RepoGetSingleCommitQuery;
use forgejo_core::error::Result;
use forgejo_core::types::{CommitSha, sha};
use forgejo_model::{Commit, CommitUser, PayloadCommitVerification, User};

use super::target;
use crate::args::RevArg;
use crate::cmd::support::render::{Blank, date};
use crate::cmd::support::resolve::{self, SameName};
use crate::cmd::support::{self, Emit, not_found};
use crate::global::GlobalOpts;
use crate::output::{Table, Term, escape};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a commit: author, committer, date, parents, signature, stats, message and files.

REF is a branch, a tag or a commit SHA. Without one, shows the tip of the branch you are on
as the server has it, or of the default branch outside a checkout.

  fjo commit view
  fjo commit view f36d1a7
  fjo commit view v1.2.0 --json files --jq '.files[].filename'
  fjo commit view main -w")]
pub struct Args {
    /// Branch, tag or commit. Defaults to the branch you are on
    #[arg(value_name = "REF")]
    pub rev: Option<RevArg>,

    /// Open the commit in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, a: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let commit = match &a.rev {
        // The request that shows the commit also finds it.
        Some(rev) if !a.web && !rev.is_head() => {
            let slug = &rt.repo(globals)?.slug;
            let commit = whole(&api, slug, rev.as_str()).await.map_err(|e| {
                if e.answered_not_found() {
                    not_found(resolve::ref_kind(rev), rev, slug)
                } else {
                    e
                }
            })?;
            if let Ok(sha) = commit.sha.parse() {
                SameName::Say.settle(&api, slug, rev, &sha).await?;
            }
            commit
        }
        rev => {
            let found = target::resolve(rt, globals, &api, rev.as_ref()).await?;
            if a.web {
                return support::Interact::of(rt).open(&found.web_page(rt)?);
            }
            whole(&api, &found.slug, found.sha.as_str()).await?
        }
    };
    let shown = escape::shown(emit.term(), commit.clone())?;
    emit.one_text(&commit, |term| detail(&shown, term))
}

/// The commit `rev` names, with everything the server can say about it.
async fn whole(
    api: &forgejo_client::Api,
    slug: &forgejo_core::types::RepoSlug,
    rev: &str,
) -> Result<Commit> {
    let everything =
        RepoGetSingleCommitQuery { files: Some(true), stat: Some(true), verification: Some(true) };
    api.repo().get_single_commit(&slug.owner, &slug.name, rev, &everything).await
}

/// The human view: facts, the whole message, and the files the commit touched.
pub(super) fn detail(c: &Commit, term: &Term) -> String {
    let rc = c.commit.as_ref();
    let parents: Vec<&str> =
        c.parents.iter().map(|p| sha::abbreviate(&p.sha, CommitSha::SHORT)).collect();
    let mut facts = Table::new(term);
    facts.row(["commit", &c.sha]);
    facts.row(["author", &person(rc.and_then(|r| r.author.as_ref()), c.author.as_ref())]);
    facts.row(["committer", &person(rc.and_then(|r| r.committer.as_ref()), c.committer.as_ref())]);
    facts.row(["date", &date(c.created.as_ref(), Blank::Dash)]);
    facts.row(["parents", &parents.join(" ")]);
    facts.row(["signature", &signature(rc.and_then(|r| r.verification.as_ref()))]);
    if let Some(s) = &c.stats {
        facts.row(["stats", &format!("+{} -{}", s.additions, s.deletions)]);
    }
    let mut out = facts.render_to_string();
    let message = rc.map_or("", |r| r.message.as_str()).trim_end();
    if !message.is_empty() {
        out.push_str(&format!("\n{message}\n"));
    }
    if !c.files.is_empty() {
        let mut files = Table::new(term);
        files.headers(["STATUS", "FILE"]);
        for f in &c.files {
            files.row([&f.status, &f.filename]);
        }
        out.push('\n');
        out.push_str(&files.render_to_string());
    }
    out
}

/// `Name <email>`, with the account Forgejo knows by that address.
fn person(user: Option<&CommitUser>, account: Option<&User>) -> String {
    let name = user.map(|u| format!("{} <{}>", u.name, u.email)).unwrap_or_default();
    match account.map(|a| a.login.as_str()).filter(|l| !l.is_empty()) {
        Some(login) => format!("{name} (@{login})"),
        None => name,
    }
}

/// `verified, signed by …`, `unsigned`, or `not verified: <reason>`.
fn signature(v: Option<&PayloadCommitVerification>) -> String {
    match v {
        Some(v) if v.verified => match v.signer.as_ref().map(|s| s.name.as_str()) {
            Some(name) if !name.is_empty() => format!("verified, signed by {name}"),
            _ => "verified".to_owned(),
        },
        Some(v) if v.signature.is_empty() => "unsigned".to_owned(),
        Some(v) => format!("not verified: {}", v.reason),
        None => "unknown".to_owned(),
    }
}
