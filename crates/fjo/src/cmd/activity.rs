//! `fjo activity` — what happened around an account: yours, a user's, an organization's or a
//! team's feed, newest first.
//!
//! The feed routes answer one object per event with a machine `op_type` (`commit_repo`,
//! `create_issue`) and a `content` whose shape depends on it (a JSON push summary, or
//! `["12","title"]`). The command's whole value is saying that in words: "pushed to … 2 commits to
//! main: Fix x", "opened issue … #12 Crash on start". `fjo repo activity` prints a repository's
//! feed through the same [`feed`] renderer, so the two cannot drift.
//!
//! Whose feed `OWNER` names is decided by one probe, `GET /orgs/{owner}`: an organization answers
//! it, a user is a 404. Without an owner it is your own feed and there is no probe.

use clap::Args as ClapArgs;
use forgejo_core::Result;

use crate::args::{TeamRef, UserArg};
use crate::cmd::support::resolve::OwnerKind;
use crate::cmd::support::{self, Emit, FieldTable, Prepared};
use crate::global::GlobalOpts;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show the activity feed of a user, an organization or a team, newest first: who
opened or closed an issue, commented, pushed, merged, published a release.

A user's feed holds what they did and what happened in repositories they watch;
--only-performed-by keeps only what they did. An organization's feed is what
happened in its repositories. Without an owner it is your own feed. --date keeps
one day, in the server's time zone. For one repository, see `fjo repo activity`.
Piped output is TSV.

  fjo activity
  fjo activity acme --date 2026-10-11
  fjo activity alice --only-performed-by --json op_type,repo,created
  fjo activity --team acme/core")]
pub struct Args {
    /// A user or organization. Defaults to you
    #[arg(value_name = "OWNER")]
    pub owner: Option<UserArg>,

    /// An organization team's feed, as ORG/TEAM
    #[arg(long, value_name = "ORG/TEAM", conflicts_with_all = ["owner", "only_performed_by"])]
    pub team: Option<TeamRef>,

    /// Only what the user did, not what happened in repositories they watch (users only)
    #[arg(long)]
    pub only_performed_by: bool,

    #[command(flatten)]
    pub window: feed::FeedArgs,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // An account's feed, never a repository's: a `-R` would otherwise be silently ignored. Before
    // `Emit::prepare`, so a bare `--json` (which lists the fields and stops) cannot skip it.
    if globals.repo.is_some() {
        let instead = support::Reach::of(globals).typed("repo activity");
        return Err(support::usage(format!(
            "`activity` is about an account; for a repository use `{instead}`"
        )));
    }
    let Prepared::Ready(emit) =
        Emit::prepare(globals, FieldTable::Model(forgejo_client::fields::FIELDS_ACTIVITY))?
    else {
        return Ok(());
    };
    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        let scope = scope(&api, args).await?;
        let fetched = feed::fetch(&api, globals, &scope, &args.window).await?;
        feed::show(emit, &fetched, &scope)
    })
}

/// Whose feed: the team, the owner (an organization if `/orgs/{owner}` answers), or you.
async fn scope(api: &forgejo_client::Api, args: &Args) -> Result<feed::Scope> {
    if let Some(team) = &args.team {
        let found = support::resolve::team(api, team.org(), team.team()).await?;
        return Ok(feed::Scope::Team { name: team.to_string(), id: found.id.get() });
    }
    // `@me`, like no owner at all, is your own feed: no probe, and "you" in what is shown.
    let Some(owner) = args.owner.as_ref().and_then(UserArg::login) else {
        let login = crate::args::user::me(api).await?;
        return Ok(feed::Scope::User {
            login,
            only_performed_by: args.only_performed_by,
            me: true,
        });
    };
    match support::resolve::owner_kind(api, owner).await? {
        OwnerKind::Org(org) if args.only_performed_by => Err(support::usage(format!(
            "--only-performed-by only narrows a user's feed; {org} is an organization"
        ))),
        OwnerKind::Org(org) => Ok(feed::Scope::Org(org)),
        OwnerKind::Unknown(e) if args.only_performed_by => Err(e.with_hint(format!(
            "could not tell whether {owner} is a user or an organization, and \
             --only-performed-by narrows only a user's feed: use a token that may read \
             organizations (read:organization), or drop --only-performed-by"
        ))),
        // A user's route, which such a token can read; an organization's feed is still
        // reached there, as its owner row.
        OwnerKind::User | OwnerKind::Unknown(_) => Ok(feed::Scope::User {
            login: owner.to_owned(),
            only_performed_by: args.only_performed_by,
            me: false,
        }),
    }
}

