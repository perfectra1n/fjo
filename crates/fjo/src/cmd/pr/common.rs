//! Finding a pull request, and the words used to describe one.
//!
//! # How a pull request is named
//!
//! Every `fjo pr` verb takes the same optional selector, and it accepts four shapes because those
//! are the four things people have to hand:
//!
//! | you type | what happens |
//! | --- | --- |
//! | `42`, `#42` | that number |
//! | `https://…/pulls/42` | that number, in the repository the URL names |
//! | `my-branch` | the pull request whose head is that branch (a fork's as `owner:branch` too) |
//! | *nothing* | the pull request for the branch you are on |
//!
//! When several forks have a branch of that name, typing it does not say which pull request is
//! meant, and it is refused naming them. With nothing typed, the branch you are on is looked up as
//! a local branch: the pull request `fjo pr checkout` made it for, else the one whose head it is, and
//! a fork's only when the branch tracks it or is at its commit ([`super::record`]).
//!
//! The last one is the whole reason this group exists. `fjo pr merge` in a checkout, with no
//! argument, is the single most common thing anybody will type at this tool.
//!
//! # Drafts are a title prefix
//!
//! Forgejo has **no draft field and no `ready` endpoint**. A pull request is a draft when its title
//! starts with one of the instance's work-in-progress prefixes — `WIP:` or `[WIP]` by default,
//! configurable as `repository.pull-request.WORK_IN_PROGRESS_PREFIXES`. `PullRequest.draft` is
//! derived from the title by the server, and `--draft` and `fjo pr ready` are implemented by
//! editing the title. That is surprising enough to be worth stating once, here, rather than in five
//! places.

use forgejo_client::Api;
use forgejo_core::context::git::{GitCtx, LocalBranch};
use forgejo_core::error::Resource;
use forgejo_core::error::render::Command;
use forgejo_core::types::{CommitSha, RepoSlug};
use forgejo_core::{Error, ErrorKind, Result};
use forgejo_model::{PrBranchInfo, PullRequest};

use super::record::{self, Clone};
use crate::args::{MatchHead, PrRef, PrSelector, PrState, StateFilter};
use crate::cmd::support;
use crate::cmd::support::render::Blank;
use crate::cmd::support::resolve::{self, PrForBranch};
use crate::cmd::support::steps;
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::color::{paint, style_by_name};
use crate::runtime::Runtime;

/// Forgejo's default work-in-progress title prefixes.
///
/// Matched case-insensitively, and the instance may be configured with others; a title we do not
/// recognise simply is not treated as a draft, which is the safe direction — the server's own
/// `draft` flag is what the *display* uses, and this list only drives the two commands that have to
/// *write* a prefix.
pub const WIP_PREFIXES: &[&str] = &["WIP:", "[WIP]"];

/// How many pull requests to look at when matching a branch name.
///
/// Forgejo filters the listing by head branch. An instance too old for the filter ignores it, and
/// walking a collection of thousands there would make `fjo pr view` take a minute.
const BRANCH_SCAN: usize = 100;

/// A pull request, and the repository it belongs to.
///
/// The slug is carried alongside because a URL selector can name a *different* repository from the
/// resolved context, and every follow-up call needs the one the pull request actually lives in.
pub struct Found {
    pub slug: RepoSlug,
    pub pr: PullRequest,
}

impl Found {
    pub fn index(&self) -> i64 {
        self.pr.number.get()
    }

    /// `fjo <words>` in the repository the pull request is in, for a message: the caller adds
    /// what it is about. The repository is named always, since a URL may have named another
    /// than the checkout's.
    pub fn command(&self, words: &str) -> Command {
        support::command(words).with_repo(&self.slug)
    }

    /// `fjo pr view <number>` of it.
    pub fn view(&self) -> Command {
        self.command("pr view").operand(&self.pr.number.to_string())
    }
}

