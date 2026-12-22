//! The merge commit's message: `--subject`, and a body from `-b`, `-F` or `-e`.

use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::{MergeStyle, PullRequest};

use super::super::common;
use super::Args;
use crate::cmd::support::interact::Holds;
use crate::cmd::support::{TitleBody, editor_seed};
use crate::runtime::Runtime;

/// What is sent of it. Without a subject Forgejo writes its own; its own body it writes only for
/// a merge without either.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Message {
    pub subject: Option<String>,
    pub body: Option<String>,
}

impl Message {
    /// From the flags, or from an editor that opens on the subject.
    pub fn read(rt: &Runtime, args: &Args, pr: &PullRequest, style: &MergeStyle) -> Result<Self> {
        let seed = args.subject.clone().unwrap_or_else(|| default_subject(pr, style));
        let read = args.body.resolve_as(rt, &editor_seed(&seed, ""), Holds::SubjectAndBody)?;
        if args.body.editor {
            return Self::edited(read, args.subject.is_some(), &seed);
        }
        Ok(Self { subject: args.subject.clone(), body: read.body })
    }

    /// What an editor opened on `seed` left. Emptied, it cancels the merge. A first line left as
    /// it was, where nobody `typed` it, is not sent: the repository may have a template for the
    /// message, which the seed does not know.
    fn edited(read: TitleBody, typed: bool, seed: &str) -> Result<Self> {
        let Some(subject) = read.title else {
            return Err(Error::new(ErrorKind::Cancelled { after_write: false }));
        };
        let subject = (typed || subject != seed.trim()).then_some(subject);
        Ok(Self { subject, body: read.body })
    }
}

/// The subject Forgejo writes without a template (`getMergeMessage` in its
/// `services/pull/merge.go`): the title for a squash, `Merge pull request` for the others, with a
/// fork's head as `owner/repo:branch`.
fn default_subject(pr: &PullRequest, style: &MergeStyle) -> String {
    let (title, n) = (&pr.title, pr.number);
    if *style == MergeStyle::Squash {
        return format!("{title} (#{n})");
    }
    let branch = pr.head.as_ref().map(|h| match common::head_branch(pr) {
        "" => h.label.as_str(),
        branch => branch,
    });
    let branch = branch.unwrap_or_default();
    let repo = |side: Option<&forgejo_model::PrBranchInfo>| {
        side.and_then(|b| b.repo.as_ref()).map(|r| r.full_name.clone())
    };
    let head = match (repo(pr.head.as_ref()), repo(pr.base.as_ref())) {
        (Some(head), Some(base)) if head != base => format!("{head}:{branch}"),
        (None, Some(_)) => format!("<deleted>:{branch}"),
        _ => branch.to_owned(),
    };
    format!("Merge pull request '{title}' (#{n}) from {head} into {}", common::base_ref(pr))
}

#[cfg(test)]
mod tests {
    use forgejo_model::{PrBranchInfo, Repository};

    use super::*;

    fn pull(head_repo: Option<&str>) -> PullRequest {
        let side = |name: &str, repo: Option<&str>| {
            Some(PrBranchInfo {
                r#ref: name.into(),
                label: name.into(),
                repo: repo.map(|r| Repository { full_name: r.into(), ..Repository::default() }),
                ..PrBranchInfo::default()
            })
        };
        PullRequest {
            number: 7.into(),
            title: "Fix it".into(),
            head: side("topic", head_repo),
            base: side("main", Some("o/r")),
            ..PullRequest::default()
        }
    }

    #[test]
    fn the_seed_is_the_subject_forgejo_would_write() {
        for (repo, head) in
            [(Some("o/r"), "topic"), (Some("al/fork"), "al/fork:topic"), (None, "<deleted>:topic")]
        {
            assert_eq!(
                default_subject(&pull(repo), &MergeStyle::Merge),
                format!("Merge pull request 'Fix it' (#7) from {head} into main")
            );
        }
        assert_eq!(default_subject(&pull(None), &MergeStyle::Squash), "Fix it (#7)");
    }

    /// Bug this prevents: a merge message from the editor lost, or a merge done that emptying the
    /// buffer called off.
    #[test]
    fn what_the_editor_left_is_what_is_sent() {
        let read = |title: Option<&str>, body: Option<&str>| TitleBody {
            title: title.map(str::to_owned),
            body: body.map(str::to_owned),
        };
        let why = || Some("why".to_owned());
        let of = |read, typed| Message::edited(read, typed, "Seed (#7)").unwrap();
        let own = |s: &str| Some(s.to_owned());
        assert_eq!(
            of(read(Some("Mine"), Some("why")), false),
            Message { subject: own("Mine"), body: why() }
        );
        assert_eq!(
            of(read(Some("Seed (#7)"), Some("why")), false),
            Message { subject: None, body: why() }
        );
        assert_eq!(of(read(Some("Seed (#7)"), None), true).subject, own("Seed (#7)"));
        let e = Message::edited(read(None, None), false, "Seed (#7)").unwrap_err();
        assert!(matches!(e.kind(), ErrorKind::Cancelled { .. }));
    }
}
