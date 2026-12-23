//! `fjo pr create` — including AGit, the thing `gh` structurally cannot do.
//!
//! # AGit
//!
//! Every forge in the GitHub lineage requires a *branch* to open a pull request from, and — if you
//! cannot push to the repository — a *fork* to put that branch in. Forgejo also accepts pull
//! requests over **AGit**, which needs neither. You push your commits to a magic ref:
//!
//! ```text
//! git push origin HEAD:refs/for/main/my-topic
//! ```
//!
//! and the server creates a pull request against `main` from those commits. Nothing is added to the
//! repository's branch namespace, no fork exists, and a contributor with no write access can do it
//! against a repository that allows it. `git push` is the entire protocol, which is why this is
//! structural rather than a feature `gh` merely lacks: there is no GitHub API call that would do it.
//!
//! Three rules the implementation has to respect, because Forgejo enforces them:
//!
//! 1. **A topic is mandatory.** `refs/for/<base>` with no topic is refused. `fjo` defaults the
//!    topic to the current branch's name, which is both memorable and stable — and stability is what
//!    matters, because…
//! 2. **Updating means pushing the same topic again.** A different topic opens a *second* pull
//!    request. This is why the default is the branch name rather than, say, a timestamp.
//! 3. **An amended or rebased history needs `--force-push`,** since the update must otherwise be a
//!    fast-forward. That is the same rule as any other push, arriving in a place people do not
//!    expect it.
//!
//! Reference: <https://forgejo.org/docs/latest/user/agit-support/>.
//!
//! The push itself — the refspec, the push options, and the advice a refusal carries — lives in
//! [`forgejo_core::context::git::agit`], because `git push` *is* the protocol and there is no API
//! call to pair it with. This module supplies the title, the body and the topic, and reads back
//! the pull request the server says it created.
//!
//! ## Where a refusal is printed
//!
//! [`forgejo_core::context::git::GitCtx::push_agit`] folds git's stderr into the error it returns
//! rather than letting this module `eprint!` it first. That is a deliberate choice between the two
//! shapes `push_agit`'s own documentation offers, and the reason is redaction: a remote URL can
//! carry an embedded credential, git repeats that URL verbatim in a push failure, and only
//! `forgejo-core` can scrub it. Echoing the raw stderr here and *then* erroring would publish a
//! token into whatever the user pastes into a bug report. Nothing is lost — the error carries
//! every line git said, under `git says:` — and the successful path still relays git's stderr as
//! it arrives, which is where Forgejo's `remote:` lines with the pull request URL show up.
//!
//! # `--recover`
//!
//! A `create` that fails after the user wrote three paragraphs in the editor has destroyed work. So
//! the title and body are written to a recovery file *before* the request goes out, the failure
//! message names it, and `--recover` replays it. Small feature; it is the difference between
//! shrugging and swearing.

use std::path::PathBuf;

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::context::RepoContext;
use forgejo_core::context::git::{AgitPush, AgitRef, FetchSpec, GitCtx, Refspec};
use forgejo_core::dry_run::shell_word;
use forgejo_core::error::{ErrorKind, StepFailure};
use forgejo_core::types::ids::{IssueIndex, LabelId};
use forgejo_core::types::{CommitSha, RepoSlug};
use forgejo_core::{Error, Result};
use forgejo_model::{CreatePullRequestOption, PullRequest};
use futures::{StreamExt, TryStreamExt};

use super::common;
use super::reviewers::{self, Reviewers};
use crate::args::{DueDay, Principal, StateFilter, Switch, UserArg, resolve_users};

use crate::cmd::issue::board::Move;
use crate::cmd::issue::meta::{At, Links, LinksArg, Rest, Written, offset_of};
use crate::cmd::support::resolve::IdFallback;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, BodyOpts, Emit, usage};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Create a pull request.

--base defaults to the repository's default branch; --head defaults to the current
branch. The server links references such as Fixes #123 in the body.

--agit pushes to refs/for/<base>/<topic> without creating a fork or branch.
The topic defaults to the current branch name. Reuse it to update the same pull
request; use --force-push after amending or rebasing commits.

Use --title for the title; -t is reserved for output templates.

  fjo pr create --fill
  fjo pr create --title 'Fix the thing' -b 'Fixes #12' -l bug -r alice
  fjo pr create -e --draft
  fjo pr create --agit --topic fix-parser --fill
  fjo pr create --agit --force-push        # after amending
  fjo pr create --dry-run --fill")]
pub struct Args {
    /// Title. There is no `-t`: that is the global `--template`
    #[arg(long, value_name = "TEXT")]
    pub title: Option<String>,

    #[command(flatten)]
    pub body: BodyOpts,

    /// Open the compare page in a browser instead of creating anything
    #[arg(short = 'w', long)]
    pub web: bool,

    /// Take the title and body from the commits on this branch
    #[arg(short = 'f', long, conflicts_with = "fill_first")]
    pub fill: bool,

    /// Take the title and body from the first commit only
    #[arg(long)]
    pub fill_first: bool,

    /// Take the title from the first commit, and the body from the whole message of each
    #[arg(long, conflicts_with_all = ["fill", "fill_first"])]
    pub fill_verbose: bool,

    /// Open as a draft. Forgejo marks drafts with a `WIP:` title prefix
    #[arg(short = 'd', long)]
    pub draft: bool,

    /// Branch to merge into. Defaults to the repository's default branch
    #[arg(short = 'B', long, value_name = "BRANCH", value_parser = crate::args::ref_name)]
    pub base: Option<String>,

    /// Branch to merge from. Defaults to the current branch
    #[arg(short = 'H', long, value_name = "BRANCH", value_parser = crate::args::ref_name, conflicts_with = "agit")]
    pub head: Option<String>,

    /// Assign a user. Repeatable; `@me` is you
    #[arg(short = 'a', long, value_name = "USER")]
    pub assignee: Vec<UserArg>,

    /// Add a label by name. Repeatable
    #[arg(short = 'l', long, value_name = "NAME")]
    pub label: Vec<String>,

    /// Milestone, by title
    #[arg(short = 'm', long, value_name = "TITLE")]
    pub milestone: Option<String>,

    /// Due date: YYYY-MM-DD, or an RFC 3339 timestamp, of which the date is kept
    #[arg(long, value_name = "DATE")]
    pub deadline: Option<DueDay>,

    #[command(flatten)]
    pub links: LinksArg,

    /// Put it on this project board, by title: the repository's, or else its owner's
    #[arg(short = 'p', long, value_name = "TITLE")]
    pub project: Option<String>,

    /// Request a review from a user or a team of the repository's organization. Repeatable. Not
    /// from yourself: nobody reviews their own pull request
    #[arg(short = 'r', long, value_name = "USER|ORG/TEAM")]
    pub reviewer: Vec<Principal>,

    /// Let who may write to the base repository push to the head branch
    #[arg(long, conflicts_with_all = ["no_maintainer_edit", "agit"])]
    pub maintainer_edit: bool,
    /// Do not let them, which is the default
    #[arg(long, conflicts_with = "agit")]
    pub no_maintainer_edit: bool,

    /// Reuse the title and body saved by a run that failed
    #[arg(long)]
    pub recover: bool,

    /// Open the pull request over AGit: no branch, no fork
    #[arg(long)]
    pub agit: bool,

    /// AGit topic. Defaults to the current branch name; the same topic updates the same pull request
    #[arg(long, value_name = "TOPIC", value_parser = crate::args::ref_name, requires = "agit")]
    pub topic: Option<String>,

    /// Force the AGit push, for a history you amended or rebased
    #[arg(long, requires = "agit")]
    pub force_push: bool,

    /// Git remote to push through. Defaults to whichever remote names the base repository
    #[arg(long, value_name = "NAME")]
    pub remote: Option<String>,
}

