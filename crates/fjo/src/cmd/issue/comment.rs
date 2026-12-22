//! The comments of an issue or a pull request, which is an issue to Forgejo's comment routes.
//!
//! # A comment id is not an issue number
//!
//! `/issues/comments/{id}` takes a number that one repository's issues share, and a wrong one is a
//! real comment on another issue. A comment named by id is read first, and refused unless it is on
//! the issue or pull request the command names.

use forgejo_core::error::render::Command;
use forgejo_core::error::{ErrorKind, Resource, Result};
use forgejo_core::types::ids::{CommentId, IssueIndex};
use forgejo_model::Comment;

use super::meta::At;
use crate::cmd::support;

/// The issue or pull request whose comments, or files, a command is about.
#[derive(Clone, Copy)]
pub struct On<'a> {
    pub at: At<'a>,
    pub index: IssueIndex,
    /// The group of the commands printed for it: `issue` or `pr`.
    pub group: &'static str,
}

impl On<'_> {
    /// `fjo {group} {verb} {n}`.
    pub fn command(&self, verb: &str) -> Command {
        support::command(&format!("{} {verb}", self.group))
            .with_repo(self.at.slug)
            .operand(&self.index.to_string())
    }
}

/// Comment `id`, which must be on the issue.
pub async fn by_id(on: On<'_>, id: CommentId) -> Result<Comment> {
    let lists = || format!("`{}` lists them", on.command("view").flag("--comments"));
    let (owner, repo) = (&on.at.slug.owner, &on.at.slug.name);
    let comment = on.at.api.issue().get_comment(owner, repo, id.get()).await.map_err(|e| {
        // `GetIssueComment` answers 204 for what has an id among the comments and is none: a
        // review, a remark on a line of code, "closed this". It would for the deletion too.
        if matches!(e.kind(), ErrorKind::Decode { body_excerpt, .. } if body_excerpt.is_empty()) {
            return support::usage(format!(
                "{id} is a review, a part of one, or an event, and not a comment; {}",
                lists()
            ));
        }
        e.retarget_not_found(Resource::Comment, id, Some(on.at.slug)).with_hint(lists())
    })?;
    // One of the two is filled in, by the kind of what the comment is on.
    let url = [&comment.issue_url, &comment.pull_request_url].into_iter().find(|u| !u.is_empty());
    let there = url.and_then(|u| u.trim_end_matches('/').rsplit('/').next());
    if there != Some(on.index.to_string().as_str()) {
        return Err(support::usage(format!(
            "comment {id} is not on #{} but on {}; {}",
            on.index,
            there.map_or_else(|| "another issue".to_owned(), |n| format!("#{n}")),
            lists(),
        )));
    }
    Ok(comment)
}
