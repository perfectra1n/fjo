//! The names of a repository's tags, for the commands that have Forgejo find a tag by its name.
//!
//! Forgejo keeps a row for each tag and each release, and looks one up by the lower case of its
//! tag (`GetRelease` in `models/repo/release.go`), in no order. With tags `v1` and `V1`,
//! `DELETE /tags/V1` can find the row of `v1`, and deletes the git tag that row names.

use forgejo_client::Api;
use forgejo_core::dry_run::shell_word;
use forgejo_core::error::{Error, ErrorKind, NotFound, Result};
use forgejo_core::types::RepoSlug;
use futures::TryStreamExt;

use super::resolve::same_name_ci;
use crate::runtime::Runtime;

/// A release's tag, and whether the release is a draft.
pub struct Released {
    pub tag: String,
    pub draft: bool,
}

/// What a repository has under a tag's name.
#[derive(Default)]
pub struct TagNames {
    pub git: Vec<String>,
    pub releases: Vec<Released>,
}

/// One of [`TagNames`]: `git tag`, `release` or `draft`, and the tag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Named<'a> {
    pub what: &'static str,
    pub tag: &'a str,
}

/// The repository's git tags, all of them in one request.
pub async fn in_git(api: &Api, slug: &RepoSlug) -> Result<Vec<String>> {
    match api.repo().list_git_refs(&slug.owner, &slug.name, "tags").await {
        Ok(refs) => Ok(refs
            .iter()
            .filter_map(|r| r.r#ref.strip_prefix("refs/tags/").map(str::to_owned))
            .collect()),
        // Its answer when nothing matches.
        Err(e) if e.not_found() == Some(NotFound::Object) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

/// Every release there is, drafts among them for who may write releases.
pub async fn of_releases(api: &Api, slug: &RepoSlug) -> Result<Vec<Released>> {
    let query = forgejo_client::query::RepoListReleasesQuery::default();
    api.repo()
        .list_releases(&slug.owner, &slug.name, &query)
        .map_ok(|r| Released { tag: r.tag_name, draft: r.draft })
        .try_collect()
        .await
}

/// The tag of `tags` that Forgejo may take for `tag`: another one, but for its case.
pub fn twin<'a>(tags: impl IntoIterator<Item = &'a String>, tag: &str) -> Option<&'a str> {
    tags.into_iter().map(String::as_str).find(|t| *t != tag && same_name_ci(t, tag))
}

impl TagNames {
    pub async fn read(api: &Api, slug: &RepoSlug) -> Result<Self> {
        Ok(Self { git: in_git(api, slug).await?, releases: of_releases(api, slug).await? })
    }

    /// [`TagNames::read`] for who may not read releases, or where they are turned off: Forgejo
    /// refuses to delete the tag of a release, so not knowing of one deletes nothing else.
    pub async fn readable(api: &Api, slug: &RepoSlug) -> Result<Self> {
        let git = in_git(api, slug).await?;
        let releases = match of_releases(api, slug).await {
            Err(e) if matches!(e.ctx.status, Some(403 | 404)) => Vec::new(),
            other => other?,
        };
        Ok(Self { git, releases })
    }

    /// What Forgejo may take for `tag`: a git tag or a release whose tag differs only in case.
    pub fn twin(&self, tag: &str) -> Option<Named<'_>> {
        let git = twin(&self.git, tag).map(|tag| Named { what: "git tag", tag });
        git.or_else(|| {
            let of = twin(self.releases.iter().map(|r| &r.tag), tag)?;
            Some(Named { what: "release", tag: of })
        })
    }

    /// What has `tag` as it is spelled: the git tag, else a release that has none, a draft.
    pub fn exact(&self, tag: &str) -> Option<Named<'_>> {
        let git = self.git.iter().find(|t| *t == tag).map(|tag| Named { what: "git tag", tag });
        git.or_else(|| {
            let release = self.releases.iter().find(|r| r.tag == tag)?;
            let what = if release.draft { "draft" } else { "release" };
            Some(Named { what, tag: &release.tag })
        })
    }

    /// Refuse to have Forgejo delete the git tag `tag` when it could take another for it.
    pub fn refuse_twin(&self, rt: &Runtime, slug: &RepoSlug, tag: &str) -> Result<()> {
        let Some(Named { what, tag: twin }) = self.twin(tag) else {
            return Ok(());
        };
        let refusal = super::usage(format!(
            "the repository also has a {what} {twin}, and Forgejo ignores case when it looks for \
             the tag to delete: asked for {tag}, it could take {twin}"
        ));
        Err(refusal.with_hint(self.exactly(rt, slug, tag)))
    }

    /// How to delete `tag` and no other, and what that does to the others: git deletes the one
    /// tag, but Forgejo then goes by the lower case again, makes a draft of each release it finds
    /// and forgets each tag without one (`PushUpdateDeleteTagsContext`).
    fn exactly(&self, rt: &Runtime, slug: &RepoSlug, tag: &str) -> String {
        let release = |words: &str, tag: &str| super::command(words).operand(tag).with_repo(slug);
        let mut text = String::new();
        if self.releases.iter().any(|r| r.tag == tag) {
            text = format!(
                "`{}` deletes the release {tag} and leaves its tag. Then ",
                release("release delete", tag)
            );
        }
        text.push_str(&format!("{} deletes the tag {tag} alone", by_git(rt, slug, tag)));
        let others = || self.releases.iter().filter(|r| r.tag != tag && same_name_ci(&r.tag, tag));
        for other in others().filter(|r| !r.draft) {
            text.push_str(&format!(
                ". Forgejo makes a draft of the release {} when it is: `{}` publishes it again",
                other.tag,
                release("release edit", &other.tag).flag("--draft=false")
            ));
        }
        if let (None, Some(twin)) = (others().next(), twin(&self.git, tag)) {
            text.push_str(&format!(
                ". The tag {twin} stays in git, but Forgejo drops it from its own list of tags, \
                 so that it too can only be deleted with git"
            ));
        }
        text
    }
}