impl Args {
    fn fills(&self) -> bool {
        self.fill || self.fill_first || self.fill_verbose
    }
}

pub async fn run(
    rt: &mut Runtime,
    globals: &GlobalOpts,
    args: &Args,
    emit: &mut Emit,
) -> Result<()> {
    // Read here and written last: both take the web session, which no other step does.
    let board = match &args.project {
        Some(title) if !args.web => {
            let slug = rt.repo(globals)?.slug.clone();
            Some(Move::onto(rt, &slug, title).await?)
        }
        _ => None,
    };
    let Some((pr, slug, mut rest)) = open(rt, globals, args, board.as_ref()).await? else {
        return Ok(());
    };
    if let Some(board) = &board {
        let api = support::api(rt);
        match api.issue().get_issue(&slug.owner, &slug.name, pr.number.get()).await {
            // A pull request's own id is another number.
            Ok(issue) => board.write(rt, &slug, (pr.number, issue.id), &mut rest).await?,
            Err(e) => {
                rest.failed(format!("read #{} as an issue", pr.number), e, |cmd| board.flag(cmd))?;
            }
        }
    }
    // It is there whatever failed after it, so it is printed all the same.
    support::print_and_end(rest.finish(), || emit.one_text(&pr, |_| format!("{}\n", pr.html_url)))
}

/// Everything `pr create` does but its board, which is `board`, for a report that names it.
/// `None` when it opened a browser and nothing else.
async fn open(
    rt: &Runtime,
    globals: &GlobalOpts,
    args: &Args,
    board: Option<&Move>,
) -> Result<Option<(PullRequest, RepoSlug, Rest)>> {
    let api = support::api(rt);
    let repo = rt.repo(globals)?;
    let slug = repo.slug.clone();
    // Before any request. AGit names no head: it pushes what is checked out.
    let head = if args.agit && !args.web { None } else { Some(head_for(rt, repo, args)?) };
    // The base branch falls back to the repository's own default, which is one request and
    // the difference between `fjo pr create --fill` working and needing `-B main` every
    // time. Asked for only when it is actually the answer: this used to be unconditional,
    // and `--base` did not save the request, so `fjo pr create --agit --dry-run --base main`
    // — a command that changes nothing and was told the one thing the request would have
    // told it — still needed the network and a working token, and exited 6 without one.
    //
    // It is `?`, and it is the FIRST thing the command does, which is why it is worth being
    // careful about. For `--agit` the push is the whole protocol; a hard failure here means
    // no push happened at all, so the visible result is a pull request that never appeared
    // with nothing on stdout to say why. That is exactly how a scheme-guessing bug in the
    // integration harness read as "AGit is broken" for a full CI round trip.
    let base = match args.base.clone() {
        Some(base) => base,
        None => support::resolve::default_branch(&api, &slug).await?,
    };
    if args.web
        && let Some(head) = &head
    {
        // Before anything is composed: the page takes the two branches and nothing else, and
        // fills in the title and body itself, from the commits.
        support::left_behind(
            "compare page",
            &[
                ("--title", args.title.is_some()),
                ("--body", args.body.body.is_some()),
                ("--body-file", args.body.body_file.is_some()),
                ("--editor", args.body.editor),
                ("--fill", args.fill),
                ("--fill-first", args.fill_first),
                ("--fill-verbose", args.fill_verbose),
                ("--draft", args.draft),
                ("--assignee", !args.assignee.is_empty()),
                ("--label", !args.label.is_empty()),
                ("--milestone", args.milestone.is_some()),
                ("--deadline", args.deadline.is_some()),
                ("--blocked-by", !args.links.blocked_by.is_empty()),
                ("--blocks", !args.links.blocks.is_empty()),
                ("--project", args.project.is_some()),
                ("--reviewer", !args.reviewer.is_empty()),
                ("--maintainer-edit", args.maintainer_edit),
                ("--no-maintainer-edit", args.no_maintainer_edit),
                ("--recover", args.recover),
                ("--agit", args.agit),
            ],
        );
        return open_compare(rt, &slug, &base, head).map(|()| None);
    }
    // For `--fill`, which needs it to find the base's remote-tracking ref.
    let remote = args.remote.clone().or(crate::cmd::repo::remote_for(rt, &slug)?);
    // `--fill` measures "my commits" against the base *as the server has it*. A local
    // remote-tracking ref can be any amount behind, and every commit it is missing used to
    // end up in the title and body (fjo#30). Asked for only when filling, for the same reason
    // the default branch is only asked for when `--base` is missing.
    let server_base = if args.fills() {
        api.repo()
            .get_branch(&slug.owner, &slug.name, &base)
            .await?
            .commit
            .map(|commit| commit.id)
            .filter(|id| !id.is_empty())
    } else {
        None
    };

    let mut draft =
        Draft::from_flags(rt, args, &slug, &base, remote.as_deref(), server_base.as_deref())?;
    if !args.body.editor {
        draft.ensure_title(rt)?;
    }

    let mut recovery = Recovery::new(rt, &slug);
    if !args.body.editor {
        recovery.save(&draft);
    }
    let opening = Opening { rt, api: &api, args, slug: &slug, base: &base, head: head.as_deref() };
    let Opened { mut pr, reviewers, links, unread } = match opening.open(draft, &mut recovery).await
    {
        Ok(opened) => opened,
        Err(e) => {
            return Err(recovery.offer(e, &repo.command(&replay(args, head.as_deref()))));
        }
    };
    recovery.discard();

    let edit = support::Reach::of(globals).in_repo("pr edit", &slug);
    let number = unread.as_ref().map_or(Some(pr.number.get()), |unread| unread.number);
    let number = number.map_or_else(|| "NUMBER".to_owned(), |n| n.to_string());
    let edit = edit.operand(&number);
    if args.agit
        && let Some((what, flags)) = agit_leftovers(args)
    {
        let edit = edit.clone();
        let edit = flags.iter().fold(edit, |cmd, (flag, value)| cmd.flag_value(flag, value));
        support::warn(&format!("`{edit}` sets {what}"));
    }
    if unread.is_some() {
        let why = "the pull request could not be read back, so this was not tried";
        let asked = [
            (!links.is_empty(), "record its dependencies"),
            (board.is_some(), "put it on its board"),
            (!reviewers.is_empty(), "request the reviews"),
        ];
        let failed: Vec<_> = asked
            .into_iter()
            .filter(|(asked, _)| *asked)
            .map(|(_, step)| (step.to_owned(), StepFailure::from(why)))
            .collect();
        if !failed.is_empty() {
            let again = links.flags(edit);
            let again = board.map_or(again.clone(), |board| board.flag(again));
            let retry = vec![reviewers.flags(again, &slug).into()];
            let (what, done) = ("the pull request was opened by the push".to_owned(), Vec::new());
            return Err(Error::new(ErrorKind::PartlyDone { what, done, failed, retry }));
        }
    }
    let mut steps = Steps::default();
    steps.done(format!("#{} was opened ({})", pr.number, pr.html_url));
    let mut rest = Rest::after(steps, edit);
    // Over AGit the push may have been to a pull request that was there before.
    let written = if args.agit { Written::Before } else { Written::Now };
    let at = At { api: &api, slug: &slug, term: rt.term() };
    links.write(at, pr.number, written, &mut rest).await?;
    // Off for each pull request the API makes, whatever the repository's setting for new ones: only
    // the web page's form goes by that.
    let allow = Switch::from_flags(args.maintainer_edit, args.no_maintainer_edit).get();
    if let Some(allow) = allow.filter(|allow| *allow != pr.allow_maintainer_edit) {
        pr = super::state::allow_maintainers(rt, &slug, pr, allow, &mut rest).await?;
    }
    let nobody = Reviewers::default();
    let view = support::Reach::of(globals).in_repo("pr view", &slug).operand(&number);
    pr = reviewers::write(at, pr, (&reviewers, &nobody), view, &mut rest).await?;
    Ok(Some((pr, slug, rest)))
}