/// The one activity renderer and fetch, shared by `fjo activity` and `fjo repo activity`.
pub(crate) mod feed {
    use std::borrow::Cow;

    use clap::Args as ClapArgs;
    use forgejo_client::{Api, query};
    use forgejo_core::Result;
    use forgejo_core::types::RepoSlug;
    use forgejo_model::{Activity, ActivityOpType};

    use crate::args::CalendarDay;
    use crate::cmd::support::render::Blank;
    use crate::cmd::support::{self, Emit, Fetched, Shown};
    use crate::global::GlobalOpts;

    /// Which part of a feed.
    #[derive(Debug, ClapArgs)]
    pub struct FeedArgs {
        /// Only this day, in the server's time zone (YYYY-MM-DD)
        #[arg(long, value_name = "DAY")]
        pub date: Option<CalendarDay>,
    }

    /// Whose feed. Resolved before any feed request.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Scope {
        /// A user's, `me` when it is yours.
        User { login: String, only_performed_by: bool, me: bool },
        /// An organization's.
        Org(String),
        /// An organization team's, as `ORG/TEAM`, with the id its route takes.
        Team { name: String, id: i64 },
        /// A repository's.
        Repo(RepoSlug),
    }

    impl Scope {
        /// `your account`, `acme`, `acme/core`, `o/r`: for the empty note.
        pub fn describe(&self) -> String {
            match self {
                Self::User { me: true, .. } => "your account".to_owned(),
                Self::User { login, .. } => login.clone(),
                Self::Org(name) | Self::Team { name, .. } => name.clone(),
                Self::Repo(slug) => slug.to_string(),
            }
        }
    }

    /// One route per scope, through `support::fetch` (the stream, and its `_page` twin for the
    /// banner's total).
    pub async fn fetch(
        api: &Api,
        globals: &GlobalOpts,
        scope: &Scope,
        args: &FeedArgs,
    ) -> Result<Fetched<Activity>> {
        let date = args.date.map(CalendarDay::as_query);
        let window = support::Window::new(globals);
        match scope {
            Scope::User { login, only_performed_by, .. } => {
                let ops = api.user();
                let q = query::UserListActivityFeedsQuery {
                    date,
                    only_performed_by: only_performed_by.then_some(true),
                    ..Default::default()
                };
                support::fetch(globals, window, ops.list_activity_feeds(login, &q), |p| {
                    ops.list_activity_feeds_page(login, &q, p)
                })
                .await
            }
            Scope::Org(org) => {
                let ops = api.org();
                let q = query::OrgListActivityFeedsQuery { date, ..Default::default() };
                support::fetch(globals, window, ops.list_activity_feeds(org, &q), |p| {
                    ops.list_activity_feeds_page(org, &q, p)
                })
                .await
            }
            Scope::Team { id, .. } => {
                let ops = api.org();
                let q = query::OrgListTeamActivityFeedsQuery { date, ..Default::default() };
                support::fetch(globals, window, ops.list_team_activity_feeds(*id, &q), |p| {
                    ops.list_team_activity_feeds_page(*id, &q, p)
                })
                .await
            }
            Scope::Repo(slug) => {
                let ops = api.repo();
                let q = query::RepoListActivityFeedsQuery { date, ..Default::default() };
                let (owner, name) = (&slug.owner, &slug.name);
                support::fetch(globals, window, ops.list_activity_feeds(owner, name, &q), |p| {
                    ops.list_activity_feeds_page(owner, name, &q, p)
                })
                .await
            }
        }
    }

    /// The one renderer: WHEN, WHO, WHAT, REPOSITORY, DETAIL. `--json` is the API's own
    /// `Activity` objects.
    pub fn show(emit: &mut Emit, fetched: &Fetched<Activity>, scope: &Scope) -> Result<()> {
        let shown = Shown::counted("events")
            .when_empty(format!("no activity for {}", scope.describe()))
            .total(fetched.total)
            .window(fetched.window);
        emit.list(&fetched.items, shown, |t| {
            t.headers(["WHEN", "WHO", "WHAT", "REPOSITORY", "DETAIL"]);
            for a in &fetched.items {
                t.row([
                    support::render::ago(a.created.as_ref(), Blank::Empty),
                    a.act_user.as_ref().map(|u| u.login.clone()).unwrap_or_default(),
                    phrase(&a.op_type).into_owned(),
                    a.repo.as_ref().map(|r| r.full_name.clone()).unwrap_or_default(),
                    detail(a),
                ]);
            }
        })
    }

    /// What happened, as a verb phrase: `opened issue`, `pushed to`, `merged pull request`.
    pub fn phrase(op: &ActivityOpType) -> Cow<'static, str> {
        use ActivityOpType as Op;
        Cow::Borrowed(match op {
            Op::CreateRepo => "created the repository",
            Op::RenameRepo => "renamed the repository",
            Op::StarRepo => "starred",
            Op::WatchRepo => "watched",
            Op::CommitRepo => "pushed to",
            Op::CreateIssue => "opened issue",
            Op::CreatePullRequest => "opened pull request",
            Op::TransferRepo => "transferred",
            Op::PushTag => "pushed the tag",
            Op::CommentIssue => "commented on issue",
            Op::MergePullRequest => "merged pull request",
            Op::CloseIssue => "closed issue",
            Op::ReopenIssue => "reopened issue",
            Op::ClosePullRequest => "closed pull request",
            Op::ReopenPullRequest => "reopened pull request",
            Op::DeleteTag => "deleted the tag",
            Op::DeleteBranch => "deleted the branch",
            Op::MirrorSyncPush => "mirrored a push to",
            Op::MirrorSyncCreate => "mirrored a new ref to",
            Op::MirrorSyncDelete => "mirrored the deletion of a ref in",
            Op::ApprovePullRequest => "approved pull request",
            Op::RejectPullRequest => "requested changes on pull request",
            Op::CommentPull => "commented on pull request",
            Op::PublishRelease => "published the release",
            Op::PullReviewDismissed => "dismissed a review of pull request",
            Op::PullRequestReadyForReview => "marked ready for review pull request",
            Op::AutoMergePullRequest => "scheduled the merge of pull request",
            // A type newer than the spec: its own words are the best description there is.
            Op::Unknown(s) => return Cow::Owned(s.replace('_', " ")),
            // `ActivityOpType` is `#[non_exhaustive]`, so the compiler insists on this arm; every
            // variant the spec knows is named above, and a test walks them all.
            other => return Cow::Owned(other.as_str().replace('_', " ")),
        })
    }

    /// How an event's `content` is shaped, by its type.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Content {
        /// A JSON push summary (`PushCommits`).
        Push,
        /// Nothing worth showing besides the ref.
        Ref,
        /// The release's title; the ref is its tag.
        Release,
        /// An issue or pull request and its title.
        Issue,
        /// An issue or pull request and the first line of a comment or a review.
        Comment,
        /// A pull request, the reviewer, and why the review was dismissed.
        Dismissal,
        /// What a repository was called before a rename or a transfer.
        OldName,
        /// Free text, or nothing.
        Plain,
    }

    fn content(op: &ActivityOpType) -> Content {
        use ActivityOpType as Op;
        match op {
            Op::CommitRepo | Op::MirrorSyncPush => Content::Push,
            Op::PushTag
            | Op::DeleteTag
            | Op::DeleteBranch
            | Op::MirrorSyncCreate
            | Op::MirrorSyncDelete => Content::Ref,
            Op::PublishRelease => Content::Release,
            Op::CreateIssue
            | Op::CreatePullRequest
            | Op::MergePullRequest
            | Op::AutoMergePullRequest
            | Op::CloseIssue
            | Op::ReopenIssue
            | Op::ClosePullRequest
            | Op::ReopenPullRequest
            | Op::PullRequestReadyForReview => Content::Issue,
            // Forgejo's `services/feed` notifier writes the first line of an approval's or a
            // change request's text, as it does a comment's.
            Op::CommentIssue | Op::CommentPull | Op::ApprovePullRequest | Op::RejectPullRequest => {
                Content::Comment
            }
            Op::PullReviewDismissed => Content::Dismissal,
            Op::RenameRepo | Op::TransferRepo => Content::OldName,
            Op::CreateRepo | Op::StarRepo | Op::WatchRepo | Op::Unknown(_) => Content::Plain,
            // `#[non_exhaustive]` forces this arm; see `phrase`.
            _ => Content::Plain,
        }
    }

    /// The rest of the line: `#12 Crash on start`, `2 commits to main: Fix x`, `v1.2 (v1.2)`.
    pub fn detail(a: &Activity) -> String {
        let reference = short_ref(&a.ref_name);
        match content(&a.op_type) {
            Content::Push => push_detail(&a.content, reference),
            Content::Ref => reference.to_owned(),
            Content::Release => release_detail(&one_line(&a.content), reference),
            shape @ (Content::Issue | Content::Comment | Content::Dismissal) => {
                match IssueContent::parse(&a.content, shape) {
                    Some(issue) => issue.describe(shape),
                    None => one_line(&a.content),
                }
            }
            Content::OldName => match one_line(&a.content) {
                old if old.is_empty() => old,
                old => format!("from {old}"),
            },
            Content::Plain => one_line(&a.content),
        }
    }

    /// `N commits to <ref>: <newest subject>`, or the ref alone when the summary will not parse.
    fn push_detail(content: &str, reference: &str) -> String {
        let Ok(push) = serde_json::from_str::<PushContent>(content) else {
            return reference.to_owned();
        };
        let count = push.len.max(push.commits.len());
        if count == 0 {
            return reference.to_owned();
        }
        let n = u64::try_from(count).unwrap_or(u64::MAX);
        let mut out = format!("{count} commit{} to {reference}", support::plural_s(n));
        if let Some(subject) = push.commits.first().and_then(|c| c.message.lines().next())
            && !subject.trim().is_empty()
        {
            out.push_str(": ");
            out.push_str(subject.trim());
        }
        out
    }

    /// `Title (tag)`, or whichever of the two the release has: no stray `()` for an empty tag
    /// and no bare `(v1.2)` for an untitled release.
    fn release_detail(title: &str, tag: &str) -> String {
        match (title.is_empty(), tag.is_empty()) {
            (false, false) => format!("{title} ({tag})"),
            (false, true) => title.to_owned(),
            (true, _) => tag.to_owned(),
        }
    }

    /// The first line of `text`, trimmed: a table row holds one line.
    fn one_line(text: &str) -> String {
        text.lines().next().unwrap_or_default().trim().to_owned()
    }

    /// `content` of a push (`commit_repo`, `mirror_sync_push`), as Forgejo serialises
    /// `PushCommits`: the newest commit first, and `Len` the whole push's size.
    #[derive(Debug, Default, serde::Deserialize)]
    #[serde(rename_all = "PascalCase", default)]
    struct PushContent {
        commits: Vec<PushCommit>,
        len: usize,
    }

    #[derive(Debug, Default, serde::Deserialize)]
    #[serde(rename_all = "PascalCase", default)]
    struct PushCommit {
        message: String,
    }

    /// `content` of an issue or pull request event.
    #[derive(Debug, PartialEq, Eq)]
    struct IssueContent {
        number: u64,
        /// The title or the comment, or a dismissal's reason.
        text: String,
        /// Whose review was dismissed; empty for every other event.
        reviewer: String,
    }

    impl IssueContent {
        /// Read as Forgejo's `GetIssueInfos` does: a JSON array of strings (`["12","title"]`,
        /// `["12","reviewer","reason"]`), or the `12|title` that events from before that hold.
        fn parse(content: &str, shape: Content) -> Option<Self> {
            let parts: Vec<String> = if content.starts_with('[') && content.ends_with(']') {
                serde_json::from_str(content).ok()?
            } else {
                // Only a dismissal has a third part; the text of the others may hold a `|`.
                let most = if shape == Content::Dismissal { 3 } else { 2 };
                content.splitn(most, '|').map(str::to_owned).collect()
            };
            let mut parts = parts.into_iter();
            let number = parts.next()?.parse().ok()?;
            let mut next = || parts.next().unwrap_or_default();
            let reviewer = if shape == Content::Dismissal { next() } else { String::new() };
            Some(Self { number, text: next(), reviewer })
        }

        fn describe(&self, shape: Content) -> String {
            let mut out = format!("#{}", self.number);
            if !self.reviewer.is_empty() {
                out.push_str(" by ");
                out.push_str(&self.reviewer);
            }
            let text = one_line(&self.text);
            if !text.is_empty() {
                out.push_str(if shape == Content::Issue { " " } else { ": " });
                out.push_str(&text);
            }
            out
        }
    }

    /// `refs/heads/x` / `refs/tags/x` → `x`.
    fn short_ref(r: &str) -> &str {
        r.strip_prefix("refs/heads/").or_else(|| r.strip_prefix("refs/tags/")).unwrap_or(r)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Every type the spec knows, so the phrase table cannot silently fall back for one.
        const KNOWN: &[ActivityOpType] = &[
            ActivityOpType::CreateRepo,
            ActivityOpType::RenameRepo,
            ActivityOpType::StarRepo,
            ActivityOpType::WatchRepo,
            ActivityOpType::CommitRepo,
            ActivityOpType::CreateIssue,
            ActivityOpType::CreatePullRequest,
            ActivityOpType::TransferRepo,
            ActivityOpType::PushTag,
            ActivityOpType::CommentIssue,
            ActivityOpType::MergePullRequest,
            ActivityOpType::CloseIssue,
            ActivityOpType::ReopenIssue,
            ActivityOpType::ClosePullRequest,
            ActivityOpType::ReopenPullRequest,
            ActivityOpType::DeleteTag,
            ActivityOpType::DeleteBranch,
            ActivityOpType::MirrorSyncPush,
            ActivityOpType::MirrorSyncCreate,
            ActivityOpType::MirrorSyncDelete,
            ActivityOpType::ApprovePullRequest,
            ActivityOpType::RejectPullRequest,
            ActivityOpType::CommentPull,
            ActivityOpType::PublishRelease,
            ActivityOpType::PullReviewDismissed,
            ActivityOpType::PullRequestReadyForReview,
            ActivityOpType::AutoMergePullRequest,
        ];

        fn activity(op: &str, content: &str, reference: &str) -> Activity {
            Activity {
                op_type: serde_json::from_value(serde_json::json!(op)).unwrap(),
                content: content.to_owned(),
                ref_name: reference.to_owned(),
                ..Activity::default()
            }
        }

        #[test]
        fn every_known_op_type_has_its_own_phrase() {
            assert_eq!(KNOWN.len(), ActivityOpType::KNOWN.len(), "a new type needs a phrase");
            for op in KNOWN {
                let said = phrase(op);
                assert!(!said.is_empty(), "{op:?}");
                assert_ne!(said, op.as_str().replace('_', " "), "{op:?} falls back to its name");
            }
        }

        #[test]
        fn an_unknown_op_type_reads_as_words() {
            let op: ActivityOpType =
                serde_json::from_value(serde_json::json!("fork_repo")).unwrap();
            assert_eq!(phrase(&op), "fork repo");
            assert_eq!(detail(&activity("fork_repo", "a/b\nmore", "")), "a/b");
        }

        #[test]
        fn push_detail_counts_commits_and_shows_the_newest_subject() {
            let content = r#"{"Commits":[{"Sha1":"b","Message":"Fix x\n\nbody"},{"Sha1":"a","Message":"Add y"}],"HeadCommit":null,"CompareURL":"","Len":3}"#;
            assert_eq!(
                detail(&activity("commit_repo", content, "refs/heads/main")),
                "3 commits to main: Fix x"
            );
            let one = r#"{"Commits":[{"Message":"Only"}],"Len":1}"#;
            assert_eq!(
                detail(&activity("mirror_sync_push", one, "refs/heads/dev")),
                "1 commit to dev: Only"
            );
        }

        #[test]
        fn push_detail_survives_content_that_is_not_json() {
            assert_eq!(detail(&activity("commit_repo", "not json", "refs/heads/main")), "main");
            assert_eq!(detail(&activity("commit_repo", "{}", "refs/heads/main")), "main");
        }

        /// Bug this prevents: `["12","Crash on start"]` printed as it is, which is how Forgejo
        /// stores it since titles with a `|` in them broke the older `12|title`.
        #[test]
        fn an_issue_event_reads_as_its_number_and_text_in_both_encodings() {
            for (op, content, said) in [
                ("create_issue", r#"["12","Crash on start"]"#, "#12 Crash on start"),
                ("create_issue", "12|Crash on start", "#12 Crash on start"),
                ("create_issue", r#"["12","a|b"]"#, "#12 a|b"),
                ("create_issue", "12|a|b", "#12 a|b"),
                ("create_issue", r#"["12","[wip] x"]"#, "#12 [wip] x"),
                ("close_issue", r#"["12",""]"#, "#12"),
                ("close_issue", "12|", "#12"),
                ("comment_pull", r#"["7","Looks good\nto me"]"#, "#7: Looks good"),
                ("comment_pull", "7|Looks good\nto me", "#7: Looks good"),
                ("approve_pull_request", r#"["7","Ship it"]"#, "#7: Ship it"),
                ("reject_pull_request", r#"["7","Needs tests"]"#, "#7: Needs tests"),
                ("approve_pull_request", r#"["7",""]"#, "#7"),
                ("pull_review_dismissed", r#"["4","alice","stale"]"#, "#4 by alice: stale"),
                ("pull_review_dismissed", "4|alice|stale", "#4 by alice: stale"),
                ("pull_review_dismissed", "4||", "#4"),
                // Not one of the two shapes: shown as it came.
                ("create_issue", "x|y", "x|y"),
                ("create_issue", "[1]", "[1]"),
                ("create_issue", "", ""),
            ] {
                assert_eq!(detail(&activity(op, content, "")), said, "{op} {content}");
            }
        }

        #[test]
        fn release_and_ref_details() {
            assert_eq!(
                detail(&activity("publish_release", "Version 1.2", "refs/tags/v1.2")),
                "Version 1.2 (v1.2)"
            );
            assert_eq!(detail(&activity("publish_release", "", "refs/tags/v1.2")), "v1.2");
            assert_eq!(detail(&activity("publish_release", "Version 1.2", "")), "Version 1.2");
            assert_eq!(detail(&activity("publish_release", "", "")), "");
            assert_eq!(detail(&activity("delete_branch", "", "refs/heads/topic")), "topic");
            assert_eq!(detail(&activity("rename_repo", "old", "")), "from old");
            assert_eq!(detail(&activity("transfer_repo", "acme/core", "")), "from acme/core");
        }

        #[test]
        fn short_ref_strips_heads_and_tags() {
            assert_eq!(short_ref("refs/heads/feat/x"), "feat/x");
            assert_eq!(short_ref("refs/tags/v1"), "v1");
            assert_eq!(short_ref("main"), "main");
        }
    }
}

#[cfg(test)]
mod command_tests {
    use std::sync::Arc;

    use forgejo_core::context::git::FakeGit;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const FEED: &str = r#"[
        {"id":2,"op_type":"create_issue","content":"[\"12\",\"Crash on start\"]","act_user":{"login":"ann"},"repo":{"full_name":"acme/core"}},
        {"id":1,"op_type":"commit_repo","ref_name":"refs/heads/main","content":"{\"Commits\":[{\"Message\":\"Fix x\"}],\"Len\":2}","act_user":{"login":"bob"},"repo":{"full_name":"acme/core"}}
    ]"#;

    fn fake() -> Arc<FakeTransport> {
        let fake =
            t::on(t::transport(), "GET", "/api/v1/user", Canned::json(200, r#"{"login":"me"}"#));
        let fake = t::on(fake, "GET", "/api/v1/users/me/activities/feeds", t::one_page(FEED));
        let fake = t::on(fake, "GET", "/api/v1/users/ann/activities/feeds", t::one_page("[]"));
        let fake =
            t::on(fake, "GET", "/api/v1/orgs/ann", Canned::json(404, r#"{"message":"not found"}"#));
        let fake =
            t::on(fake, "GET", "/api/v1/orgs/acme", Canned::json(200, r#"{"id":3,"name":"acme"}"#));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/activities/feeds", t::one_page(FEED));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/orgs/acme/teams",
            t::one_page(r#"[{"id":9,"name":"Core"}]"#),
        );
        let fake = t::on(fake, "GET", "/api/v1/teams/9/activities/feeds", t::one_page(FEED));
        let fake =
            t::on(fake, "GET", "/api/v1/repos/acme/core/activities/feeds", t::one_page(FEED));
        Arc::new(fake)
    }

    fn run(argv: &[&str], fake: &Arc<FakeTransport>) -> (forgejo_core::Result<()>, String) {
        t::run_captured(argv, Arc::clone(fake), FakeGit::not_a_repo)
    }

    #[test]
    fn activity_without_owner_reads_your_feed() {
        let fake = fake();
        let (r, out) = run(&["activity"], &fake);
        r.unwrap();
        assert!(out.contains("opened issue"), "{out}");
        assert_eq!(
            t::requests(&fake),
            ["GET /api/v1/user", "GET /api/v1/users/me/activities/feeds"]
        );
    }

    /// Bug this prevents: `@me` sent as a login, or probed as an organization called `@me`.
    #[test]
    fn at_me_is_your_own_feed() {
        let fake = fake();
        let (r, _) = run(&["activity", "@me"], &fake);
        r.unwrap();
        assert_eq!(
            t::requests(&fake),
            ["GET /api/v1/user", "GET /api/v1/users/me/activities/feeds"]
        );
    }

    #[test]
    fn an_owner_that_is_an_org_reads_the_org_feed() {
        let fake = fake();
        let (r, _) = run(&["activity", "acme"], &fake);
        r.unwrap();
        assert_eq!(
            t::requests(&fake),
            ["GET /api/v1/orgs/acme", "GET /api/v1/orgs/acme/activities/feeds"]
        );
        let fake = self::fake();
        let (r, _) = run(&["activity", "ann", "--only-performed-by"], &fake);
        r.unwrap();
        let feed = t::calls(&fake, "GET", "/api/v1/users/ann/activities/feeds");
        assert_eq!(feed[0].query_param("only-performed-by"), Some("true"), "{}", feed[0].query);
    }

    #[test]
    fn only_performed_by_on_an_org_is_a_usage_error() {
        let fake = fake();
        let (r, _) = run(&["activity", "acme", "--only-performed-by"], &fake);
        let err = r.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("acme is an organization"), "{err}");
        assert_eq!(t::requests(&fake), ["GET /api/v1/orgs/acme"], "no feed is read");
    }

    /// Bug this prevents: a token that may not read organizations taken as proof the owner is a
    /// user, so `--only-performed-by` narrowed what may be an organization's feed unseen.
    #[test]
    fn only_performed_by_refuses_an_owner_it_cannot_tell_apart() {
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/orgs/acme",
            Canned::json(
                403,
                r#"{"message":"token does not have at least one of required scope(s): [read:organization]"}"#,
            ),
        ));
        let (r, _) = run(&["activity", "acme", "--only-performed-by"], &fake);
        let err = r.unwrap_err();
        let said =
            forgejo_core::error::render::render(&err, forgejo_core::error::render::Color::Never);
        assert!(said.contains("could not tell whether acme"), "{said}");
        assert_eq!(t::requests(&fake), ["GET /api/v1/orgs/acme"], "no feed is read");
    }

    /// Bug this prevents: `-R` ignored when a bare `--json` lists the fields and stops first.
    #[test]
    fn repo_flag_is_refused_before_a_bare_json() {
        let fake = fake();
        let (r, out) = run(&["activity", "-R", "acme/core", "--json"], &fake);
        let err = r.unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        assert!(err.to_string().contains("fjo repo activity -R acme/core"), "{err}");
        assert_eq!(out, "");
    }

    #[test]
    fn repo_flag_points_at_repo_activity() {
        let fake = fake();
        let (r, _) = run(&["activity", "-R", "acme/core"], &fake);
        let err = r.unwrap_err();
        assert_eq!(err.exit_code(), 2);
        assert!(err.to_string().contains("fjo repo activity -R acme/core"), "{err}");
        // A host typed in -R is kept, as --host, so the suggestion reaches the same instance.
        let (r, _) = run(&["activity", "-R", "git.example.org/acme/core"], &fake);
        let err = r.unwrap_err().to_string();
        assert!(err.contains("fjo repo activity --host git.example.org -R acme/core"), "{err}");
        // A --host typed with credentials names the host, never them.
        let argv = ["activity", "--host", "https://me:s3cret@git.example.org", "-R", "acme/core"];
        let err = run(&argv, &fake).0.unwrap_err().to_string();
        assert!(err.contains("fjo repo activity --host git.example.org -R acme/core"), "{err}");
        assert!(!err.contains("s3cret"), "{err}");
        assert!(fake.calls().is_empty(), "{:?}", t::requests(&fake));
    }

    #[test]
    fn team_feed_resolves_the_team_by_name() {
        let fake = fake();
        let (r, _) = run(&["activity", "--team", "acme/core"], &fake);
        r.unwrap();
        assert_eq!(
            t::requests(&fake),
            ["GET /api/v1/orgs/acme/teams", "GET /api/v1/teams/9/activities/feeds"]
        );
    }

    #[test]
    fn date_is_sent_as_the_day() {
        let fake = fake();
        let (r, _) = run(&["repo", "activity", "acme/core", "--date", "2026-10-11"], &fake);
        r.unwrap();
        let feed = t::calls(&fake, "GET", "/api/v1/repos/acme/core/activities/feeds");
        assert_eq!(feed[0].query_param("date"), Some("2026-10-11"), "{}", feed[0].query);
    }

    #[test]
    fn repo_activity_reads_the_repo_feed() {
        let fake = fake();
        let (r, out) = run(&["repo", "activity", "acme/core"], &fake);
        r.unwrap();
        assert!(out.contains("2 commits to main: Fix x"), "{out}");
        assert_eq!(t::requests(&fake), ["GET /api/v1/repos/acme/core/activities/feeds"]);
    }

    /// The same events print the same table from either command, because there is one renderer.
    #[test]
    fn both_commands_render_through_one_renderer() {
        let fake = fake();
        let (r, account) = run(&["activity", "acme"], &fake);
        r.unwrap();
        let (r, repo) = run(&["repo", "activity", "acme/core"], &fake);
        r.unwrap();
        assert_eq!(account, repo);
        insta::assert_snapshot!(t::output_report(
            &[
                &["activity"],
                &["activity", "--json", "op_type,content"],
                &["activity", "--jq", ".[].op_type"],
                &["activity", "--json"],
                &["activity", "ann"],
                &["repo", "activity", "acme/core"],
                &["repo", "activity", "acme/core", "--json", "id"],
            ],
            &fake,
            FakeGit::not_a_repo,
        ));
    }
}