/// The branch `pr` is to be merged into; empty when the server names none.
pub fn base_ref(pr: &PullRequest) -> &str {
    pr.base.as_ref().map(|b| b.r#ref.as_str()).unwrap_or_default()
}

/// The commit the head of `pr` is at, when the server says.
pub fn head_sha(pr: &PullRequest) -> Option<String> {
    pr.head.as_ref().map(|h| h.sha.clone()).filter(|sha| !sha.is_empty())
}

/// `--match-head-commit`, if given, against `head`, the commit #`n` is or was at.
pub fn check_head(
    n: impl std::fmt::Display,
    wanted: Option<&MatchHead>,
    head: Option<&str>,
) -> Result<()> {
    let Some(wanted) = wanted else { return Ok(()) };
    let why = match head.and_then(|h| h.parse::<CommitSha>().ok()) {
        Some(head) if wanted.is(&head) => return Ok(()),
        Some(head) => format!("the head of #{n} is {}, not {wanted}", head.short()),
        None => format!("the head of #{n} could not be read, to compare it with {wanted}"),
    };
    Err(Error::new(ErrorKind::StateConflict {
        resource: Some(format!("pull request #{n}")),
        state: None,
        server_message: why,
    }))
}

/// Resolve the selector. See the module docs for the four shapes.
///
/// The pull request's base repository also tells the runtime the instance's `ROOT_URL` root, so
/// that the git fetches that commonly follow (`pr checkout`, `pr merge -d`) reach it under
/// the instance's TLS settings; see [`Runtime::learn_instance_root`].
pub async fn find(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    selector: Option<&PrSelector>,
) -> Result<Found> {
    let found = locate(rt, globals, api, selector).await?;
    if let Some(base) = found.pr.base.as_ref().and_then(|b| b.repo.as_ref()) {
        rt.learn_instance_root(base);
    }
    Ok(found)
}

async fn locate(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    selector: Option<&PrSelector>,
) -> Result<Found> {
    let Some(selector) = selector else {
        let repo = rt.repo(globals)?;
        let branch = support::resolve::current_branch_of(
            rt.git(),
            repo,
            "a pull request's number, URL or branch name",
        )?;
        let slug = repo.slug.clone();
        let pr = of_current(api, Clone::of(rt), &slug, &branch).await??;
        return Ok(Found { slug, pr });
    };
    let (slug, index) = match selector.named() {
        PrRef::Url(url) => {
            let (here, index) = rt.repo_of_url(globals, url)?;
            (here.slug, index)
        }
        PrRef::Number(index) => (rt.repo(globals)?.slug.clone(), *index),
        PrRef::Branch(branch) => {
            let slug = rt.repo(globals)?.slug.clone();
            let pr = of_typed(api, rt.git(), &slug, branch).await?;
            return Ok(Found { slug, pr });
        }
    };
    let pr = api.repo().get_pull_request(&slug.owner, &slug.name, index.get()).await?;
    Ok(Found { slug, pr })
}

/// The pull request of `branch`, typed: the one whose head on the server is that branch, in this
/// repository or a fork of it ([`resolve::the_one_meant`]), or in the fork `owner:branch` names.
///
/// `fix` typed is the pull request whose head is `fix`, not whatever a local branch of that name was
/// once checked out for; so what `pr checkout` recorded answers only when no pull request has it, as
/// for `pr/7`, which only the record knows. A capped scan keeps its hint rather than act on a record
/// that a pull request past the cap might contradict.
async fn of_typed(
    api: &Api,
    git: &dyn GitCtx,
    slug: &RepoSlug,
    branch: &str,
) -> Result<PullRequest> {
    // No git branch has a `:` in its name, so this is always an owner and a branch.
    let (owner, name) = match branch.split_once(':') {
        Some((owner, name)) => (Some(owner), name),
        None => (None, branch),
    };
    let mut scan = scan(api, slug, name).await?;
    if let Some(owner) = owner {
        scan.prs.retain(|pr| head_owner(pr).is_some_and(|o| o.eq_ignore_ascii_case(owner)));
    }
    let meant =
        resolve::the_one_meant(slug, name, &scan.prs, || None, resolve::from_one_repo)?.cloned();
    if let Some(pr) = meant {
        return Ok(pr);
    }
    if !scan.capped
        && let Some(pr) = recorded_on(git, api, slug, branch).await?
    {
        return Ok(pr);
    }
    Err(no_pull_request_for(slug, branch, scan.capped))
}

/// The pull request of `branch`, the branch checked out in `clone`.
///
/// What `pr checkout` recorded on it comes first while that is open. Then the open or closed pull
/// request whose head it is ([`record::is_the_branchs`]), where an open one wins over a closed
/// record ([`the_branchs`]). A scan that failed or stopped at its cap is the answer, not a reason
/// to act on a closed pull request.
///
/// The inner error says why no pull request is this branch's; the outer one, what could not be read.
pub async fn of_current(
    api: &Api,
    clone: Clone<'_>,
    slug: &RepoSlug,
    branch: &str,
) -> Result<Result<PullRequest>> {
    let recorded = recorded_on(clone.git, api, slug, branch).await?;
    if let Some(pr) = recorded.as_ref().filter(|pr| PrState::from(*pr).is_open()) {
        return Ok(Ok(pr.clone()));
    }
    let scan = scan(api, slug, branch).await?;
    let named = |b: &LocalBranch| b.name == branch;
    let local = clone.git.local_branches()?.into_iter().find(named).unwrap_or_else(|| {
        let tip = resolve::local_head(clone.git).map(|sha| sha.to_string()).unwrap_or_default();
        LocalBranch { name: branch.to_owned(), tip, remote: None, upstream: None }
    });
    let here = |pr: &PullRequest| record::is_the_branchs(clone, slug, &local, pr);
    let (own, others): (Vec<_>, Vec<_>) = scan.prs.into_iter().partition(here);
    let at = || local.tip.parse().ok();
    let named = match resolve::the_one_meant(slug, branch, &own, at, resolve::from_one_repo) {
        Ok(one) => one.cloned(),
        Err(several) => return Ok(Err(several)),
    };
    let found = match (named, recorded) {
        (None, Some(_)) if scan.capped => None,
        (named, recorded) => the_branchs(recorded, named),
    };
    let Some(pr) = found else {
        // Several forks' are refused by name; one fork's is named, and not taken for this branch.
        let one = resolve::the_one_meant(slug, branch, &others, || None, resolve::from_one_repo);
        let e = no_pull_request_for(slug, branch, scan.capped);
        return Ok(Err(match one {
            Err(several) => several,
            Ok(Some(pr)) => e.with_hint(format!(
                "#{} comes from a branch {branch} of {}, which the {branch} here does not track \
                 and is not at; pass {} if you mean it",
                pr.number,
                head_repo_name(pr),
                pr.number
            )),
            Ok(None) => e,
        }));
    };
    Ok(Ok(pr))
}

/// Which pull request a local branch is: the one `pr checkout` `recorded` on it while that is
/// open; else the one found by its name or commit (`matched`) while that is open; else the
/// recorded one, else the matched one. The one rule for "this branch's pull request", which
/// `pr view` and the rest (with no argument) and `pr list --local` both follow, so they never
/// disagree: an open pull request always wins over a closed record.
pub fn the_branchs<P: std::borrow::Borrow<PullRequest>>(
    recorded: Option<P>,
    matched: Option<P>,
) -> Option<P> {
    let open = |p: &P| PrState::from(p.borrow()).is_open();
    match (recorded, matched) {
        (Some(r), _) if open(&r) => Some(r),
        (r, Some(m)) if open(&m) || r.is_none() => Some(m),
        (r, _) => r,
    }
}

/// The pull request `pr checkout` recorded on `branch`, read under [`record::record_names`]'s
/// rule. `None` when there is no such record, or its pull request is gone; any other failure to
/// read it is returned, as "no pull request" would be a guess.
async fn recorded_on(
    git: &dyn GitCtx,
    api: &Api,
    slug: &RepoSlug,
    branch: &str,
) -> Result<Option<PullRequest>> {
    let recorded = record::recorded_checkouts(git);
    let Some((_, repo, number)) =
        recorded.iter().find(|(name, repo, _)| name == branch && repo.same_repo(slug))
    else {
        return Ok(None);
    };
    let pr = match api.repo().get_pull_request(&slug.owner, &slug.name, *number).await {
        Ok(pr) => pr,
        Err(e) if e.is_not_found() || e.answered_not_found() => return Ok(None),
        Err(e) => return Err(e),
    };
    let names = record::record_names((branch, repo, *number), slug, &pr);
    Ok(names.then_some(pr))
}

/// The pull requests whose head is a branch called `branch`: see [`resolve::prs_for_branch`].
async fn scan(api: &Api, slug: &RepoSlug, branch: &str) -> Result<resolve::BranchScan> {
    let how = PrForBranch { states: StateFilter::All, scan: BRANCH_SCAN };
    resolve::prs_for_branch(api, slug, branch, how).await
}

/// The name of the head branch, there or deleted since; empty for AGit, which never had one.
///
/// Once the branch is deleted, Forgejo's `ref` is `refs/pull/N/head` and only `label` keeps the name.
pub fn head_branch(pr: &PullRequest) -> &str {
    match pr.head.as_ref() {
        Some(head) if !is_agit(pr) => {
            if head_is_deleted(pr) {
                &head.label
            } else {
                &head.r#ref
            }
        }
        _ => "",
    }
}

/// The head as a person names it, and as `fjo pr view` takes it: a fork's branch as `owner:branch`,
/// which Forgejo's `label` has no owner in, and an AGit push's as the label, `user/topic`.
pub fn head_name(pr: &PullRequest) -> String {
    if is_agit(pr) {
        return pr.head.as_ref().map(|h| h.label.clone()).unwrap_or_default();
    }
    let branch = head_branch(pr);
    let full = |side: Option<&PrBranchInfo>| Some(side?.repo.as_ref()?.full_name.clone());
    let foreign = match (full(pr.head.as_ref()), full(pr.base.as_ref())) {
        (Some(head), Some(base)) => !head.eq_ignore_ascii_case(&base),
        _ => false,
    };
    match head_owner(pr) {
        Some(owner) if foreign => format!("{owner}:{branch}"),
        _ => branch.to_owned(),
    }
}

/// Whether the head branch is gone, so that the head is `refs/pull/N/head` alone.
pub fn head_is_deleted(pr: &PullRequest) -> bool {
    pr.head.as_ref().is_some_and(|h| h.r#ref.starts_with("refs/pull/"))
}

/// The owner of the repository the head is in: a fork's, or this one's.
pub fn head_owner(pr: &PullRequest) -> Option<&str> {
    let repo = pr.head.as_ref()?.repo.as_ref()?;
    match &repo.owner {
        Some(owner) if !owner.login.is_empty() => Some(&owner.login),
        _ => repo.full_name.split_once('/').map(|(owner, _)| owner),
    }
}

/// Where the head is, for a message.
pub fn head_repo_name(pr: &PullRequest) -> String {
    if is_agit(pr) {
        return "an AGit push (no branch)".to_owned();
    }
    pr.head
        .as_ref()
        .and_then(|h| h.repo.as_ref())
        .map(|r| r.full_name.clone())
        .unwrap_or_else(|| "a repository that no longer exists".to_owned())
}

/// `git remote add upstream <the base repository's clone URL>`, the way out when no remote in the
/// checkout names the pull request's repository. `URL` stands for one the server did not send.
pub fn add_remote(pr: &PullRequest) -> impl std::fmt::Display {
    let url = pr
        .base
        .as_ref()
        .and_then(|b| b.repo.as_ref())
        .map(|r| r.clone_url.as_str())
        .filter(|u| !u.is_empty())
        .unwrap_or("URL");
    steps::git(None, &["remote", "add", "upstream", url])
}

/// The id is the branch alone, a name the headline can show as one; what it is the head of is
/// the hint. The hint claims only what was checked: when the scan stopped at [`BRANCH_SCAN`]
/// pull requests, an older one may still have the branch as its head.
fn no_pull_request_for(slug: &RepoSlug, branch: &str, capped: bool) -> Error {
    let hint = if capped {
        format!(
            "none of the {BRANCH_SCAN} most recent pull requests in {slug} has {branch} as its \
             head branch; for an older one, pass its number or URL"
        )
    } else {
        format!("no pull request in {slug}, open or closed, has {branch} as its head branch")
    };
    Error::new(ErrorKind::ResourceNotFound {
        kind: Resource::PullRequest,
        id: forgejo_core::http::redact::name(branch).into_owned(),
        slug: Some(slug.clone()),
        org: None,
        // Discovered locally: the listing succeeded and nothing in it matched.
        server_message: None,
    })
    .with_hint(hint)
}

/// Whether the pull request arrived over AGit, with no branch in any repository.
///
/// `flow == 1` is Forgejo's own marker for it (`PullRequestFlowAGit`).
pub fn is_agit(pr: &PullRequest) -> bool {
    pr.flow == 1
}

/// Whether the pull request's head branch lives in `slug`, the repository it targets, by
/// [`resolve::head_is_base_repo`]: `slug` may be an old name of it.
///
/// False for AGit, which has no head branch, and for a head repository that is gone: a deleted
/// fork is foreign, the conservative direction for every caller — configuring a push, or
/// deleting a branch.
pub fn head_in_repo(slug: &RepoSlug, pr: &PullRequest) -> bool {
    if is_agit(pr) {
        return false;
    }
    pr.head.as_ref().is_some_and(|h| h.repo.is_some()) && resolve::head_is_base_repo(pr, slug)
}

// -------------------------------------------------------------------------------------- vocabulary

/// Whether a title carries a work-in-progress prefix.
pub fn is_wip(title: &str) -> bool {
    let lower = title.trim_start().to_ascii_lowercase();
    WIP_PREFIXES.iter().any(|p| lower.starts_with(&p.to_ascii_lowercase()))
}

/// The title with any work-in-progress prefix removed — `fjo pr ready`.
pub fn strip_wip(title: &str) -> String {
    let trimmed = title.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    for prefix in WIP_PREFIXES {
        if lower.starts_with(&prefix.to_ascii_lowercase()) {
            return trimmed[prefix.len()..].trim_start().to_owned();
        }
    }
    trimmed.to_owned()
}

/// The title with a work-in-progress prefix added — `--draft`, and `fjo pr ready --undo`.
pub fn add_wip(title: &str) -> String {
    if is_wip(title) { title.trim_start().to_owned() } else { format!("WIP: {}", title.trim()) }
}

/// The `NUMBER  TITLE  BRANCH  STATE  UPDATED` row shared by `pr list` and `pr status`.
pub fn row(pr: &PullRequest, term: &Term) -> Vec<String> {
    vec![
        format!("#{}", pr.number),
        pr.title.clone(),
        head_name(pr),
        support::render::state_cell(term, PrState::from(pr)),
        support::render::ago(pr.updated_at.as_ref(), Blank::Empty),
    ]
}

/// The detail view, shared by `pr view` and the tail of `pr create`.
pub fn detail(pr: &PullRequest, term: &Term, body: bool) -> String {
    let bold = style_by_name("bold").unwrap_or_default();
    let dim = style_by_name("gray").unwrap_or_default();
    let mut out = String::new();

    out.push_str(&paint(term, bold, &pr.title));
    out.push_str(&paint(term, dim, &format!(" #{}", pr.number)));
    out.push('\n');

    let author = pr.user.as_ref().map(|u| u.login.clone()).unwrap_or_default();
    let base = pr.base.as_ref().map(|b| b.r#ref.clone()).unwrap_or_default();
    let head = head_name(pr);
    out.push_str(&paint(
        term,
        dim,
        &format!(
            "{} • {author} wants to merge into {base} from {head} • +{} -{}\n",
            PrState::from(pr),
            pr.additions,
            pr.deletions
        ),
    ));

    let mut facts: Vec<(&str, String)> = Vec::new();
    if !pr.labels.is_empty() {
        facts.push((
            "labels",
            pr.labels.iter().map(|l| l.name.clone()).collect::<Vec<_>>().join(", "),
        ));
    }
    if !pr.assignees.is_empty() {
        facts.push((
            "assignees",
            pr.assignees.iter().map(|u| u.login.clone()).collect::<Vec<_>>().join(", "),
        ));
    }
    let reviewers = super::reviewers::requested(pr);
    if !reviewers.is_empty() {
        facts.push(("reviewers", reviewers.join(", ")));
    }
    if let Some(m) = &pr.milestone {
        facts.push(("milestone", m.title.clone()));
    }
    // Worth saying, because it changes what `pr checkout` and
    // `pr merge -d` can do.
    if is_agit(pr) {
        facts.push(("flow", "AGit (no head branch in the repository)".to_owned()));
    }
    if !facts.is_empty() {
        let mut table = crate::output::table::Table::new(term);
        for (k, v) in facts {
            table.row([k.to_owned(), v]);
        }
        out.push('\n');
        out.push_str(&table.render_to_string());
    }

    if body {
        out.push('\n');
        if pr.body.trim().is_empty() {
            out.push_str(&paint(term, dim, "No description provided.\n"));
        } else {
            for line in pr.body.lines() {
                out.push_str(&format!("  {line}\n"));
            }
        }
    }

    out.push_str(&paint(
        term,
        dim,
        &format!("\nView this pull request on the web: {}\n", pr.html_url),
    ));
    out
}

#[cfg(test)]
mod tests {
    /// Bug this prevents: a fork's pull request shown as `into main from main`. Forgejo's label is
    /// the bare branch, whoever's it is.
    #[test]
    fn a_forks_head_is_named_with_its_owner() {
        let named = |head: &str, flow: i64| {
            let json = format!(
                r#"{{"number":1,"flow":{flow},"head":{{{head}}},"base":{{"ref":"main","repo":{{"full_name":"o/r"}}}}}}"#
            );
            super::head_name(&serde_json::from_str(&json).unwrap())
        };
        let own = r#""ref":"main","label":"main","repo":{"full_name":"O/r"}"#;
        let fork = r#""ref":"main","label":"main","repo":{"full_name":"alice/r"}"#;
        let deleted = r#""ref":"refs/pull/1/head","label":"fix","repo":{"full_name":"alice/r"}"#;
        let no_fork = r#""ref":"refs/pull/1/head","label":"fix","repo":null"#;
        let agit = r#""ref":"refs/pull/1/head","label":"alice/fix","repo":{"full_name":"o/r"}"#;
        assert_eq!(named(own, 0), "main");
        assert_eq!(named(fork, 0), "alice:main");
        assert_eq!(named(deleted, 0), "alice:fix");
        assert_eq!(named(no_fork, 0), "fix");
        assert_eq!(named(agit, 1), "alice/fix");
    }

    /// Bug this prevents: the headline quoting prose as if it were a name, `there is no pull
    /// request "head branch feat" in o/r`. The id is the branch; what it is the head of is the
    /// hint.
    #[test]
    fn a_branch_with_no_pull_request_is_named_as_the_branch() {
        let e = super::no_pull_request_for(
            &forgejo_core::types::RepoSlug::new("o", "r"),
            "feat",
            false,
        );
        let forgejo_core::ErrorKind::ResourceNotFound { id, .. } = e.kind() else {
            panic!("{e:?}")
        };
        assert_eq!(id, "feat");
        let text =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(!text.contains('"'), "{text}");
        assert!(e.ctx.hint.as_deref().is_some_and(|h| h.contains("has feat as its head branch")));
    }

    /// Bug this prevents: "no pull request, open or closed, has feat as its head branch" when
    /// only the newest 100 were looked at. A scan that reached its cap says what it checked; one
    /// that reached the end of the collection may say there is none.
    #[test]
    fn a_branch_lookup_claims_only_what_it_scanned() {
        use std::sync::Arc;

        use crate::cmd::support::testing;

        let pulls = |n: usize| {
            let items: Vec<String> = (1..=n)
                .map(|i| format!(r#"{{"number":{i},"state":"open","head":{{"ref":"other-{i}","label":"other-{i}"}}}}"#))
                .collect();
            format!("[{}]", items.join(","))
        };
        let hint_for = |listing: String| {
            let fake = testing::on_fn(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls",
                move |call| testing::paged(call, &listing),
            );
            let e = testing::run_argv(&["pr", "view", "feat"], Arc::new(fake), testing::checkout)
                .expect_err("no pull request has feat as its head");
            assert_eq!(e.exit_code(), 5, "{e}");
            e.ctx.hint.clone().unwrap_or_default()
        };

        let capped = hint_for(pulls(super::BRANCH_SCAN));
        assert!(capped.contains("none of the 100 most recent pull requests in o/r"), "{capped}");
        assert!(!capped.contains("open or closed"), "{capped}");

        let all = hint_for(pulls(3));
        assert!(all.contains("no pull request in o/r, open or closed, has feat"), "{all}");
    }

    /// Bug this prevents: a pull request URL on another instance read as the same `owner/name`
    /// and number on this one, showing (or merging) an unrelated pull request. The URL's host is
    /// compared as a host key, so this instance written with its default port is still this one.
    #[test]
    fn a_pull_request_url_on_another_instance_is_refused() {
        use std::sync::Arc;

        use crate::cmd::support::testing;

        // A scheme-relative URL names its instance as surely as one with a scheme.
        for url in ["https://other.test/o/r/pulls/1", "//other.test/o/r/pulls/1"] {
            let fake = Arc::new(testing::transport());
            let e = testing::run_argv(&["pr", "view", url], fake.clone(), testing::checkout)
                .expect_err("another instance");
            assert_eq!(e.exit_code(), 2, "{url}: {e}");
            assert!(e.to_string().contains("add --host other.test"), "{url}: {e}");
            assert_eq!(fake.call_count(), 0, "{url}: {:?}", fake.calls());
        }

        let fake = Arc::new(testing::transport());
        let _ = testing::run_argv(
            &["pr", "view", "https://forge.test:443/o/r/pulls/1"],
            fake.clone(),
            testing::checkout,
        );
        let asked = testing::calls(&fake, "GET", "/api/v1/repos/o/r/pulls/1");
        assert_eq!(asked.len(), 1, "this instance's URL is read: {:?}", fake.calls());
    }

    /// Bug this prevents: `-R o/r` beside a URL in `x/y` dropped in silence, so the command acted
    /// on a repository other than the one named last.
    #[test]
    fn a_pull_request_url_is_read_in_its_repository_unless_another_is_named() {
        use std::sync::Arc;

        use crate::cmd::support::testing;
        use forgejo_core::context::git::FakeGit;

        let url = "https://forge.test/x/y/pulls/1";
        for git in [testing::checkout, FakeGit::not_a_repo] {
            let fake = Arc::new(testing::transport());
            let _ = testing::run_argv(&["pr", "view", url], fake.clone(), git);
            assert_eq!(testing::calls(&fake, "GET", "/api/v1/repos/x/y/pulls/1").len(), 1);
        }
        let fake = Arc::new(testing::transport());
        let e =
            testing::run_argv(&["pr", "view", url, "-R", "o/r"], fake.clone(), testing::checkout)
                .expect_err("two repositories");
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("x/y") && e.to_string().contains("-R names o/r"), "{e}");
        assert_eq!(fake.call_count(), 0);
    }

    /// Bug this prevents: credentials typed into a URL (`https://user:pass@host/…`) kept in the
    /// selector, the repository argument or a refusal, and so printed back in an error, as text
    /// or as JSON. They are masked where the value is stored.
    #[test]
    fn a_typed_urls_credentials_are_in_no_error() {
        use std::sync::Arc;

        use crate::args::{PrSelector, RepoArg};
        use crate::cmd::run_ref::RunRef;
        use crate::cmd::support::testing;

        let quiet = |shown: &str, what: &str| {
            assert!(!shown.contains("pass"), "{what}: {shown}");
        };
        let check = |e: &forgejo_core::Error, what: &str| {
            quiet(&e.to_string(), what);
            quiet(
                &forgejo_core::error::render::render(e, forgejo_core::error::render::Color::Never),
                what,
            );
            quiet(&crate::exit::error_json(e).to_string(), what);
        };
        for argv in [
            &["pr", "view", "https://user:pass@other.test/o/r/pulls/1"][..],
            &["pr", "view", "//user:pass@other.test/o/r/pulls/1"][..],
            &["pr", "view", "1", "-R", "https://user:pass@other.test/o/r"][..],
            &["ci", "status", "https://user:pass@other.test/o/r/pulls/1"][..],
        ] {
            let fake = Arc::new(testing::transport());
            let e = testing::run_argv(argv, fake, testing::checkout).expect_err("another instance");
            check(&e, &argv.join(" "));
        }

        let url = "https://user:pass@forge.test/o/r/pulls/1";
        let selector: PrSelector = url.parse().expect("a pull request");
        quiet(&selector.to_string(), url);
        quiet(&format!("{selector:?}"), url);
        let repo: RepoArg = "https://user:pass@h/o/r".parse().expect("a repository");
        quiet(&repo.to_string(), "repo");
        quiet(&format!("{repo:?}"), "repo");
        for refused in [
            "https://user:pass@h".parse::<RepoArg>().map(|_| ()).expect_err("no path"),
            "https://user:pass@h/o/r/nope".parse::<RunRef>().map(|_| ()).expect_err("no run"),
        ] {
            quiet(&refused.to_string(), "refusal");
        }
        // Without a scheme, credentials are refused before anything is read. (The refusal asks
        // for a password percent-encoded, so it is searched for the secret itself.)
        let refused = "user:hunter2@other.test/o/r".parse::<RepoArg>().expect_err("schemeless");
        assert!(!refused.to_string().contains("hunter2"), "{refused}");
    }

    use super::*;
    #[test]
    fn no_match_is_a_not_found_with_exit_code_five() {
        let e = no_pull_request_for(&RepoSlug::new("o", "r"), "nope", false);
        assert_eq!(e.exit_code(), 5);
        assert!(e.to_string().contains("nope"), "{e}");
    }

    /// The draft-is-a-title-prefix rule, in both directions. Getting `strip_wip` wrong leaves a
    /// pull request marked draft after `fjo pr ready` reported success.
    #[test]
    fn work_in_progress_prefixes_round_trip() {
        for wip in ["WIP: add the thing", "wip: add the thing", "[WIP] add the thing"] {
            assert!(is_wip(wip), "{wip}");
            assert_eq!(strip_wip(wip), "add the thing", "{wip}");
        }
        assert!(!is_wip("add the thing"));
        assert_eq!(strip_wip("add the thing"), "add the thing");
        assert_eq!(add_wip("add the thing"), "WIP: add the thing");
        // Idempotent: marking a draft twice must not produce `WIP: WIP: …`.
        assert_eq!(add_wip("WIP: add the thing"), "WIP: add the thing");
    }

    /// Bug this prevents: `pr merge patch-1` merging whichever fork's pull request was opened
    /// last, when several forks have a branch of that name. Typing the name says nothing about the
    /// checkout, so its `HEAD` picks one only when nothing was typed.
    #[test]
    fn a_branch_several_forks_have_is_refused_unless_it_is_the_one_checked_out() {
        use std::sync::Arc;

        use crate::cmd::support::testing;
        use forgejo_core::context::git::{FakeGit, GitOutput};
        use forgejo_core::http::Method;

        const ALICE: &str = "0123456789abcdef0123456789abcdef01234567";
        const BOB: &str = "89abcdef0123456789abcdef0123456789abcdef";
        const ELSEWHERE: &str = "abcdef0123456789abcdef0123456789abcdef01";
        fn at(head: &str) -> FakeGit {
            let head = GitOutput::success().with_stdout(head);
            testing::checkout().with_branch("patch-1").with_response(head)
        }
        let alice: fn() -> FakeGit = || at(ALICE);
        let bob: fn() -> FakeGit = || at(BOB);
        let elsewhere: fn() -> FakeGit = || at(ELSEWHERE);
        let from = |number: i64, owner: &str, repo_id: i64, sha: &str| {
            format!(
                r#"{{"number":{number},"state":"open","base":{{"ref":"main","repo_id":1}},"head":{{"ref":"patch-1","label":"patch-1","sha":"{sha}","repo_id":{repo_id},"repo":{{"id":{repo_id},"full_name":"{owner}/r","owner":{{"login":"{owner}"}}}}}}}}"#
            )
        };
        // The pull request each command went on to act on, or the refusal.
        let act = |argv: &[&str], prs: &[String], git: fn() -> FakeGit| {
            let list = format!("[{}]", prs.join(","));
            let fake = Arc::new(testing::on_fn(
                testing::transport(),
                "GET",
                "/api/v1/repos/o/r/pulls",
                move |call| testing::paged(call, &list),
            ));
            let done = testing::run_argv(argv, fake.clone(), git);
            let calls = fake.calls();
            let on = |n: i64| {
                calls.iter().any(|c| {
                    let path = c.path.as_str();
                    ["pulls", "issues"].iter().any(|kind| {
                        let one = format!("/api/v1/repos/o/r/{kind}/{n}");
                        path == one || path.starts_with(&format!("{one}/"))
                    })
                })
            };
            let wrote = calls.iter().any(|c| c.method != Method::GET);
            ([7, 8, 9].into_iter().filter(|n| on(*n)).collect::<Vec<_>>(), wrote, done)
        };

        let forks = [from(9, "bob", 9, BOB), from(8, "alice", 8, ALICE)];
        let merge: &[&str] = &["pr", "merge", "--merge"];
        let comment: &[&str] = &["pr", "comment", "-b", "hi"];
        for command in [merge, comment, &["pr", "view", "--comments"]] {
            let named = [command, &["patch-1"]].concat();
            for (argv, git) in [(&named[..], alice), (&named, elsewhere), (command, elsewhere)] {
                let (acted, wrote, done) = act(argv, &forks, git);
                let e = done.expect_err("which one is not said");
                assert_eq!(e.exit_code(), 2, "{argv:?}: {e}");
                assert!(e.to_string().contains("#8 (alice), #9 (bob)"), "{argv:?}: {e}");
                assert!(acted.is_empty() && !wrote, "{argv:?}: {acted:?}");
            }
            for (git, number) in [(alice, 8), (bob, 9)] {
                assert_eq!(act(command, &forks, git).0, [number], "{command:?}");
            }
            // One fork's branch, or one of this repository itself, is said by its name.
            let one = [from(9, "bob", 9, BOB), from(8, "bob", 9, ALICE)];
            assert_eq!(act(&named, &one, elsewhere).0, [9], "{command:?}");
            let own = [&forks[..], &[from(7, "o", 1, ELSEWHERE)]].concat();
            assert_eq!(act(&named, &own, alice).0, [7], "{command:?}");
            // A closed one, newer as it is, is not in question beside an open one.
            let closed = forks[0].replace("\"open\"", "\"closed\"");
            assert_eq!(act(&named, &[closed, forks[1].clone()], elsewhere).0, [8], "{command:?}");
        }
    }
}