/// What was asked for that no push option carries: `the labels and the milestone`, and the flags of
/// `pr edit` that set it. `None` when there is nothing.
fn agit_leftovers(args: &Args) -> Option<(String, Vec<(&'static str, String)>)> {
    let each = |flag: &'static str, values: Vec<String>| {
        values.into_iter().map(move |value| (flag, value)).collect::<Vec<_>>()
    };
    let users = args.assignee.iter().map(ToString::to_string).collect();
    let left: Vec<_> = [
        ("the assignees", each("--add-assignee", users)),
        ("the labels", each("--add-label", args.label.clone())),
        ("the milestone", each("--milestone", args.milestone.iter().cloned().collect())),
        ("the due date", {
            each("--deadline", args.deadline.iter().map(ToString::to_string).collect())
        }),
    ]
    .into_iter()
    .filter(|(_, flags)| !flags.is_empty())
    .collect();
    let named: Vec<&str> = left.iter().map(|(name, _)| *name).collect();
    let flags = left.into_iter().flat_map(|(_, flags)| flags).collect();
    (!named.is_empty()).then(|| (named.join(" and "), flags))
}

/// One run of the command, with what it knows once its base branch is known.
struct Opening<'a> {
    rt: &'a Runtime,
    api: &'a Api,
    args: &'a Args,
    slug: &'a RepoSlug,
    base: &'a str,
    /// The branch it is from; `None` over AGit, which pushes what is checked out.
    head: Option<&'a str>,
}

/// How the pull request is opened: everything but its title and body, looked up and checked.
enum Route {
    /// A request naming the branches, assignees, labels and milestone.
    Branch(Box<CreatePullRequestOption>),
    /// A push to the magic ref.
    Agit { remote: String, to: AgitRef, topic: String },
}

/// The pull request [`Opening::open`] opened, and who is to review it.
struct Opened {
    pr: PullRequest,
    reviewers: Reviewers,
    links: Links,
    unread: Option<Unread>,
}

/// An AGit push went through and the pull request it opened could not be read back, so that the
/// `pr` beside this is an empty one.
struct Unread {
    /// Its number, where git's output named it.
    number: Option<i64>,
}

impl Opening<'_> {
    /// Look up what the flags name, let the user write the text, and open the pull request.
    ///
    /// The order matters: whatever can fail without the text fails before the editor opens, and
    /// the text is saved the moment the editor closes, before anything else can fail.
    async fn open(&self, mut draft: Draft, recovery: &mut Recovery<'_>) -> Result<Opened> {
        let args = self.args;
        // A team that cannot review is refused, and `@me` looked up, before anything is sent.
        let who: Vec<_> = args.reviewer.iter().collect();
        reviewers::check(self.api, self.slug, &who).await?;
        let reviewers = Reviewers::resolve(self.api, &args.reviewer).await?;
        // Forgejo refuses the author too, once the pull request is open. A token that may not read
        // whose it is leaves that to Forgejo.
        if reviewers.has_users()
            && let Ok(author) = crate::args::user::me(self.api).await
        {
            reviewers.without_author(&author)?;
        }
        let links = Links::find(self.api, self.slug, None, args.links.links()?).await?;
        let route = match self.head {
            None => self.agit_route()?,
            Some(head) => self.branch_route(head).await?,
        };
        if args.body.editor {
            draft.edit(self.rt, args)?;
            recovery.save(&draft);
            draft.ensure_title(self.rt)?;
            recovery.save(&draft);
        }
        if args.draft {
            draft.title = common::add_wip(&draft.title);
        }
        let (pr, unread) = match route {
            Route::Branch(body) => {
                let body = CreatePullRequestOption {
                    title: Some(draft.title),
                    body: Some(draft.body),
                    ..*body
                };
                let api = self.api.repo();
                (api.create_pull_request(&self.slug.owner, &self.slug.name, &body).await?, None)
            }
            Route::Agit { remote, to, topic } => self.agit(&draft, &remote, to, &topic).await?,
        };
        support::interact::delivered();
        Ok(Opened { pr, reviewers, links, unread })
    }
}

/// The recovery file of one run: written before anything is sent, so that no failure costs the
/// text, and removed once the pull request is open.
struct Recovery<'a> {
    rt: &'a Runtime,
    slug: &'a RepoSlug,
    path: Option<PathBuf>,
}

impl<'a> Recovery<'a> {
    fn new(rt: &'a Runtime, slug: &'a RepoSlug) -> Self {
        Self { rt, slug, path: None }
    }

    /// Save `draft`, unless there is nothing in it. A dry run sends nothing and so has nothing
    /// to lose; a failure to save is not fatal.
    fn save(&mut self, draft: &Draft) {
        let blank = draft.title.trim().is_empty() && draft.body.trim().is_empty();
        if blank || crate::session::dry_run().is_some() {
            return;
        }
        if let Some(path) = draft.save(self.rt, self.slug) {
            self.path = Some(path);
            support::interact::delivered();
        }
    }

    /// Say where the text is and that `retry` sends it, for the run that ends with `e`.
    fn offer(&self, e: Error, retry: &str) -> Error {
        let kept = self.path.as_ref().filter(|_| !forgejo_core::dry_run::withheld(&e));
        let Some(path) = kept else { return e };
        let saved = format!("your title and body were saved ({})", path.display());
        support::say_kept(e, |arrival| match arrival {
            None => format!("{saved}; retry with `{retry}`"),
            Some(arrival) => {
                format!("the pull request {arrival}; {saved}, and `{retry}` sends them")
            }
        })
    }

    fn discard(self) {
        if let Some(path) = self.path {
            let _ = std::fs::remove_file(path);
        }
    }
}

// -------------------------------------------------------------------------------- title and body

/// What the pull request will say.
#[derive(Debug, Default, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Draft {
    pub title: String,
    pub body: String,
}

impl Draft {
    /// The title and body from every source but the user's hands, in precedence order.
    ///
    /// `--recover` first because it is a replay of a previous decision; then `--fill`; then the
    /// explicit flags. [`Draft::edit`] comes after them, because the editor's *first line is the
    /// title* and that has to be able to override a `--fill`ed one; and a prompt is last.
    fn from_flags(
        rt: &Runtime,
        args: &Args,
        slug: &RepoSlug,
        base: &str,
        remote: Option<&str>,
        server_base: Option<&str>,
    ) -> Result<Self> {
        let mut draft = if args.recover { load(rt, slug)? } else { Self::default() };

        if args.fills() {
            let range = fill_range(rt.git(), base, remote, server_base)?;
            let filled = fill(rt.git(), args, &range.revs)?;
            // Said out loud, so a fill that swept up commits the branch never had is visible
            // before it becomes a merge commit's title.
            let n = filled.commits;
            support::note(
                rt.term(),
                &format!(
                    "--fill: {n} commit{} in {}..HEAD, title {:?}",
                    if n == 1 { "" } else { "s" },
                    range.label,
                    filled.draft.title
                ),
            );
            let filled = filled.draft;
            if draft.title.is_empty() {
                draft.title = filled.title;
            }
            if draft.body.is_empty() {
                draft.body = filled.body;
            }
        }

        if !args.body.editor
            && let Some(body) = args.body.resolve(rt, "")?.body
        {
            draft.body = body;
        }
        if let Some(title) = &args.title {
            draft.title = title.clone();
        }
        Ok(draft)
    }

