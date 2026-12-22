//! `fjo tag list`, `view`, and `protection list`.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_client::query::RepoListTagsQuery;
use forgejo_core::error::{Resource, Result};
use forgejo_core::http::encode;
use forgejo_core::types::sha::abbreviate;
use forgejo_core::types::{CommitSha, RepoSlug};
use forgejo_model::{Tag, TagProtection};

use crate::args::RefName;
use crate::cmd::support::render::dash;
use crate::cmd::support::{self, Emit, Window, not_found};
use crate::global::GlobalOpts;
use crate::output::{Table, Term, escape};
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
List the repository's tags, annotated ones first. The message of a tag that is not annotated is
that of its commit.

  fjo tag list
  fjo tag list -L 5 --json name --jq '.[].name'")]
pub struct ListArgs {
    /// Open the repository's tags page in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a tag: the commit it points at, and its message, which is the commit's when the tag is not
annotated.

  fjo tag view v1.2.0
  fjo tag view v1.2.0 --json commit --jq .commit.sha
  fjo tag view v1.2.0 -w")]
pub struct ViewArgs {
    /// The tag
    #[arg(value_name = "TAG")]
    pub tag: RefName,

    /// Open the tag in a browser
    #[arg(short = 'w', long)]
    pub web: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ProtectionArgs {
    #[command(subcommand)]
    pub command: ProtectionCmd,
}

#[derive(Debug, Subcommand)]
pub enum ProtectionCmd {
    /// List the repository's tag protection rules
    #[command(long_about = "\
List the repository's tag protection rules: the pattern, and who may create matching tags.

  fjo tag protection list
  fjo tag protection list --json name_pattern,whitelist_usernames")]
    List,
}

pub async fn list(rt: &Runtime, globals: &GlobalOpts, a: &ListArgs, emit: &mut Emit) -> Result<()> {
    let slug = &rt.repo(globals)?.slug;
    if a.web {
        return support::Interact::of(rt)
            .open(&support::WebUrl::root(rt).repo(slug)?.segment("tags")?);
    }
    let api = support::api(rt);
    let query = RepoListTagsQuery::default();
    let ops = api.repo();
    let window = Window::new(globals);
    let stream = ops.list_tags(&slug.owner, &slug.name, &query);
    let tags = support::fetch(globals, window, stream, |p| {
        ops.list_tags_page(&slug.owner, &slug.name, &query, p)
    })
    .await?;
    emit.list(&tags.items, tags.counted("tags"), |table| {
        table.headers(["TAG", "COMMIT", "MESSAGE"]);
        for t in &tags.items {
            table.row([t.name.as_str(), commit_of(t), first_line(&t.message)]);
        }
    })
}

pub async fn view(rt: &Runtime, globals: &GlobalOpts, a: &ViewArgs, emit: &mut Emit) -> Result<()> {
    let slug = &rt.repo(globals)?.slug;
    if a.web {
        return support::Interact::of(rt).open(
            &support::WebUrl::root(rt)
                .repo(slug)?
                .segment("releases")?
                .segment("tag")?
                .path(&encode::path_like(a.tag.as_str())?),
        );
    }
    let tag =
        support::api(rt).repo().get_tag(&slug.owner, &slug.name, a.tag.as_str()).await.map_err(
            |e| {
                if e.answered_not_found() { not_found(Resource::Tag, &a.tag, slug) } else { e }
            },
        )?;
    print(&tag, emit)
}

/// Print a tag: the name and the commit as facts, then its whole message as a block.
pub(super) fn print(t: &Tag, emit: &mut Emit) -> Result<()> {
    let shown = escape::shown(emit.term(), t.clone())?;
    emit.one_text(t, |term| tag_view(&shown, term))
}

fn tag_view(t: &Tag, term: &Term) -> String {
    let mut facts = Table::new(term);
    facts.row(["tag", &t.name]);
    facts.row(["commit", t.commit.as_ref().map(|c| c.sha.as_str()).unwrap_or_default()]);
    let mut out = facts.render_to_string();
    let message = t.message.trim_end();
    if !message.is_empty() {
        out.push_str(&format!("\n{message}\n"));
    }
    out
}

/// The short id of the commit a tag points at.
fn commit_of(t: &Tag) -> &str {
    t.commit.as_ref().map(|c| abbreviate(&c.sha, CommitSha::SHORT)).unwrap_or_default()
}

/// The first line of a tag's message.
fn first_line(message: &str) -> &str {
    message.lines().next().unwrap_or_default()
}

/// Every tag protection rule of the repository; the route returns them all at once.
pub(super) async fn rules(api: &Api, slug: &RepoSlug) -> Result<Vec<TagProtection>> {
    api.repo().list_tag_protection(&slug.owner, &slug.name).await
}

pub async fn protection_list(rt: &Runtime, globals: &GlobalOpts, emit: &mut Emit) -> Result<()> {
    let slug = &rt.repo(globals)?.slug;
    let all = rules(&support::api(rt), slug).await?;
    let all = Window::new(globals).of_whole(all);
    emit.list(&all.items, all.counted("tag protection rules"), |table| {
        table.headers(["PATTERN", "USERS", "TEAMS"]);
        for r in &all.items {
            table.row([
                r.name_pattern.clone(),
                dash(&r.whitelist_usernames.join(", ")),
                dash(&r.whitelist_teams.join(", ")),
            ]);
        }
    })
}

/// A tag protection rule as a detail view.
pub(super) fn rule_rows(r: &TagProtection) -> Vec<(String, String)> {
    [
        ("pattern", r.name_pattern.clone()),
        ("users", dash(&r.whitelist_usernames.join(", "))),
        ("teams", dash(&r.whitelist_teams.join(", "))),
    ]
    .map(|(label, value)| (label.to_owned(), value))
    .into()
}
