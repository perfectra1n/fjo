//! `fjo tag create` and `fjo tag delete`.

use clap::Args as ClapArgs;
use forgejo_core::Error;
use forgejo_core::context::RepoContext;
use forgejo_core::error::{ErrorKind, NotFound, Resource, Result};
use forgejo_core::types::CommitSha;
use forgejo_core::types::sha::abbreviate;
use forgejo_model::CreateTagOption;

use super::read::print;
use crate::args::{RefName, RevArg, YesArg};
use crate::cmd::support::resolve::{self, SameName};
use crate::cmd::support::tags::{self, Named, TagNames};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, not_found, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a tag on the server: lightweight, or annotated with --message.

A --target that a branch and a tag have the name of is refused: heads/NAME is the branch,
tags/NAME the tag.

  fjo tag create v1.2.0
  fjo tag create v1.2.0 --target release/1.2 --message 'Release 1.2.0'
  fjo tag create nightly --target f36d1a7")]
pub struct CreateArgs {
    /// The new tag's name
    #[arg(value_name = "TAG")]
    pub tag: RefName,

    /// Branch, tag or commit to tag. Defaults to the default branch
    #[arg(long, value_name = "REF")]
    pub target: Option<RevArg>,

    /// Make an annotated tag with this message. There is no `-m`: it means milestone in fjo
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Delete tags on the server. Every tag is checked before any is deleted.

A tag that a release uses cannot be deleted on its own; delete the release with its tag:
  fjo release delete TAG --cleanup-tag

Forgejo ignores case when it looks for the tag to delete, so a tag is refused when another tag,
or the tag of a release or draft, differs from it only in case. The error names a git command
that deletes the one tag.

  fjo tag delete v1.2.0-rc1
  fjo tag delete v1.2.0-rc1 v1.2.0-rc2 --yes")]
pub struct DeleteArgs {
    /// The tags to delete
    #[arg(value_name = "TAG", required = true, num_args = 1..)]
    pub tags: Vec<RefName>,

    #[command(flatten)]
    pub yes: YesArg,
}

/// An empty `--message` would make a lightweight tag the user did not ask for.
pub fn check_message(a: &CreateArgs) -> Result<()> {
    match &a.message {
        Some(m) if m.trim().is_empty() => {
            Err(usage("an annotated tag needs a message; drop --message for a lightweight tag"))
        }
        Some(_) | None => Ok(()),
    }
}

pub async fn create(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &CreateArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = &ctx.slug;
    let api = support::api(rt);
    // Looked up first, so that a target nothing has is named as typed, and sent as the commit
    // found.
    let target = match &a.target {
        Some(target) => {
            Some(resolve::commit_of(rt.git(), &api, ctx, target, SameName::Refuse).await?)
        }
        None => None,
    };
    let option = CreateTagOption {
        tag_name: a.tag.to_string(),
        target: target.as_ref().map(ToString::to_string),
        message: a.message.clone(),
    };
    let tag = match api.repo().create_tag(&slug.owner, &slug.name, &option).await {
        Err(e) if matches!(e.kind(), ErrorKind::Conflict { .. }) => {
            let names = TagNames::readable(&api, slug).await.unwrap_or_else(|e| {
                rt.trace(&format!("could not list what has the tag: {e}"));
                TagNames::default()
            });
            return Err(taken(ctx, &names, a.tag.as_str(), e));
        }
        other => other.map_err(|e| protected_hint(ctx, e))?,
    };
    if let (Some(asked), Some(got)) = (&target, &tag.commit) {
        let look = ctx.command_with("tag view", &[tag.name.as_str()]);
        resolve::made_at("tag", &tag.name, asked, &got.sha, look)?;
    }
    let kind = if a.message.is_some() { "annotated tag" } else { "tag" };
    let at = tag.commit.as_ref().map(|c| format!(" at {}", abbreviate(&c.sha, CommitSha::SHORT)));
    emit.done(&format!("Created {kind} {} of {slug}{}", tag.name, at.unwrap_or_default()));
    print(&tag, emit)
}

pub async fn delete(
    rt: &Runtime,
    globals: &GlobalOpts,
    a: &DeleteArgs,
    emit: &mut Emit,
) -> Result<()> {
    let ctx = rt.repo(globals)?;
    let slug = &ctx.slug;
    let api = support::api(rt);
    let names = TagNames::readable(&api, slug).await?;
    let plan = Plan::resolve(
        &a.tags,
        async |t: &RefName| {
            let found = api.repo().get_tag(&slug.owner, &slug.name, t.as_str()).await;
            let found = found.map_err(|e| {
                if e.answered_not_found() { not_found(Resource::Tag, t, slug) } else { e }
            })?;
            names.refuse_twin(rt, slug, &found.name)?;
            Ok(found)
        },
        |t: &forgejo_model::Tag| t.name.clone(),
    )
    .await?;
    plan.confirm(a.yes, |t| format!("delete tag {} of {slug}", t.name))?;
    plan.run(async |t| {
        tags::delete(&api, rt, slug, &t.name).await.map_err(|e| {
            if matches!(e.kind(), ErrorKind::Conflict { .. }) {
                let hint = format!(
                    "a release has the tag {}: `{}` deletes both",
                    t.name,
                    ctx.command_with("release delete", &[&t.name]).flag("--cleanup-tag")
                );
                e.with_hint(hint)
            } else if e.not_found() == Some(NotFound::Object) {
                tags::unlisted(e, rt, slug, &t.name)
            } else {
                protected_hint(ctx, e)
            }
        })?;
        emit.done(&format!("Deleted tag {} of {slug}", t.name));
        Ok(())
    })
    .await
}

/// Say what has the name of the tag that could not be made, which Forgejo compares ignoring case
/// and among drafts too.
fn taken(ctx: &RepoContext, names: &TagNames, tag: &str, e: Error) -> Error {
    let view = |of: Named<'_>| {
        let words = if of.what == "git tag" { "tag view" } else { "release view" };
        ctx.command_with(words, &[of.tag])
    };
    if let Some(there) = names.exact(tag) {
        return e.with_hint(format!("`{}` shows the {} that is there", view(there), there.what));
    }
    match names.twin(tag) {
        Some(twin) => e.with_hint(format!(
            "the repository has a {} {}, and Forgejo ignores case when it looks for {tag}: `{}` \
             shows it",
            twin.what,
            twin.tag,
            view(twin)
        )),
        None => e,
    }
}

/// Say where the rules are when Forgejo refuses a tag for being protected, which it answers with
/// a 422.
fn protected_hint(ctx: &RepoContext, e: Error) -> Error {
    if e.ctx.status != Some(422) {
        return e;
    }
    let list = ctx.command("tag protection list");
    e.with_hint(format!("`{list}` shows who may create and delete protected tags"))
}