    /// Open the editor on the draft.
    fn edit(&mut self, rt: &Runtime, args: &Args) -> Result<()> {
        // The first line of the buffer is the title, so a title there already goes on it: left
        // out, the first line of the body would take its place.
        let seed = match self.title.is_empty() {
            true => self.body.clone(),
            false => support::editor_seed(&self.title, &self.body),
        };
        let supplied = args.body.resolve(rt, &seed)?;
        self.body = supplied.body.unwrap_or_default();
        // The explicit flag wins over everything, including the editor's first line: somebody who
        // passed both said the quiet part out loud.
        self.title = args.title.clone().or(supplied.title).unwrap_or_default();
        Ok(())
    }

    /// Refuse a draft with no title, asking for one first where a prompt is allowed.
    fn ensure_title(&mut self, rt: &Runtime) -> Result<()> {
        if !self.title.trim().is_empty() {
            return Ok(());
        }
        if !support::can_prompt(rt) {
            return Err(support::missing(
                "--title (or -f/--fill, or -e/--editor)",
                "a pull request title",
            ));
        }
        self.title =
            support::interact::ask(support::interact::Needed::Flag("--title"), "Title", None)?;
        if self.title.trim().is_empty() {
            return Err(support::interact::cancelled());
        }
        Ok(())
    }

    /// Write the recovery file, returning where it went. Failure is not fatal.
    fn save(&self, rt: &Runtime, slug: &RepoSlug) -> Option<PathBuf> {
        let path = recovery_path(rt, slug);
        support::drafts::save(support::fs::Target::Replace(&path), rt.host(), slug, self)
    }
}

/// One recovery file per repository, so two half-finished pull requests do not overwrite each
/// other.
fn recovery_path(rt: &Runtime, slug: &RepoSlug) -> PathBuf {
    rt.config().dir().join("recover").join(support::drafts::file_name("pr-create", rt.host(), slug))
}

/// Where fjo 0.3 kept it: under a name two repositories may share, and none for the instance.
fn older_recovery_path(rt: &Runtime, slug: &RepoSlug) -> PathBuf {
    let safe: String =
        slug.to_string().chars().map(|c| if c.is_alphanumeric() { c } else { '-' }).collect();
    rt.config().dir().join("recover").join(format!("pr-create-{safe}.json"))
}

fn load(rt: &Runtime, slug: &RepoSlug) -> Result<Draft> {
    let path = recovery_path(rt, slug);
    if !path.exists() {
        let e = usage(format!("--recover found nothing saved for {slug} at {}", path.display()));
        let old = older_recovery_path(rt, slug);
        return Err(if old.exists() {
            e.with_hint(format!(
                "an older fjo saved a draft at {}. It does not say which repository or instance \
                 it is for, so it is not used: read it, and pass what is yours with --title and \
                 --body",
                old.display()
            ))
        } else {
            e
        });
    }
    support::drafts::load(&path, rt.host(), slug)
}

/// The command that opens the pull request `args` asked for from the saved title and body: with
/// every flag that says something else about it, which the file does not hold. `head` is the branch
/// it was to be from, named because the command may be run elsewhere or on another branch, and
/// `None` for one over AGit.
fn replay(args: &Args, head: Option<&str>) -> String {
    let mut words = "pr create --recover".to_owned();
    for (flag, set) in [
        ("--draft", args.draft),
        ("--maintainer-edit", args.maintainer_edit),
        ("--no-maintainer-edit", args.no_maintainer_edit),
        ("--agit", args.agit),
        ("--force-push", args.force_push),
    ] {
        if set {
            words.push_str(&format!(" {flag}"));
        }
    }
    let users = |users: &[UserArg]| users.iter().map(ToString::to_string).collect::<Vec<_>>();
    let numbers = |ns: &[IssueIndex]| ns.iter().map(ToString::to_string).collect::<Vec<_>>();
    let one = |value: &Option<String>| value.iter().cloned().collect::<Vec<_>>();
    for (flag, values) in [
        ("--base", one(&args.base)),
        ("--head", head.map(str::to_owned).into_iter().collect()),
        ("--topic", one(&args.topic)),
        ("--remote", one(&args.remote)),
        ("--milestone", one(&args.milestone)),
        ("--deadline", args.deadline.iter().map(DueDay::to_string).collect()),
        ("--blocked-by", numbers(&args.links.blocked_by)),
        ("--blocks", numbers(&args.links.blocks)),
        ("--project", one(&args.project)),
        ("--label", args.label.clone()),
        ("--assignee", users(&args.assignee)),
        ("--reviewer", args.reviewer.iter().map(ToString::to_string).collect()),
    ] {
        for value in values {
            let value = forgejo_core::http::redact::name(&value).into_owned();
            // With an `=`, so that a value starting with a dash is not read as a flag.
            words.push_str(&format!(" {flag}={}", shell_word(&value)));
        }
    }
    words
}

/// `--fill`, `--fill-first`, `--fill-verbose`: a title and body from the commits on this branch.
///
/// One commit means the title is its subject and the body its message — which is what everybody
/// means by "just use my commit". Several commits mean the subjects become a list, because gluing
/// four commit messages together produces something no human would have written; `--fill-verbose`
/// asks for just that, oldest first.
fn fill(git: &dyn GitCtx, args: &Args, range: &str) -> Result<Filled> {
    // Counted and chosen from the same records: the commits with a subject.
    let records = git.commit_records(range)?;
    let with_subject: Vec<_> = records.iter().filter(|m| !m.subject.is_empty()).collect();
    let commits = with_subject.len();
    let first = with_subject.first().ok_or_else(|| empty_range(range))?;
    let title = first.subject.clone();
    if args.fill_first || commits == 1 {
        return Ok(Filled { draft: Draft { title, body: first.body.clone() }, commits });
    }
    if args.fill_verbose {
        let whole = with_subject.iter().map(|m| match m.body.trim_end() {
            "" => m.subject.clone(),
            body => format!("{}\n\n{body}", m.subject),
        });
        let body = whole.collect::<Vec<_>>().join("\n\n") + "\n";
        return Ok(Filled { draft: Draft { title, body }, commits });
    }
    let body =
        with_subject.iter().map(|m| format!("* {}", m.subject)).collect::<Vec<_>>().join("\n")
            + "\n";
    Ok(Filled { draft: Draft { title, body }, commits })
}

/// What [`fill`] produced, and from how many commits.
struct Filled {
    draft: Draft,
    commits: usize,
}

fn empty_range(range: &str) -> Error {
    usage(format!("no commits in {range} to use for --fill. Add a commit or pass --title."))
}

/// The revision range `--fill` reads: everything on HEAD that the base does not have.
#[derive(Debug, PartialEq, Eq)]
struct FillRange {
    /// What git is asked for: `<base>..HEAD`.
    revs: String,
    /// The same base, as a person would name it.
    label: String,
}