/// Delete the git tag `tag`, and ask for it again: Forgejo keeps a row for a deleted draft whose tag
/// git never had, which no route lists. Asked to delete `v1`, it can take the row of such a `V1`,
/// and answers 204 with the tag still there.
pub async fn delete(api: &Api, rt: &Runtime, slug: &RepoSlug, tag: &str) -> Result<()> {
    api.repo().delete_tag(&slug.owner, &slug.name, tag).await?;
    match api.repo().get_tag(&slug.owner, &slug.name, tag).await {
        Ok(_) => Err(Error::new(ErrorKind::StateConflict {
            resource: Some(format!("tag {tag}")),
            state: None,
            server_message: format!("Forgejo answered that it deleted {tag}, which is still there"),
        })
        .with_hint(format!("{} deletes it", by_git(rt, slug, tag)))),
        Err(e) if e.answered_not_found() => Ok(()),
        Err(e) => {
            super::warn(&format!("could not check that the tag {tag} is gone: {e}"));
            Ok(())
        }
    }
}

/// The `git push` that deletes the git tag `tag`, through the remote this checkout has for the
/// repository.
pub fn by_git(rt: &Runtime, slug: &RepoSlug, tag: &str) -> String {
    let remote = crate::cmd::repo::push_remote_for(rt, slug).ok().flatten();
    let at = if remote.is_some() { String::new() } else { format!("in a clone of {slug}, ") };
    let remote = remote.unwrap_or_else(|| "origin".to_owned());
    format!(
        "{at}`git push {} --delete {}`",
        shell_word(&remote),
        shell_word(&format!("refs/tags/{tag}"))
    )
}

/// Say that git alone deletes `tag`, which Forgejo has just shown and now answers it has not:
/// its own list of tags lacks it.
pub fn unlisted(e: Error, rt: &Runtime, slug: &RepoSlug, tag: &str) -> Error {
    e.with_hint(format!(
        "git has the tag {tag}, but Forgejo's own list of tags does not: {} deletes it",
        by_git(rt, slug, tag)
    ))
}