/// Where [`FillRange`] starts.
///
/// With the server's base commit known — the normal case — the range starts **there**, because
/// that is what the server will compare against. A remote-tracking ref is only a cache of it,
/// and a stale one used to put every commit it was missing into the title and body (gea#2,
/// fjo#30). If that commit is not in this checkout, the base is fetched once (and that is said
/// on stderr); if it still is not here, `--fill` refuses rather than guess.
///
/// Without it, `<remote>/<base>` and then a local `<base>` — the old order, kept for the case
/// the server did not report a commit.
fn fill_range(
    git: &dyn GitCtx,
    base: &str,
    remote: Option<&str>,
    server: Option<&str>,
) -> Result<FillRange> {
    if let Some(sha) = server {
        let short = &sha[..sha.len().min(10)];
        // `^{commit}`, not the bare SHA: `rev-parse --verify` accepts any 40 hex digits without
        // looking the object up, so the bare form would always say yes.
        let commit = format!("{sha}^{{commit}}");
        let found = FillRange { revs: format!("{sha}..HEAD"), label: format!("{base}@{short}") };
        if git.rev_exists(&commit)? {
            return Ok(found);
        }
        if let Some(remote) = remote {
            support::warn(&format!(
                "--fill: {base} is at {short} on the server and this checkout does not have it; \
                 fetching {base} from {remote}"
            ));
            let fetch = FetchSpec::new(remote)
                .with_refspec(Refspec::new(format!("refs/heads/{base}"))?)
                .quiet();
            if git.fetch(&fetch).is_ok() && git.rev_exists(&commit)? {
                return Ok(found);
            }
        }
        return Err(usage(format!(
            "--fill needs {base} as the server has it ({short}) to know which commits are new, \
             and this checkout does not have that commit; fetch {base}, or pass --title"
        )));
    }

    let mut tried = Vec::new();
    if let Some(remote) = remote {
        tried.push(format!("{remote}/{base}"));
    }
    tried.push(base.to_owned());
    for candidate in &tried {
        if git.rev_exists(candidate)? {
            return Ok(FillRange { revs: format!("{candidate}..HEAD"), label: candidate.clone() });
        }
    }
    Err(usage(format!(
        "--fill needs to know which commits are new, and none of {} exists in this checkout; \
         fetch the base branch, or pass --title",
        tried.join(", ")
    )))
}

// ------------------------------------------------------------------------------- the classic path

impl Opening<'_> {
    /// The request for a pull request between two branches, but for its title and body.
    async fn branch_route(&self, head: &str) -> Result<Route> {
        let args = self.args;
        let due = match args.deadline {
            None => None,
            Some(due) => Some(due.on_server(offset_of(self.api, self.slug, None).await)),
        };
        let mut body = CreatePullRequestOption {
            base: Some(self.base.to_owned()),
            head: Some(head.to_owned()),
            due_date: due.map(DueDay::instant),
            ..CreatePullRequestOption::default()
        };
        // Three read-only lookups that depend on nothing but the command line, so they run at the
        // same time instead of back to back.
        //
        // `join!` with a fixed unwrap order rather than `try_join!`, and that is a correctness
        // choice, not a stylistic one: `try_join!` returns the first error to *occur*, so
        // `-a nobody -l nope` would report a different problem depending on which response the
        // network delivered first. Unwrapped in the order the requests used to be made in, the
        // command reports exactly what it always reported.
        let resolve_assignees = resolve_users(self.api, &args.assignee);
        let resolve_labels = support::resolve::labels_to_set(self.api, self.slug, &args.label);
        let resolve_milestone = async {
            match &args.milestone {
                Some(title) => {
                    support::resolve::milestone_id(self.api, self.slug, title, IdFallback::Accept)
                        .await
                        .map(Some)
                }
                None => Ok(None),
            }
        };
        let resolved = futures::join!(resolve_assignees, resolve_labels, resolve_milestone);
        body.assignees = Some(resolved.0?);
        body.labels = Some(resolved.1?.into_iter().map(LabelId::get).collect());
        if let Some(id) = resolved.2? {
            body.milestone = Some(id.get());
        }

        Ok(Route::Branch(Box::new(body)))
    }
}

/// The head branch, as the API wants it.
///
/// Plain `branch` for a pull request inside one repository. `owner:branch` when the branch lives in
/// a *fork* — which is the normal contributor shape, and the one Forgejo cannot infer, because the
/// request is made against the base repository and there may be many forks with that branch name.
///
/// The branch checked out here is one of the repository's only in a checkout of it.
fn head_for(rt: &Runtime, repo: &RepoContext, args: &Args) -> Result<String> {
    if let Some(head) = &args.head {
        return Ok(head.clone());
    }
    support::resolve::current_branch_of(rt.git(), repo, "-H/--head")
}

// ------------------------------------------------------------------------------------------ AGit

impl Opening<'_> {
    /// Where an AGit push goes: checked before the text is written, since none of it needs the
    /// text.
    fn agit_route(&self) -> Result<Route> {
        let topic = topic_for(self.rt, self.args)?;
        let named = self.args.remote.clone();
        let remote = named.or(crate::cmd::repo::push_remote_for(self.rt, self.slug)?);
        let remote = remote.ok_or_else(|| {
            usage(format!(
                "an AGit pull request is created by pushing, and no git remote in this checkout \
                 pushes to {}; add one, or pass --remote",
                self.slug
            ))
        })?;
        crate::cmd::repo::say_where_else_it_pushes(
            self.rt.git(),
            self.rt.host(),
            &remote,
            self.slug,
        )?;
        // Now, and not once it is pushed: whoever tries it out, or whose push fails, is to know.
        if let Some((what, _)) = agit_leftovers(self.args) {
            support::warn(&format!(
                "a push carries the title and the description alone, so the pull request is opened \
                 without {what}"
            ));
        }
        Ok(Route::Agit { remote, to: AgitRef::new(self.base, &topic)?, topic })
    }

    async fn agit(
        &self,
        draft: &Draft,
        remote: &str,
        to: AgitRef,
        topic: &str,
    ) -> Result<(PullRequest, Option<Unread>)> {
        let Self { rt, args, slug, base, .. } = *self;
        // The refspec, the push options and the three rules above all live in
        // `forgejo_core::context::git::agit`, so the shape of an AGit push is described in one place
        // and a test can assert on the argv rather than on a real server's answer.
        let push = AgitPush::new(remote, to)
            .with_title(&draft.title)
            .with_body(&draft.body)
            .forced(args.force_push);

        // Under `--dry-run` the push below is withheld by `rt.git()` and reported with the rest.
        let argv = render_argv(&push.to_push_spec().argv());
        rt.trace(&format!("agit: git {argv}"));
        let outcome = rt.git().push_agit(&push)?;
        // Relayed verbatim on success. Forgejo's answer to an accepted AGit push — the pull request
        // URL, the "Processed 1 references" line — arrives on git's stderr as `remote:` lines, and a
        // wrapper that swallowed them would be the `tea` bug in a new place. A *refusal* is relayed
        // too, but through the error `push_agit` returns rather than ahead of it, so that its text is
        // redacted first — see "Where a refusal is printed" in the module docs.
        if !outcome.stderr.trim().is_empty() {
            // Verbatim: `warn` supplies the newline git's own output already ends with.
            support::warn(outcome.stderr.strip_suffix('\n').unwrap_or(&outcome.stderr));
        }

        // Everything past this point is a READ, and the write already succeeded. Nothing here may
        // fail the command.
        //
        // `locate` used to be `?`, so any error reading the pull request back — a 401, a decode, a
        // dropped connection — exited non-zero for a push the server had already accepted. Measured
        // with an invalid API token against a live Forgejo (git auth is separate, so the push still
        // lands): exit 4, "refused your token", and the caller above then printing "your title and
        // body were saved; re-run with --recover" — inviting a retry of work that was done. The
        // pull request URL is in git's own output three lines further up.
        //
        // This is the bug the AGit integration test's `#[ignore]` was originally about: a null
        // `merge_commit_sha` failed the decode of a pull request that had just been created
        // successfully. That was fixed in the decoder, and the same shape reappeared one call
        // further out, where every other possible error reaches it too. Fixing the decoder fixed one
        // error; this fixes the position.
        let unread = Some(Unread { number: outcome.pull_index });
        // What was pushed is `HEAD:refs/for/…`, and nothing has moved it since.
        let pushed = || support::resolve::local_head(rt.git());
        match locate(&support::api(rt), slug, outcome.pull_index, (base, topic), pushed).await {
            Ok(Some(pr)) => Ok((pr, None)),
            // The push succeeded, so the pull request exists; we just could not identify which one.
            // Reporting that honestly beats failing a command that did what it was asked.
            Ok(None) => {
                support::warn("pushed; could not identify the pull request the server created");
                Ok((PullRequest::default(), unread))
            }
            // Distinct from the case above and worth its own words: there we could not work out
            // WHICH pull request, here we know which and could not read it. Neither fails.
            Err(e) => {
                support::warn(&match outcome.pull_index {
                    Some(n) => format!(
                        "push succeeded and pull request #{n} was created, but fetching it failed. No result on stdout: {e}"
                    ),
                    None => format!(
                        "push succeeded and the pull request exists, but fetching it failed. No result on stdout: {e}"
                    ),
                });
                Ok((PullRequest::default(), unread))
            }
        }
    }
}

/// An argv rendered for a human to read, which is all `--debug` needs.
///
/// Not shell-quoted: nothing here is ever run through a shell, and quoting it would suggest the
/// line could be pasted into one.
fn render_argv(argv: &[std::ffi::OsString]) -> String {
    argv.iter().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>().join(" ")
}

/// The topic: `--topic`, or the current branch's name.
///
/// The branch name is a deliberate default rather than a convenience. Pushing the *same* topic again
/// updates the same pull request and a different topic opens a second one, so the default has to be
/// stable across invocations — a branch name is, a timestamp or a random word would not be.
fn topic_for(rt: &Runtime, args: &Args) -> Result<String> {
    if let Some(topic) = &args.topic {
        let topic = topic.trim();
        if topic.is_empty() {
            return Err(usage(
                "an AGit topic cannot be empty: Forgejo refuses refs/for/<base> with no topic"
                    .to_owned(),
            ));
        }
        return Ok(topic.to_owned());
    }
    support::resolve::current_branch(rt.git(), "--topic").map_err(|e| {
        e.with_hint(
            "an AGit pull request is named by its topic, which is the branch name unless --topic \
             says otherwise; use the same topic again to update the pull request",
        )
    })
}

/// Find the pull request an AGit push created.
///
/// The server tells us: it prints the URL as a `remote:` line, which
/// [`forgejo_core::context::git::agit::pull_index`] reads back — far more reliable than guessing
/// from a listing. That is the fallback for an instance whose message differs from the one we
/// know: the one meant is at the commit that was `pushed`, and its label is the topic with the
/// user's name before it. None is meant when two are.
async fn locate(
    api: &Api,
    slug: &RepoSlug,
    reported: Option<i64>,
    (base, topic): (&str, &str),
    pushed: impl FnOnce() -> Option<CommitSha>,
) -> Result<Option<PullRequest>> {
    if let Some(index) = reported {
        return api.repo().get_pull_request(&slug.owner, &slug.name, index).await.map(Some);
    }
    let Some(pushed) = pushed() else { return Ok(None) };
    // The push was the latest change to it, new or not.
    let query = forgejo_client::query::RepoListPullRequestsQuery::default()
        .with_state(StateFilter::Open.as_query())
        .with_base(base)
        .with_sort("recentupdate");
    let listed: Vec<PullRequest> = api
        .repo()
        .list_pull_requests(&slug.owner, &slug.name, &query)
        .take(50)
        .try_collect()
        .await?;
    // An instance too old to know the filter lists those into every branch.
    let into_base = |pr: &PullRequest| pr.base.as_ref().is_some_and(|b| b.r#ref == base);
    let at_pushed = |pr: &PullRequest| {
        pr.head.as_ref().is_some_and(|h| {
            // `alice/topic`, or the topic alone where it starts with `alice/` itself.
            let before = h.label.strip_suffix(topic);
            h.sha.eq_ignore_ascii_case(pushed.as_str())
                && before.is_some_and(|user| user.is_empty() || user.ends_with('/'))
        })
    };
    let mut meant = listed
        .into_iter()
        .filter(|pr| super::common::is_agit(pr) && into_base(pr) && at_pushed(pr));
    Ok(meant.next().filter(|_| meant.next().is_none()))
}

// ------------------------------------------------------------------------------------------- misc

fn open_compare(rt: &Runtime, slug: &RepoSlug, base: &str, head: &str) -> Result<()> {
    let url = compare_url(support::WebUrl::root(rt), slug, base, head)?;
    support::Interact::of(rt).open(&url)
}

/// The compare page of `base...head`. `path`, not `segment`: the page wants a branch's `/` as
/// it is; encoded as a path, so a `..` in a branch typed on the command line cannot climb out
/// of the page.
fn compare_url(
    root: support::WebUrl,
    slug: &RepoSlug,
    base: &str,
    head: &str,
) -> Result<support::WebUrl> {
    let tail = format!("compare/{base}...{head}");
    Ok(root.repo(slug)?.path(&forgejo_core::http::encode::path_like(&tail)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A branch typed on the command line reaches the compare page as it is, `/` and all; one
    /// with a `..` segment would climb out of the page and is refused.
    #[test]
    fn the_compare_page_keeps_a_branchs_slash_and_refuses_a_climb() {
        let root = || support::WebUrl::from_server("https://h.example");
        let slug = RepoSlug::new("o", "r");
        let url = compare_url(root(), &slug, "main", "feat/x").unwrap();
        assert_eq!(url.as_str(), "https://h.example/o/r/compare/main...feat/x");
        let e = compare_url(root(), &slug, "main", "feat/../../../admin").unwrap_err();
        assert_eq!(e.exit_code(), 2, "{e}");
    }
    use forgejo_core::context::git::{FakeGit, GitOutput, agit};

    /// Bug this prevents: an AGit pull request for the repository pushed to the fork that `origin`
    /// pushes to.
    #[test]
    fn an_agit_push_needs_a_remote_that_pushes_to_the_repository() {
        let git = || {
            let (base, fork) = ("https://forge.test/o/r.git", "https://forge.test/me/r.git");
            FakeGit::repo().with_branch("topic").with_split_remote("origin", base, fork)
        };
        let argv = ["pr", "create", "--agit", "-R", "o/r", "-Bmain", "--title=T", "--body=B"];
        let fake = std::sync::Arc::new(crate::cmd::support::testing::transport());
        let e = crate::cmd::support::testing::run_argv(&argv, fake, git).unwrap_err();
        assert!(e.to_string().contains("no git remote in this checkout pushes to o/r"), "{e}");
    }

    /// Bug this prevents: a retry that opens another pull request than the one that failed,
    /// because a flag was left out of it or its value was read as something else.
    #[test]
    fn the_retry_says_everything_the_saved_draft_does_not() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let retry = |argv: &[&str], head: Option<&str>| {
            let argv = ["fjo", "--title", "t"].iter().chain(argv);
            replay(&<Harness as clap::Parser>::parse_from(argv).args, head)
        };
        assert_eq!(
            retry(
                &[
                    "-B",
                    "main",
                    "-m",
                    "v1 beta",
                    "-l",
                    "bug",
                    "--label=-x",
                    "-a",
                    "@me",
                    "-r",
                    "alice",
                    "-r",
                    "bob",
                    "--remote",
                    "up",
                ],
                Some("fix&it")
            ),
            "pr create --recover --base=main --head='fix&it' --remote=up --milestone='v1 beta' \
             --label=bug --label=-x --assignee=@me --reviewer=alice --reviewer=bob"
        );
        assert_eq!(
            retry(&["--agit", "--force-push", "--topic", "parser", "--remote", "up"], None),
            "pr create --recover --agit --force-push --topic=parser --remote=up"
        );
    }

    /// `locate` asks for the number the *push* reported, and this is the behaviour it depends on:
    /// the pull request URL wins over the compare URL Forgejo prints before it. Reading the first
    /// match would fetch pull request 0.
    #[test]
    fn the_pull_request_number_is_read_out_of_gits_output() {
        let output = "remote: \n\
             remote: Create a new pull request for 'main':\n\
             remote:   http://localhost:3000/me/proj/compare/main...me/topic\n\
             remote: \n\
             remote: Processed 1 references in total\n\
             remote: http://localhost:3000/me/proj/pulls/7\n";
        assert_eq!(agit::pull_index(output), Some(7));
        assert_eq!(agit::pull_index("remote: https://x/o/r/pull/3."), Some(3));
        assert_eq!(agit::pull_index("nothing here"), None);
    }

    /// The argv an AGit push produces, asserted against a fake rather than a server. The refspec
    /// *is* the protocol: `refs/for/<base>/<topic>` with the title and description as push
    /// options, and `--force` when the history was amended.
    #[test]
    fn an_agit_push_is_a_push_to_the_magic_ref_with_the_title_as_a_push_option() {
        let git = FakeGit::repo();
        let push = AgitPush::new("origin", AgitRef::new("main", "fix-parser").unwrap())
            .with_title("Fix the parser")
            .with_body("Fixes #12")
            .forced(true);
        git.push_agit(&push).expect("the fake accepts the push");
        assert_eq!(
            git.command_lines(),
            [
                "push --force origin HEAD:refs/for/main/fix-parser -o title=Fix the parser -o description=Fixes #12"
            ]
        );
    }

    /// Bug this prevents: a refusal reaching the user as "push failed" with the server's reason —
    /// and the `--force-push` remedy — dropped. It arrives inside the error rather than on stderr
    /// ahead of it, so that `forgejo-core` can redact a credential embedded in the remote URL.
    ///
    /// Asserted on the **variant** and on what `error::render` makes of it, not on
    /// `Display`. `push_agit` now returns `ErrorKind::AgitRefused { refspec, remedy, stderr }`
    /// rather than a pre-formatted `Usage` string, so `to_string()` is only the headline and the
    /// advice lives where every other error's advice lives. That is the point of the variant:
    /// the remedy is classified once, from the scrubbed stderr, and the two can never disagree.
    #[test]
    fn a_refused_agit_push_carries_both_the_advice_and_gits_own_words() {
        use forgejo_core::error::{AgitRemedy, ErrorKind, render};

        let git = FakeGit::repo().with_response(GitOutput::failure(
            1,
            "! [remote rejected] HEAD -> refs/for/main/t (non-fast-forward)",
        ));
        let push = AgitPush::new("origin", AgitRef::new("main", "t").unwrap()).with_title("x");
        let err = git.push_agit(&push).unwrap_err();

        let ErrorKind::AgitRefused { refspec, remedy, stderr } = &*err.kind else {
            panic!("a refused AGit push must be AgitRefused, not {:?}", err.kind())
        };
        assert_eq!(refspec, "HEAD:refs/for/main/t");
        assert_eq!(*remedy, AgitRemedy::ForcePush);
        assert!(stderr.contains("non-fast-forward"), "the server's own words: {stderr}");

        // ...and the rendered diagnostic still names this command's own flag, which is the
        // contract between the two crates.
        let shown = render::render(&err, render::Color::Never);
        assert!(shown.contains("--force-push"), "{shown}");
        assert!(shown.contains("non-fast-forward"), "{shown}");
    }

    /// Bug this prevents: where the push names no pull request, any with the topic somewhere in its
    /// label taken for it: `fix` found `bob/fix-parser`, and `7` or `head` a `refs/pull/7/head`.
    #[tokio::test]
    async fn an_agit_pull_request_is_found_by_its_topic_and_commit() {
        use crate::cmd::support::testing;
        const PUSHED: &str = "1111111111111111111111111111111111111111";
        const OTHER: &str = "2222222222222222222222222222222222222222";
        let pull = |n: i64, flow: i64, label: &str, sha: &str, base: &str| {
            format!(
                r#"{{"number":{n},"state":"open","flow":{flow},"head":{{"ref":"refs/pull/{n}/head","label":"{label}","sha":"{sha}"}},"base":{{"ref":"{base}"}}}}"#
            )
        };
        let others = [
            pull(7, 1, "bob/fix", OTHER, "main"),
            pull(8, 0, "fix", PUSHED, "main"),
            pull(9, 1, "alice/fix", PUSHED, "dev"),
            pull(10, 1, "alice/fix-parser", PUSHED, "main"),
            pull(11, 1, "alice/hotfix", PUSHED, "main"),
        ];
        let one = || pull(5, 1, "alice/fix", PUSHED, "main");
        for (more, topic, found) in [
            (vec![], "fix", None),
            (vec![], "7", None),
            (vec![], "head", None),
            (vec![one()], "fix", Some(5)),
            (vec![one()], "alice/fix", Some(5)),
            (vec![one(), pull(6, 1, "bob/fix", PUSHED, "main")], "fix", None),
        ] {
            let listed = [others.to_vec(), more].concat().join(",");
            let listed = testing::one_page(&format!("[{listed}]"));
            let fake = testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/pulls", listed);
            let api = testing::api(std::sync::Arc::new(fake));
            let pushed = || PUSHED.parse().ok();
            let slug = RepoSlug::new("o", "r");
            let pr = locate(&api, &slug, None, ("main", topic), pushed).await.unwrap();
            assert_eq!(pr.map(|pr| pr.number.get()), found, "{topic}");
        }
    }

    /// Bug this prevents: `--agit -r bob` ending well with nobody asked, because the pull request
    /// the push opened could not be read back.
    #[test]
    fn reviews_an_unread_agit_pull_request_did_not_get_are_said() {
        use crate::cmd::support::testing;
        use forgejo_core::http::transport::Canned;
        fn pushed(said: &str) -> FakeGit {
            let pushed = GitOutput { stderr: said.to_owned(), ..GitOutput::success() };
            testing::checkout().with_response(pushed)
        }
        let created = || pushed("remote:   https://forge.test/o/r/pulls/12\n");
        let unnamed = || pushed("remote: done\n");
        let argv = "pr create --agit -B main --topic t --title T -b B -R o/r";
        let run = |git: fn() -> FakeGit, reviewers: &str| {
            let gone = Canned::json(502, "{}");
            let fake = testing::on(testing::transport(), "GET", "/api/v1/repos/o/r/pulls/12", gone);
            let argv = format!("{argv}{reviewers}");
            let argv: Vec<&str> = argv.split(' ').collect();
            testing::run_argv(&argv, std::sync::Arc::new(fake), git)
        };
        run(created, "").expect("the pull request is open, which is all that was asked");
        for (git, number) in [(created as fn() -> FakeGit, "12"), (unnamed, "NUMBER")] {
            let e = run(git, " -r bob").expect_err("nobody was asked for a review");
            assert_eq!(e.exit_code(), 1, "{e:?}");
            let said =
                forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
            let command = format!("fjo pr edit {number} --host forge.test -R o/r");
            assert!(said.contains(&format!("{command} --add-reviewer bob")), "{said}");
        }
    }

    /// Bug this prevents: what a push leaves out of the pull request said only once it was open, and
    /// not at all by a dry run or when the push failed.
    #[test]
    fn what_an_agit_push_leaves_out_is_said_before_it() {
        use crate::cmd::support::testing as t;
        let run = |git: fn() -> FakeGit, more: &str| {
            let argv = format!("pr create --agit -B main --topic t --title T -b B -R o/r{more}");
            let argv: Vec<&str> = argv.split(' ').collect();
            t::run_both(&argv, &std::sync::Arc::new(t::transport()), git)
        };
        let refused = || t::checkout().with_response(GitOutput::failure(1, "rejected"));
        let without = "is opened without the labels and the milestone";
        let failed = run(refused, " -l bug -m v1");
        assert!(failed.result.is_err() && failed.err.contains(without), "{}", failed.err);
        let dry = run(refused, " -l bug -m v1 --dry-run");
        assert!(dry.err.contains(without), "{}", dry.err);
        assert!(!run(refused, "").err.contains("without"));

        // Once there is a number, how to set them.
        let pushed = || {
            let said = "remote:   https://forge.test/o/r/pulls/12\n".to_owned();
            t::checkout().with_response(GitOutput { stderr: said, ..GitOutput::success() })
        };
        let made = run(pushed, " -l bug -m v1");
        made.result.expect("open");
        let edit = "pr edit 12 --host forge.test -R o/r --add-label bug --milestone v1`";
        assert!(made.err.contains(edit), "{}", made.err);
    }

    /// Bug this prevents: nothing on stdout for a pull request that is open, because its reviewer or
    /// a dependency was refused after it was made.
    #[test]
    fn a_pull_request_is_printed_when_a_later_step_fails() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let pr = r#"{"id":60,"number":6,"title":"T","html_url":"https://forge.test/o/r/pulls/6"}"#;
        for (flags, step) in [
            (["-r", "bob"], "ask bob to review"),
            (["--blocked-by", "7"], "record that #6 is blocked by #7"),
        ] {
            let no = || Canned::json(403, r#"{"message":"no"}"#);
            let at = "/api/v1/repos/o/r";
            let fake =
                t::on(t::transport(), "GET", at, Canned::json(200, r#"{"full_name":"o/r"}"#));
            let fake = t::on(fake, "GET", &format!("{at}/issues/7"), {
                Canned::json(200, r#"{"id":70,"number":7}"#)
            });
            let fake = t::on(fake, "GET", &format!("{at}/pulls"), t::one_page("[]"));
            let fake = t::on(fake, "POST", &format!("{at}/pulls"), Canned::json(201, pr));
            let fake = t::on(fake, "POST", &format!("{at}/pulls/6/requested_reviewers"), no());
            let fake = t::on(fake, "POST", &format!("{at}/issues/6/dependencies"), no());
            let argv =
                ["pr", "create", "-B", "main", "-H", "x", "--title", "T", "-b", "", "-R", "o/r"];
            let argv: Vec<&str> = argv.into_iter().chain(flags).collect();
            let said = t::run_both(&argv, &std::sync::Arc::new(fake), t::checkout);
            let e = said.result.expect_err("a step failed");
            let ErrorKind::PartlyDone { failed, .. } = e.kind() else { panic!("{e:?}") };
            assert_eq!(failed[0].0, step);
            assert_eq!(said.out, "https://forge.test/o/r/pulls/6\n", "{argv:?}");
        }
    }

    /// `--head` and `--agit` are contradictory: AGit has no head branch at all.
    #[test]
    fn agit_and_an_explicit_head_are_mutually_exclusive() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        assert!(
            <Harness as clap::Parser>::try_parse_from(["fjo", "--agit", "-H", "branch"]).is_err()
        );
        // ...and --topic/--force-push are meaningless without it.
        assert!(<Harness as clap::Parser>::try_parse_from(["fjo", "--topic", "t"]).is_err());
        assert!(<Harness as clap::Parser>::try_parse_from(["fjo", "--force-push"]).is_err());
    }

    /// A draft is a title prefix on Forgejo. If this stops holding, `--draft` silently creates a
    /// perfectly ordinary pull request.
    #[test]
    fn draft_is_expressed_as_a_title_prefix() {
        assert_eq!(common::add_wip("Add the thing"), "WIP: Add the thing");
        assert!(
            serde_json::to_value(CreatePullRequestOption::default())
                .expect("serialisable")
                .get("draft")
                .is_none(),
            "if CreatePullRequestOption gains a `draft` field, use it instead of the prefix"
        );
    }

    fn fill_args(extra: &[&str]) -> Args {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        let argv = ["fjo"].into_iter().chain(extra.iter().copied());
        <Harness as clap::Parser>::try_parse_from(argv).expect("valid flags").args
    }

    const SERVER: &str = "0123456789abcdef0123456789abcdef01234567";

    /// Bug this prevents (fjo#30, gea#2): `aaa/main` fetched once and 30 commits behind. The
    /// server's base commit is in the checkout (it arrived through `origin`), so the range starts
    /// there and the stale ref is never consulted.
    #[test]
    fn fill_starts_at_the_servers_base_commit_not_a_stale_remote_tracking_ref() {
        let git = FakeGit::repo().with_rev("aaa/main").with_rev(&format!("{SERVER}^{{commit}}"));
        let range = fill_range(&git, "main", Some("aaa"), Some(SERVER)).unwrap();
        assert_eq!(range.revs, format!("{SERVER}..HEAD"));
        assert!(git.action_starting_with(&["fetch"]).is_none(), "nothing to fetch");
    }

    /// The base advanced on the server and nothing here has seen it yet: fetch it once, then use it.
    #[test]
    fn fill_fetches_the_base_when_the_servers_commit_is_missing() {
        let git = FakeGit::repo().with_rev("origin/main");
        let err = fill_range(&git, "main", Some("origin"), Some(SERVER)).unwrap_err();
        // The fake's fetch cannot make the commit appear, so this is the refusal — and the
        // fetch was attempted first.
        assert!(
            matches!(err.kind(), forgejo_core::ErrorKind::Usage(m) if m.contains("pass --title")),
            "{err}"
        );
        let fetch = git.action_starting_with(&["fetch"]).expect("the base was fetched");
        assert!(fetch.line().ends_with("origin refs/heads/main"), "{}", fetch.line());
    }

    /// Without a server commit to anchor to, the old order stands: remote-tracking, then local.
    #[test]
    fn without_a_server_commit_the_remote_tracking_ref_is_used() {
        let git = FakeGit::repo().with_rev("origin/main").with_rev("main");
        let range = fill_range(&git, "main", Some("origin"), None).unwrap();
        assert_eq!(range.revs, "origin/main..HEAD");
    }

    /// End to end over the fake: a one-commit branch whose stale base ref sits 30 commits behind
    /// gets that one commit's subject as its title, not the oldest of 31.
    #[test]
    fn a_one_commit_branch_is_titled_by_its_commit_whatever_the_stale_ref_says() {
        let mut stale: Vec<(String, &str)> =
            (1..=30).map(|n| (format!("chore(deps): update thing {n}"), "")).collect();
        stale.push(("fix: the only commit".to_owned(), "the body"));
        let stale: Vec<(&str, &str)> = stale.iter().map(|(s, b)| (s.as_str(), *b)).collect();
        let git = FakeGit::repo()
            .with_rev("aaa/main")
            .with_rev(&format!("{SERVER}^{{commit}}"))
            .with_log("aaa/main..HEAD", &stale)
            .with_log(&format!("{SERVER}..HEAD"), &[("fix: the only commit", "the body")]);
        let range = fill_range(&git, "main", Some("aaa"), Some(SERVER)).unwrap();
        let filled = fill(&git, &fill_args(&["--fill"]), &range.revs).unwrap();
        assert_eq!(filled.commits, 1);
        assert_eq!(filled.draft.title, "fix: the only commit");
        assert_eq!(filled.draft.body, "the body");
    }

    #[test]
    fn each_fill_flag_takes_as_much_of_the_messages_as_it_says() {
        let log = [("feat: first", "why the first"), ("docs: second", ""), ("fix: third", "why")];
        let git = FakeGit::repo().with_log("main..HEAD", &log);
        let body = |flag: &str| {
            let filled = fill(&git, &fill_args(&[flag]), "main..HEAD").unwrap().draft;
            assert_eq!(filled.title, "feat: first", "{flag}");
            filled.body
        };
        assert_eq!(body("--fill"), "* feat: first\n* docs: second\n* fix: third\n");
        assert_eq!(body("--fill-first"), "why the first");
        assert_eq!(
            body("--fill-verbose"),
            "feat: first\n\nwhy the first\n\ndocs: second\n\nfix: third\n\nwhy\n"
        );
    }
}
