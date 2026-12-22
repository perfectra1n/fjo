//! `fjo browse` — open the repository, or a thing in it, in a browser.
//!
//! Modelled on `gh browse`, and a real improvement on `tea open`, which takes no target flags at
//! all: it can open the repository and nothing else. Every flag here saves a round trip through
//! the web UI's navigation.
//!
//! Three decisions worth recording:
//!
//! * **`-n/--no-browser` prints the URL and opens nothing.** That is what makes the command
//!   usable over SSH, in a container, and in a script (`xdg-open $(fjo browse -n)`), and it is
//!   the only mode a test can assert, so it is also how the URL builder is tested.
//! * **The URL is built from the client's web base**, not from a `html_url` we fetched. Every
//!   target below is a documented Forgejo web route, so building them locally means `fjo browse`
//!   makes **zero API requests** in the common case — instant, and it works while the API is
//!   down. The exceptions are what only a checkout or the server knows: for a file path or the
//!   history with no branch given, whether the branch checked out here is one the repository has,
//!   or else its default branch; and the commit a name or a short id stands for.
//! * **A number opens `/issues/{n}`.** Forgejo redirects that to `/pulls/{n}` when the index
//!   belongs to a pull request, so one flag-free form covers both — and it matches the fact that
//!   issues and pull requests share one numbering sequence.

use std::str::FromStr;

use clap::Args as ClapArgs;
use forgejo_core::context::{GitCtx, RepoContext, RepoSource};
use forgejo_core::error::{Resource, Result};
use forgejo_core::http::encode;
use forgejo_core::types::ids::IssueIndex;
use forgejo_core::types::{AbbrevSha, CommitSha};

use crate::args::{self, Refusal};
use crate::cmd::support::{self, Emit, FieldTable, Prepared, WebUrl};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Open the repository, or a page or file in it, in a browser.

A target is an issue or pull request number (`42`), a commit id (`abc1234`), or
a file path (`src/main.rs`, `src/main.rs:120` for a line). A file whose name
looks like a commit id is reached as `./abc1234`. A flag opens one of the
repository's pages instead. -n prints the address and opens nothing.

A path and the history are shown at -b or -c, or else at the branch checked out
here when the repository has it, or else at its default branch.

  fjo browse
  fjo browse 42
  fjo browse src/main.rs:120 -b release
  fjo browse 3f2a9c1
  fjo browse --commits -b main
  fjo browse --labels -n")]
pub struct Args {
    /// An issue or pull request number (`42`), a commit id (`abc1234`), or a file path
    /// (`src/main.rs`, `src/main.rs:120`)
    #[arg(value_name = "NUMBER | SHA | PATH")]
    pub target: Option<Target>,

    #[command(flatten)]
    pub sections: Sections,

    /// Print the URL instead of opening it
    #[arg(short = 'n', long = "no-browser")]
    pub no_browser: bool,
    /// Browse a branch other than the current one
    #[arg(short = 'b', long, value_name = "BRANCH", value_parser = args::ref_name, conflicts_with = "commit")]
    pub branch: Option<String>,
    /// Browse one commit: an id, or anything that names one, such as `HEAD` or a tag
    #[arg(short = 'c', long, value_name = "SHA", value_parser = args::ref_name)]
    pub commit: Option<String>,
}

/// Which page of the repository a target flag names. One enum, so the URL builder is a match and
/// a new page is one variant plus one route.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Section {
    Settings,
    Wiki,
    Releases,
    Actions,
    Issues,
    Pulls,
    Commits,
    Branches,
    Activity,
    Labels,
    Milestones,
    Projects,
}

impl Section {
    /// The flag that opens it.
    fn flag(self) -> &'static str {
        match self {
            Self::Settings => "--settings",
            Self::Wiki => "--wiki",
            Self::Releases => "--releases",
            Self::Actions => "--actions",
            Self::Issues => "--issues",
            Self::Pulls => "--pulls",
            Self::Commits => "--commits",
            Self::Branches => "--branches",
            Self::Activity => "--activity",
            Self::Labels => "--labels",
            Self::Milestones => "--milestones",
            Self::Projects => "--projects",
        }
    }

    /// The route under the repository, as Forgejo's web router names it. Each one is asserted to
    /// answer `200` on a live instance (`live_local.rs`), so a wrong route fails a test.
    fn route(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Wiki => "wiki",
            Self::Releases => "releases",
            Self::Actions => "actions",
            Self::Issues => "issues",
            Self::Pulls => "pulls",
            // Ref-relative: `commits/branch/{b}` or `commits/commit/{sha}`, see `build_url`.
            Self::Commits => "commits",
            Self::Branches => "branches",
            Self::Activity => "activity",
            Self::Labels => "labels",
            Self::Milestones => "milestones",
            Self::Projects => "projects",
        }
    }

    /// Whether the page is about one branch or commit, so a ref has to be resolved for it.
    fn needs_ref(self) -> bool {
        match self {
            Self::Commits => true,
            Self::Settings
            | Self::Wiki
            | Self::Releases
            | Self::Actions
            | Self::Issues
            | Self::Pulls
            | Self::Branches
            | Self::Activity
            | Self::Labels
            | Self::Milestones
            | Self::Projects => false,
        }
    }
}

/// The page flags: at most one, and never with a positional target.
#[derive(Debug, Default, ClapArgs)]
#[group(id = "where", multiple = false)]
pub struct Sections {
    /// Open the repository's settings
    #[arg(long)]
    pub settings: bool,
    /// Open the wiki
    #[arg(long)]
    pub wiki: bool,
    /// Open the releases
    #[arg(long)]
    pub releases: bool,
    /// Open the Actions runs
    #[arg(long)]
    pub actions: bool,
    /// Open the issues
    #[arg(long)]
    pub issues: bool,
    /// Open the pull requests
    #[arg(long)]
    pub pulls: bool,
    /// Open the commit history of the branch (-b, the current one, or the default), or of -c
    #[arg(long)]
    pub commits: bool,
    /// Open the branches
    #[arg(long)]
    pub branches: bool,
    /// Open the activity summary
    #[arg(long)]
    pub activity: bool,
    /// Open the labels
    #[arg(long)]
    pub labels: bool,
    /// Open the milestones
    #[arg(long)]
    pub milestones: bool,
    /// Open the project boards
    #[arg(long)]
    pub projects: bool,
}

impl Sections {
    /// The page asked for, if any. The group admits at most one flag.
    fn section(&self) -> Option<Section> {
        [
            (self.settings, Section::Settings),
            (self.wiki, Section::Wiki),
            (self.releases, Section::Releases),
            (self.actions, Section::Actions),
            (self.issues, Section::Issues),
            (self.pulls, Section::Pulls),
            (self.commits, Section::Commits),
            (self.branches, Section::Branches),
            (self.activity, Section::Activity),
            (self.labels, Section::Labels),
            (self.milestones, Section::Milestones),
            (self.projects, Section::Projects),
        ]
        .into_iter()
        .find_map(|(on, section)| on.then_some(section))
    }
}

/// A positional target, typed once rather than re-sniffed wherever it is used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// An issue or pull request: they share one numbering sequence.
    Number(IssueIndex),
    /// A commit id: hex with at least one letter, and no `/`, `.` or `:` a path would have.
    Commit(AbbrevSha),
    /// A file, and maybe a line in it (`src/main.rs:120`).
    Path { path: String, line: Option<u32> },
}

impl FromStr for Target {
    type Err = Refusal;

    fn from_str(s: &str) -> std::result::Result<Self, Refusal> {
        if s.is_empty() {
            return Err(Refusal::new(
                "an empty target names nothing; pass a number, a commit id or a path, or none",
            ));
        }
        // `#42` is the issue, as everywhere else in fjo.
        let digits = s.strip_prefix('#').unwrap_or(s);
        if !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            let n: IssueIndex = digits
                .parse()
                .map_err(|_| Refusal::new(format!("{s} is too large to be an issue number")))?;
            if n.get() == 0 {
                return Err(Refusal::new("issues are numbered from 1, so 0 names none"));
            }
            return Ok(Self::Number(n));
        }
        if AbbrevSha::looks_like(s)
            && let Ok(sha) = s.parse()
        {
            return Ok(Self::Commit(sha));
        }
        args::repo_path(s)?;
        let (path, line) = split_line(s);
        Ok(Self::Path { path: path.to_owned(), line })
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Number(n) => write!(f, "{n}"),
            Self::Commit(sha) => f.write_str(sha.as_str()),
            Self::Path { path, line: Some(line) } => write!(f, "{path}:{line}"),
            Self::Path { path, line: None } => f.write_str(path),
        }
    }
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // `--json` has nothing to select here, and saying so beats printing a URL the user then
    // cannot filter.
    let Prepared::Ready(emit) =
        Emit::prepare(globals, FieldTable::Prose("`browse` opens a page or prints its address"))?
    else {
        return Ok(());
    };
    one_destination(args)?;

    support::in_runtime(globals, emit, async |rt, emit| {
        let repo = rt.repo(globals)?;
        let cwd = working_dir(rt, &repo.source, args.target.as_ref())?;
        let root = WebUrl::root(rt).repo(&repo.slug)?;
        let url = build_url(root, args, &resolve_ref(rt, args, repo).await?, &cwd)?;
        if args.no_browser {
            // On stdout, with a newline: this is the command's *result*, meant for `$(…)`.
            return emit.line(url.as_str());
        }
        support::Interact::of(rt).open(&url)
    })
}

/// Refuse arguments that name two pages. A branch or a commit is one of the code or its history:
/// opening an issue, or the releases, as if it had not been given would hide that it changed
/// nothing.
fn one_destination(args: &Args) -> Result<()> {
    let page = args.sections.section();
    if let (Some(t), Some(page)) = (&args.target, page) {
        return Err(support::usage(format!(
            "`{t}` and {} are two different destinations; pass one or the other",
            page.flag()
        )));
    }
    let at = args.commit.as_ref().map(|_| "--commit").or(args.branch.as_ref().map(|_| "--branch"));
    let Some(at) = at else { return Ok(()) };
    let page = match (&args.target, page) {
        (Some(Target::Path { .. }), _) | (None, None) => return Ok(()),
        (Some(Target::Commit(sha)), _) => {
            return Err(support::usage(format!(
                "`{sha}` is a commit already, so {at} names a second one; for a file of that \
                 name pass `./{sha}`",
                sha = sha.as_str()
            )));
        }
        (Some(Target::Number(n)), _) => format!("`{n}`"),
        (None, Some(section)) if section.needs_ref() => return Ok(()),
        (None, Some(section)) => section.flag().to_owned(),
    };
    Err(support::usage(format!(
        "{at} opens the code or its history there, and {page} opens a page that is the same at \
         every commit; pass one or the other"
    )))
}

/// Which branch or commit the page is at.
///
/// Order: `--commit`, `--branch`, then what [`branch_shown`] finds for a page that needs one.
async fn resolve_ref(rt: &Runtime, args: &Args, repo: &RepoContext) -> Result<Ref> {
    if let Some(rev) = &args.commit {
        return Ok(Ref::Commit(commit_id(rt, rev, repo).await?));
    }
    if let Some(b) = &args.branch {
        return Ok(Ref::Branch(b.clone()));
    }
    // Every other target is a repository-level page, and shelling out to `git` for one would be
    // pure cost.
    match (&args.target, args.sections.section()) {
        (Some(Target::Commit(sha)), _) => Ok(Ref::Commit(commit_id(rt, sha.as_str(), repo).await?)),
        (Some(Target::Path { .. }), _) => Ok(Ref::Branch(branch_shown(rt, repo).await?)),
        (None, Some(section)) if section.needs_ref() => {
            Ok(Ref::Branch(branch_shown(rt, repo).await?))
        }
        (Some(Target::Number(_)), _) | (None, _) => Ok(Ref::None),
    }
}

/// The branch a file or the history is shown at when none was named: the one checked out here,
/// when this is a checkout of `repo` and the server has it, else `repo`'s default branch.
///
/// Only the server knows whether the local branch was pushed there and not deleted since, and
/// the page of a branch it lacks is a 404. When it cannot say (it is down, or it hides a private
/// repository from a request without a token, whose page the browser may still show), the
/// checked-out branch is used as it is.
async fn branch_shown(rt: &Runtime, repo: &RepoContext) -> Result<String> {
    let api = support::api(rt);
    let here = crate::cmd::repo::is_checkout_of(rt.git(), repo).unwrap_or(false);
    let candidates = if here { checkout_branches(rt.git()) } else { Vec::new() };
    for branch in &candidates {
        match api.repo().get_branch(&repo.slug.owner, &repo.slug.name, branch).await {
            Err(e) if e.answered_not_found() => {}
            Ok(_) | Err(_) => return Ok(branch.clone()),
        }
    }
    match (support::resolve::default_branch(&api, &repo.slug).await, candidates.into_iter().next())
    {
        (Err(_), Some(checked_out)) => Ok(checked_out),
        (answer, _) => answer,
    }
}

/// The names the checked-out branch may have on the server, in order: its own (what `git push
/// origin <b>` creates), then the branch it tracks (`branch.<b>.merge`) when that differs. A
/// branch started from `upstream/main` tracks `main`, so its own name has to come first.
fn checkout_branches(git: &dyn GitCtx) -> Vec<String> {
    let Some(branch) = git.current_branch().ok().flatten() else { return Vec::new() };
    let tracked = git
        .config_get(&format!("branch.{branch}.merge"))
        .ok()
        .flatten()
        .map(|merge| merge.strip_prefix("refs/heads/").unwrap_or(&merge).to_owned())
        .filter(|tracked| *tracked != branch);
    std::iter::once(branch).chain(tracked).collect()
}

/// The id of the commit `--commit` names, which is all Forgejo's commit pages take: `HEAD`, a tag
/// or `main~2` is a revision to git and a missing page there.
///
/// A whole id is one already, and costs nothing. Anything else, a short id included, may be the
/// name of a branch or a tag (`20240115`, `feed`), and git takes it for one first, so it is looked
/// up: in the checkout when it is one of `repo`, however that was named, and otherwise on the
/// server. What the checkout does not know is taken as typed when it can be a short id as those
/// pages take it (4 hex digits or more, in lower case), and asked of the server when it cannot.
async fn commit_id(rt: &Runtime, rev: &str, repo: &RepoContext) -> Result<String> {
    if let Ok(id) = rev.parse::<CommitSha>() {
        return Ok(id.into());
    }
    let here = crate::cmd::repo::is_checkout_of(rt.git(), repo).unwrap_or(false);
    if here {
        if let Some(id) = support::resolve::local_commit(rt.git(), rev)? {
            return Ok(id.into());
        }
        if (4..=64).contains(&rev.len()) && rev.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Ok(rev.to_ascii_lowercase());
        }
    }
    if only_git_reads(rev) {
        // Its history is where git would look, and the server only looks up names and ids.
        if here {
            return Err(support::not_found(Resource::Commit, rev, &repo.slug));
        }
        return Err(support::usage(format!(
            "{rev:?} needs a checkout of {} for git to read it; name a commit id, a branch or a \
             tag, or run this in a checkout",
            repo.slug
        )));
    }
    support::resolve::named_commit(&support::api(rt), &repo.slug, rev).await
}

/// Whether `rev` is an expression (`HEAD~1`, `main^`, `main@{1}`) rather than a name or an id: it
/// holds what no ref name can, so only git, with the history at hand, finds the commit.
fn only_git_reads(rev: &str) -> bool {
    rev == "@" || rev.contains("..") || rev.contains("@{") || rev.contains(['~', '^', ':'])
}

/// Where a path that starts at `.` or `..` starts: the working directory's place in the
/// checkout (`docs/`), as `git rev-parse --show-prefix` says and as `gh browse` reads it. Empty
/// — the repository root — for any other target, outside a checkout, and when the repository
/// was named by `-R` or the environment rather than found from the checkout, where the working
/// directory is no place in it.
fn working_dir(rt: &Runtime, source: &RepoSource, target: Option<&Target>) -> Result<String> {
    let dotted = matches!(target, Some(Target::Path { path, .. }) if starts_at_a_dot(path));
    if !source.is_checkout() || !dotted {
        return Ok(String::new());
    }
    Ok(rt.git().show_prefix()?.unwrap_or_default())
}

/// Whether `path`'s first segment is `.` or `..`: a path from where the shell is.
fn starts_at_a_dot(path: &str) -> bool {
    matches!(path.split('/').next(), Some("." | ".."))
}

/// What a file path is anchored to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ref {
    Branch(String),
    Commit(String),
    None,
}

/// Build the URL. Pure, so every route below is covered by a test rather than by clicking.
/// `cwd` is where a file path starting at `.` or `..` starts, from [`working_dir`].
pub(crate) fn build_url(root: WebUrl, args: &Args, at: &Ref, cwd: &str) -> Result<WebUrl> {
    if let Some(section) = args.sections.section() {
        let page = root.segment(section.route())?;
        if !section.needs_ref() {
            return Ok(page);
        }
        return match at {
            Ref::Branch(b) => page.path("branch").segment(b),
            Ref::Commit(sha) => page.path("commit").segment(sha),
            // Unreachable from `run`, which resolves a ref for a ref-relative page; a direct
            // caller gets the branchless route rather than a panic.
            Ref::None => Ok(page),
        };
    }

    match &args.target {
        // Issues and pull requests share one numbering sequence, and Forgejo redirects
        // `/issues/{n}` to the pull request when that is what `n` is.
        Some(Target::Number(n)) => root.segment("issues")?.segment(&n.to_string()),
        // `run` looks a short id up first; a direct caller gets it as typed.
        Some(Target::Commit(sha)) => root.segment("commit")?.segment(match at {
            Ref::Commit(found) => found,
            Ref::Branch(_) | Ref::None => sha.as_str(),
        }),
        Some(Target::Path { path, line }) => {
            let tree = match at {
                Ref::Commit(sha) => root.path("src/commit").segment(sha)?,
                Ref::Branch(b) => root.path("src/branch").segment(b)?,
                // Unreachable from `run`, which always resolves a ref for a path; a direct
                // caller gets the branchless route rather than a panic.
                Ref::None => root.segment("src")?,
            };
            let page = tree.path(&tree_path(path, cwd)?);
            Ok(match line {
                Some(l) => page.fragment(&format!("L{l}")),
                None => page,
            })
        }
        None => match at {
            Ref::Commit(sha) => root.segment("commit")?.segment(sha),
            Ref::Branch(b) => root.path("src/branch").segment(b),
            Ref::None => Ok(root),
        },
    }
}

/// Split `src/main.rs:120` into its path and line number.
///
/// A colon that is not followed by digits is left in the path: Windows-style `C:` cannot appear
/// in a repository path, but a file legitimately can be called `notes:draft.md`.
fn split_line(target: &str) -> (&str, Option<u32>) {
    match target.rsplit_once(':') {
        Some((path, line))
            if !line.is_empty() && line.bytes().all(|b| b.is_ascii_digit()) && !path.is_empty() =>
        {
            // Lines are numbered from 1: `:0` names no line, so it stays part of the path.
            match line.parse() {
                Ok(0) | Err(_) => (target, None),
                Ok(n) => (path, Some(n)),
            }
        }
        _ => (target, None),
    }
}

/// A file path as typed, encoded as a path from the repository root: `.` and empty segments
/// dropped, and each `..` taking away the segment before it. `./README.md` and `docs/./x` name files
/// as plainly as `README.md` and `docs/x` do, and `browse` sends no request that a dot segment
/// could redirect, so they are resolved here rather than refused as a request path is.
///
/// A path that starts at `.` or `..` is read from `cwd`, the working directory's place in the
/// checkout ([`working_dir`]); any other path is from the repository root.
///
/// # Errors
///
/// A usage error for a path whose `..` climbs above the repository root, where no file of the
/// repository is.
fn tree_path(path: &str, cwd: &str) -> Result<String> {
    let base = if starts_at_a_dot(path) { cwd } else { "" };
    let mut kept: Vec<&str> = Vec::new();
    for seg in base.split('/').chain(path.split('/')) {
        match seg {
            "" | "." => {}
            ".." => {
                if kept.pop().is_none() {
                    return Err(support::usage(format!(
                        "{path:?} climbs above the repository root with `..`; name a file or \
                         directory inside the repository"
                    )));
                }
            }
            name => kept.push(name),
        }
    }
    Ok(encode::path_like(&kept.join("/"))?.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "https://git.example.org/perf3ct/fjo";

    fn args(target: Option<&str>) -> Args {
        Args {
            target: target.map(|t| t.parse().unwrap()),
            sections: Sections::default(),
            no_browser: true,
            branch: None,
            commit: None,
        }
    }

    fn url(a: &Args, at: &Ref) -> String {
        build_url(WebUrl::from_server(ROOT), a, at, "").unwrap().to_string()
    }

    /// Every documented target, in one table. Bug this prevents: a flag that parses and then
    /// opens the repository root, which looks like it worked.
    #[test]
    fn every_target_flag_has_its_own_route() {
        /// One `--flag` setter, so the table below is readable at a glance.
        type SetFlag = fn(&mut Sections);

        assert_eq!(url(&args(None), &Ref::None), ROOT);
        let flags: [(SetFlag, &str); 12] = [
            (|s| s.settings = true, "/settings"),
            (|s| s.wiki = true, "/wiki"),
            (|s| s.releases = true, "/releases"),
            (|s| s.actions = true, "/actions"),
            (|s| s.issues = true, "/issues"),
            (|s| s.pulls = true, "/pulls"),
            (|s| s.commits = true, "/commits/branch/main"),
            (|s| s.branches = true, "/branches"),
            (|s| s.activity = true, "/activity"),
            (|s| s.labels = true, "/labels"),
            (|s| s.milestones = true, "/milestones"),
            (|s| s.projects = true, "/projects"),
        ];
        for (set, suffix) in flags {
            let mut one = args(None);
            set(&mut one.sections);
            assert_eq!(url(&one, &Ref::Branch("main".into())), format!("{ROOT}{suffix}"));
        }
    }

    #[test]
    fn commits_follow_the_branch_flag() {
        let mut a = args(None);
        a.sections.commits = true;
        assert_eq!(
            url(&a, &Ref::Branch("feat/x".into())),
            format!("{ROOT}/commits/branch/feat%2Fx")
        );
        assert_eq!(
            url(&a, &Ref::Commit("abc1234".into())),
            format!("{ROOT}/commits/commit/abc1234")
        );
    }

    /// A bare number is an issue *or* a pull request: Forgejo redirects, and the two share one
    /// numbering sequence. Bug this prevents: guessing `/pulls/42` for a number that is an issue,
    /// which 404s.
    #[test]
    fn a_number_opens_the_shared_issue_route() {
        assert_eq!(url(&args(Some("42")), &Ref::None), format!("{ROOT}/issues/42"));
    }

    #[test]
    fn an_all_digit_target_is_still_a_number() {
        assert_eq!("1234567".parse::<Target>().unwrap(), Target::Number(IssueIndex::new(1234567)));
        assert_eq!("#42".parse::<Target>().unwrap(), Target::Number(IssueIndex::new(42)));
        assert!("0".parse::<Target>().is_err());
        assert!("#0".parse::<Target>().is_err());
    }

    #[test]
    fn a_bare_sha_opens_the_commit() {
        let a = args(Some("3F2a9c1"));
        assert_eq!(url(&a, &Ref::None), format!("{ROOT}/commit/3f2a9c1"));
    }

    /// A file named like a commit id is reachable, as `./abc1234`, and a name with a dot is a
    /// path however hex it looks.
    #[test]
    fn a_dotted_hex_name_is_a_path() {
        for (typed, path) in
            [("cafe.babe", "cafe.babe"), ("./abc1234", "./abc1234"), ("dead", "dead")]
        {
            assert_eq!(
                typed.parse::<Target>().unwrap(),
                Target::Path { path: path.to_owned(), line: None },
                "{typed}"
            );
        }
        assert!("".parse::<Target>().is_err());
    }

    #[test]
    fn a_path_is_anchored_to_a_branch_a_commit_and_a_line() {
        let a = args(Some("crates/fjo/src/main.rs"));
        assert_eq!(
            url(&a, &Ref::Branch("main".into())),
            format!("{ROOT}/src/branch/main/crates/fjo/src/main.rs")
        );
        assert_eq!(
            url(&a, &Ref::Commit("deadbeef".into())),
            format!("{ROOT}/src/commit/deadbeef/crates/fjo/src/main.rs")
        );
        let a = args(Some("src/main.rs:120"));
        assert_eq!(
            url(&a, &Ref::Branch("main".into())),
            format!("{ROOT}/src/branch/main/src/main.rs#L120")
        );
    }

    /// Bug this prevents: percent-encoding a path's slashes (which turns a file URL into a 404),
    /// or *not* encoding a space or `#` in a branch or file name (which truncates the URL).
    #[test]
    fn slashes_survive_encoding_but_spaces_do_not() {
        let a = args(Some("docs/release notes.md"));
        assert_eq!(
            url(&a, &Ref::Branch("feature/new thing".into())),
            format!("{ROOT}/src/branch/feature%2Fnew%20thing/docs/release%20notes.md")
        );
    }

    #[test]
    fn a_line_suffix_is_only_a_line_when_it_is_digits() {
        assert_eq!(split_line("a/b.rs:12"), ("a/b.rs", Some(12)));
        assert_eq!(split_line("notes:draft.md"), ("notes:draft.md", None));
        assert_eq!(split_line("a/b.rs:"), ("a/b.rs:", None));
        assert_eq!(split_line("a/b.rs:0"), ("a/b.rs:0", None));
    }

    /// Bug this prevents: `fjo browse ./README.md`, `.` and `docs/./x` refused as if they were
    /// request paths. Nothing is sent, so the path is resolved, not refused, unless it leaves
    /// the repository.
    #[test]
    fn a_dot_segment_in_a_path_is_resolved_locally() {
        let main = Ref::Branch("main".into());
        let tree = format!("{ROOT}/src/branch/main");
        assert_eq!(url(&args(Some("./README.md")), &main), format!("{tree}/README.md"));
        assert_eq!(url(&args(Some("docs/./x")), &main), format!("{tree}/docs/x"));
        assert_eq!(url(&args(Some("docs//x/")), &main), format!("{tree}/docs/x"));
        assert_eq!(url(&args(Some("docs/a/../x.md:3")), &main), format!("{tree}/docs/x.md#L3"));
        assert_eq!(url(&args(Some(".")), &main), tree);
        assert_eq!(tree_path("a/b/../../c", "").unwrap(), "c");
        // Only a path that starts at a dot is read from the working directory.
        assert_eq!(tree_path("./x", "docs/").unwrap(), "docs/x");
        assert_eq!(tree_path("..", "docs/a/").unwrap(), "docs");
        assert_eq!(tree_path("x", "docs/").unwrap(), "x");
        assert_eq!(tree_path("a/../x", "docs/").unwrap(), "x");
        for climbs in ["..", "../x", "a/../../x", "./.."] {
            let e = tree_path(climbs, "").expect_err(climbs);
            assert_eq!(e.exit_code(), 2, "{climbs}");
            assert!(e.to_string().contains("repository root"), "{climbs}: {e}");
        }
    }

    /// Bug this prevents: `browse` starting the platform's browser whatever `browser` in
    /// `config.toml` says. The one named here does not exist, so the refusal shows it was used.
    #[test]
    fn the_configured_browser_is_the_one_started() {
        use crate::cmd::support::testing;
        crate::runtime::testing::draw_for(crate::output::Term::tty(80));
        crate::runtime::testing::configure("browser", "fjo-test-no-such-browser");
        let e = testing::run_argv(
            &["browse", "-R", "o/r"],
            std::sync::Arc::new(testing::transport()),
            forgejo_core::context::git::FakeGit::not_a_repo,
        )
        .unwrap_err();
        assert_eq!(e.exit_code(), 2);
        assert!(e.to_string().contains("could not open a browser for https://"), "{e}");
        assert!(e.to_string().contains("/o/r"), "{e}");
    }

    /// `-n` prints a URL to stdout and opens nothing. The "opens nothing" half cannot be asserted
    /// from in-process (there is no browser to observe), so it is asserted in
    /// `tests/porcelain.rs`, which runs the binary with `BROWSER` pointed at a script that would
    /// leave a file behind.
    #[test]
    fn no_browser_is_the_default_for_these_tests() {
        assert!(args(None).no_browser);
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::{Canned, FakeTransport};

    use crate::cmd::support::testing as t;

    /// What `-n` prints, and what the output flags do to it.
    #[test]
    fn the_address_in_every_output_mode() {
        let runs: [&[&str]; 9] = [
            &["browse", "-n"],
            &["browse", "-n", "42"],
            &["browse", "-n", "--releases"],
            &["browse", "-n", "--labels"],
            &["browse", "-n", "abc1234"],
            &["browse", "-n", "--commits", "-b", "main"],
            &["browse", "-n", "--json"],
            &["browse", "-n", "--json", "url"],
            &["browse", "-n", "--jq", "."],
        ];
        insta::assert_snapshot!(t::output_report(&runs, &Arc::new(t::transport()), t::checkout));
    }

    /// Bug this prevents: `-n --output FILE` printing the address on stdout and leaving the file
    /// alone, unlike every other command's result.
    #[test]
    fn the_address_honours_output() {
        let (printed, saved) =
            t::printed_and_saved(&["browse", "-n", "42"], &Arc::new(t::transport()), t::checkout);
        assert_eq!(printed, "https://forge.test/o/r/issues/42\n");
        assert_eq!(saved, printed);
    }

    /// Bug this prevents: `fjo browse` in a pipe (or a script) launching a browser nobody sees
    /// and blocking until it exits, where every other `--web` prints the address instead.
    #[test]
    fn without_a_terminal_the_address_is_printed_rather_than_opened() {
        let (result, printed) =
            t::run_captured(&["browse", "42"], Arc::new(t::transport()), t::checkout);
        result.expect("nothing to open");
        assert_eq!(printed, "https://forge.test/o/r/issues/42\n");
        let (result, printed) = t::run_captured(
            &["search", "code", "fn main", "--web"],
            Arc::new(t::transport()),
            t::checkout,
        );
        result.expect("nothing to open");
        assert_eq!(printed, "https://forge.test/explore/code?q=fn%20main\n");
    }

    /// Bug this prevents: `browse` and `-w/--web` with no browser to open writing the address on
    /// stdout when `--output` names a file, as if the flag were not there.
    #[test]
    fn without_a_terminal_the_address_honours_output() {
        let pr = r#"{"number":5,"title":"t","state":"open","html_url":"https://forge.test/o/r/pulls/5"}"#;
        let dir = r#"[{"name":"ci.yml","path":".forgejo/workflows/ci.yml","type":"file"}]"#;
        let fake = Arc::new(t::on(
            t::on(
                t::transport(),
                "GET",
                "/api/v1/repos/o/r/contents/.forgejo/workflows",
                forgejo_core::http::transport::Canned::json(200, dir),
            ),
            "GET",
            "/api/v1/repos/o/r/pulls/5",
            forgejo_core::http::transport::Canned::json(200, pr),
        ));
        for (argv, url) in [
            (&["browse", "42"][..], "https://forge.test/o/r/issues/42\n"),
            (
                &["search", "code", "fn main", "--web"][..],
                "https://forge.test/explore/code?q=fn%20main\n",
            ),
            (&["pr", "view", "5", "--web"][..], "https://forge.test/o/r/pulls/5\n"),
            (
                &["workflow", "view", "ci.yml", "--web"][..],
                "https://forge.test/o/r/actions?workflow=ci.yml\n",
            ),
        ] {
            let dir = tempfile::tempdir().expect("a temporary directory");
            let path = dir.path().join("out");
            let path_arg = path.display().to_string();
            let mut with = argv.to_vec();
            with.extend(["--output", path_arg.as_str()]);
            let (result, printed) = t::run_captured(&with, Arc::clone(&fake), t::checkout);
            result.expect("nothing to open");
            assert_eq!(printed, "", "{argv:?}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), url, "{argv:?}");
        }
    }

    /// Bug this prevents: `fjo browse .` run in `docs/` of a checkout opening the repository
    /// root. A path that starts at `.` or `..` is where the shell is, as `gh browse` reads it;
    /// any other path is from the repository root, as before.
    #[test]
    fn a_dot_path_is_read_from_the_working_directory_in_a_checkout() {
        fn in_docs() -> forgejo_core::context::git::FakeGit {
            t::checkout().with_prefix("docs/")
        }
        let tree = "https://forge.test/o/r/src/branch/feature";
        for (target, opened) in [
            (".", format!("{tree}/docs\n")),
            ("./x.md", format!("{tree}/docs/x.md\n")),
            ("./x.md:3", format!("{tree}/docs/x.md#L3\n")),
            ("..", format!("{tree}\n")),
            ("../src/a.rs", format!("{tree}/src/a.rs\n")),
            ("x.md", format!("{tree}/x.md\n")),
        ] {
            let (result, printed) =
                t::run_captured(&["browse", "-n", target], Arc::new(t::transport()), in_docs);
            result.unwrap_or_else(|e| panic!("{target}: {e}"));
            assert_eq!(printed, opened, "{target}");
        }
        let (result, _) =
            t::run_captured(&["browse", "-n", "../.."], Arc::new(t::transport()), in_docs);
        let e = result.expect_err("climbs above the root");
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("repository root"), "{e}");

        // At the root of the checkout, and with `-R` naming the repository rather than the
        // checkout, `.` is the repository root.
        let (result, printed) =
            t::run_captured(&["browse", "-n", "."], Arc::new(t::transport()), t::checkout);
        result.expect("at the root");
        assert_eq!(printed, format!("{tree}\n"));
        let (result, printed) = t::run_captured(
            &["browse", "-n", "./x.md", "-R", "o/r", "--branch", "feature"],
            Arc::new(t::transport()),
            in_docs,
        );
        result.expect("-R");
        assert_eq!(printed, format!("{tree}/x.md\n"));
    }

    /// Bug this prevents: `browse -c HEAD` printing `/commit/HEAD`, a page Forgejo does not have.
    /// The checkout answers for its own repository, the server for any other and for what the
    /// checkout does not know; an id is taken as it is.
    #[test]
    fn a_commit_is_browsed_by_its_id_whatever_named_it() {
        fn knows_it() -> forgejo_core::context::git::FakeGit {
            let answer = forgejo_core::context::git::GitOutput::success();
            t::checkout().with_response(answer.with_stdout(format!("{HERE}\n")))
        }
        fn does_not() -> forgejo_core::context::git::FakeGit {
            let answer = forgejo_core::context::git::GitOutput::failure(128, "fatal: no such ref");
            t::checkout().with_response(answer)
        }
        const HERE: &str = "1111111111111111111111111111111111111111";
        const THERE: &str = "2222222222222222222222222222222222222222";
        let found = Canned::json(200, format!(r#"{{"sha":"{THERE}"}}"#));
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/git/commits/HEAD", found);
        let theirs = Canned::json(200, format!(r#"{{"sha":"{THERE}"}}"#));
        let fake = t::on(fake, "GET", "/api/v1/repos/x/y/git/commits/HEAD", theirs);
        let missing = Canned::json(404, r#"{"message":"not found"}"#);
        let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/o/r/git/commits/v9", missing));

        let run = |argv: &[&str], git| {
            let (result, printed) = t::run_captured(argv, Arc::clone(&fake), git);
            result.map(|()| printed)
        };
        let at = |id: &str| format!("https://forge.test/o/r/commit/{id}\n");
        assert_eq!(run(&["browse", "-c", "HEAD", "-n"], knows_it).unwrap(), at(HERE));
        assert_eq!(fake.call_count(), 0, "the checkout knew");
        assert_eq!(run(&["browse", "-c", "HEAD", "-n"], does_not).unwrap(), at(THERE));
        // Naming the repository checked out here is no other; another one is the server's to say.
        let calls = fake.call_count();
        assert_eq!(run(&["browse", "-c", "HEAD", "-n", "-R", "o/r"], knows_it).unwrap(), at(HERE));
        let back = ["browse", "-c", "HEAD~1", "-n", "-R", "O/R"];
        assert_eq!(run(&back, knows_it).unwrap(), at(HERE).replace("/o/r/", "/O/R/"));
        assert_eq!(fake.call_count(), calls, "the checkout knew, whatever named it");
        assert_eq!(
            run(&["browse", "-c", "HEAD", "-n", "-R", "x/y"], knows_it).unwrap(),
            at(THERE).replace("/o/r/", "/x/y/")
        );
        assert_eq!(
            run(&["browse", "a.rs:3", "-c", "HEAD", "-n"], knows_it).unwrap(),
            format!("https://forge.test/o/r/src/commit/{HERE}/a.rs#L3\n")
        );
        let calls = fake.call_count();
        let whole = THERE.replace('2', "A");
        assert_eq!(
            run(&["browse", "-c", &whole, "-n"], knows_it).unwrap(),
            at(&whole.to_lowercase())
        );
        assert_eq!(fake.call_count(), calls, "a whole id needs no looking up");
        let e = run(&["browse", "-c", "v9", "-n"], does_not).expect_err("no such commit");
        assert_eq!(e.exit_code(), 5, "{e}");
        assert!(e.to_string().contains("v9"), "{e}");
    }

    /// Bug this prevents: `browse -c 20240115`, a tag, opening the page of a commit whose id
    /// starts with those digits. git reads such a name as a branch or a tag first.
    #[test]
    fn a_short_id_may_be_the_name_of_a_branch_or_a_tag() {
        use forgejo_core::context::git::{FakeGit, GitOutput};
        const TAGGED: &str = "1111111111111111111111111111111111111111";
        fn knows_it() -> FakeGit {
            t::checkout().with_response(GitOutput::success().with_stdout(format!("{TAGGED}\n")))
        }
        fn does_not() -> FakeGit {
            t::checkout().with_response(GitOutput::failure(128, "fatal: no such ref"))
        }
        let run = |argv: &[&str], fake: &Arc<FakeTransport>, git| {
            let (result, printed) = t::run_captured(argv, Arc::clone(fake), git);
            result.map(|()| printed)
        };
        let at = |id: &str| format!("https://forge.test/o/r/commit/{id}\n");

        let offline = Arc::new(t::transport());
        let here = ["browse", "-n", "-c", "20240115"];
        assert_eq!(run(&here, &offline, knows_it).unwrap(), at(TAGGED));
        assert_eq!(run(&here, &offline, does_not).unwrap(), at("20240115"), "not fetched, maybe");
        assert_eq!(offline.call_count(), 0, "the checkout is enough");

        let route = "/api/v1/repos/o/r/git/commits/";
        let found = Canned::json(200, format!(r#"{{"sha":"{TAGGED}"}}"#));
        let fake = t::on(t::transport(), "GET", &format!("{route}20240115"), found);
        let missing = Canned::json(404, r#"{"message":"not found"}"#);
        let fake = Arc::new(t::on(fake, "GET", &format!("{route}feed"), missing));
        let there = |rev| ["browse", "-n", "-R", "o/r", "-c", rev];
        assert_eq!(run(&there("20240115"), &fake, FakeGit::not_a_repo).unwrap(), at(TAGGED));
        let e = run(&there("feed"), &fake, FakeGit::not_a_repo).expect_err("no such commit");
        assert_eq!(e.exit_code(), 5, "{e}");
    }

    /// Bug this prevents: `browse -c HEAD~1 -R o/r` failing with the server's bare "no valid ref
    /// or sha". Forgejo looks up names and ids; walking back from one is git's.
    #[test]
    fn a_revision_only_git_can_read_needs_a_checkout() {
        use forgejo_core::context::git::{FakeGit, GitOutput};
        fn does_not() -> FakeGit {
            t::checkout().with_response(GitOutput::failure(128, "fatal: bad revision"))
        }
        let fake = Arc::new(t::transport());
        for rev in ["HEAD~1", "HEAD^", "main~2", "main@{1}", "@", ":/fix"] {
            let there = ["browse", "-n", "-R", "o/r", "-c", rev];
            let e = t::run_captured(&there, Arc::clone(&fake), FakeGit::not_a_repo)
                .0
                .expect_err("nobody to ask");
            assert_eq!(e.exit_code(), 2, "{rev}: {e}");
            assert!(e.to_string().contains("needs a checkout of o/r"), "{rev}: {e}");
            let e = t::run_captured(&["browse", "-n", "-c", rev], Arc::clone(&fake), does_not)
                .0
                .expect_err("the checkout has no such commit");
            assert_eq!(e.exit_code(), 5, "{rev}: {e}");
        }
        assert_eq!(fake.call_count(), 0, "the server cannot answer");
    }

    /// Bug this prevents: `browse 5 -c HEAD` (or `--releases -b main`) quietly opening a page that
    /// has nothing to do with the commit, after asking the server for its id. gh refuses these.
    #[test]
    fn a_ref_is_refused_where_no_page_takes_one() {
        let fake = Arc::new(t::transport());
        for argv in [
            &["browse", "-n", "-R", "o/r", "5", "-c", "HEAD"][..],
            &["browse", "-n", "-R", "o/r", "5", "-b", "main"],
            &["browse", "-n", "-R", "o/r", "--settings", "-c", "HEAD"],
            &["browse", "-n", "-R", "o/r", "--releases", "-b", "main"],
            &["browse", "-n", "-R", "o/r", "--labels", "-b", "main"],
        ] {
            let (result, printed) = t::run_captured(argv, Arc::clone(&fake), t::checkout);
            let e = result.expect_err("two different destinations");
            assert_eq!((e.exit_code(), printed.as_str()), (2, ""), "{argv:?}: {e}");
            let flag = argv[argv.len() - 2];
            let flag = if flag == "-c" { "--commit" } else { "--branch" };
            assert!(e.to_string().contains(flag), "{argv:?}: {e}");
        }
        assert_eq!(fake.call_count(), 0);
    }

    fn missing() -> Canned {
        Canned::json(404, r#"{"message":"not found"}"#)
    }

    /// Bug this prevents: the page of a branch only this checkout has (not pushed, or deleted
    /// after a merge), which is a 404, and another repository's page at this checkout's branch.
    #[test]
    fn the_checked_out_branch_is_used_only_where_the_repository_has_it() {
        use forgejo_core::context::git::FakeGit;
        fn tracking() -> FakeGit {
            t::checkout()
                .with_config("branch.feature.remote", "origin")
                .with_config("branch.feature.merge", "refs/heads/feat/x")
        }
        const BRANCHES: &str = "/api/v1/repos/o/r/branches";
        let server = |has: &[&str]| {
            let mut fake = t::on(
                t::transport(),
                "GET",
                "/api/v1/repos/o/r",
                Canned::json(200, r#"{"default_branch":"trunk"}"#),
            );
            for name in ["feature", "feat%2Fx"] {
                let answer = match has.contains(&name) {
                    true => Canned::json(200, r#"{"name":"b"}"#),
                    false => missing(),
                };
                fake = t::on(fake, "GET", &format!("{BRANCHES}/{name}"), answer);
            }
            Arc::new(fake)
        };
        let argv = ["browse", "-n", "--commits"];
        for (has, git, shown, asked) in [
            (&["feature", "feat%2Fx"][..], tracking as fn() -> FakeGit, "feature", 1),
            (&["feat%2Fx"], tracking, "feat%2Fx", 2),
            (&[], tracking, "trunk", 3),
            (&[], t::checkout, "trunk", 2),
            (&[], FakeGit::not_a_repo, "trunk", 1),
        ] {
            let fake = server(has);
            let with_r = ["browse", "-n", "--commits", "-R", "o/r"];
            let (result, printed) = t::run_captured(&with_r, Arc::clone(&fake), git);
            result.expect("browse");
            assert_eq!(printed, format!("https://forge.test/o/r/commits/branch/{shown}\n"));
            assert_eq!(fake.call_count(), asked, "{:?}", t::requests(&fake));
        }

        // Another repository's branch is not this checkout's to say, whatever the names.
        let fake = Arc::new(t::on(
            t::transport(),
            "GET",
            "/api/v1/repos/x/y",
            Canned::json(200, r#"{"default_branch":"trunk"}"#),
        ));
        let there = ["browse", "-n", "a.rs", "-R", "x/y"];
        let (result, printed) = t::run_captured(&there, Arc::clone(&fake), t::checkout);
        result.expect("browse");
        assert_eq!(printed, "https://forge.test/x/y/src/branch/trunk/a.rs\n");
        assert_eq!(fake.call_count(), 1);

        // A server that cannot answer leaves the checked-out branch, as offline.
        let (result, printed) = t::run_captured(&argv, Arc::new(t::transport()), t::checkout);
        result.expect("browse");
        assert_eq!(printed, "https://forge.test/o/r/commits/branch/feature\n");
    }

    /// Bug this prevents: a private repository read without a token (Forgejo answers 404 for the
    /// branch and the repository alike) taken as "no such branch", so `browse` failed where the
    /// browser, which is signed in, can show the page.
    #[test]
    fn a_repository_the_server_will_not_show_is_not_a_missing_branch() {
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/branches/feature", missing());
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r", missing());
        let fake = Arc::new(t::on(fake, "GET", "/api/v1/repos/x/y", missing()));
        let argv = ["browse", "-n", "--commits"];
        let (result, printed) = t::run_captured(&argv, Arc::clone(&fake), t::checkout);
        result.expect("the checkout's branch");
        assert_eq!(printed, "https://forge.test/o/r/commits/branch/feature\n");

        let other = ["browse", "-n", "--commits", "-R", "x/y"];
        let (result, printed) = t::run_captured(&other, fake, t::checkout);
        let e = result.expect_err("a repository it cannot see");
        assert_eq!((e.exit_code(), printed.as_str()), (5, ""), "{e}");
    }

    /// Bug this prevents: `browse abc1234` opening the page of a commit whose id starts so when
    /// it is the name of a branch or a tag, unlike `browse -c abc1234`.
    #[test]
    fn a_commit_target_is_looked_up_as_commit_is() {
        use forgejo_core::context::git::{FakeGit, GitOutput};
        const FULL: &str = "1111111111111111111111111111111111111111";
        fn knows_it() -> FakeGit {
            t::checkout().with_response(GitOutput::success().with_stdout(format!("{FULL}\n")))
        }
        let offline = Arc::new(t::transport());
        let argv = ["browse", "-n", "abc1234"];
        let (result, printed) = t::run_captured(&argv, Arc::clone(&offline), knows_it);
        result.expect("browse");
        assert_eq!(printed, format!("https://forge.test/o/r/commit/{FULL}\n"));
        assert_eq!(offline.call_count(), 0);

        let e = t::run_captured(&["browse", "-n", "abc1234", "-c", "HEAD"], offline, knows_it)
            .0
            .expect_err("two commits");
        assert_eq!(e.exit_code(), 2, "{e}");
        assert!(e.to_string().contains("./abc1234"), "{e}");
    }

    const WEB_RUNS: &[&[&str]] = &[
        &["browse", "--settings"],
        &["browse", "src/main.rs:12", "--branch", "feat/a b"],
        &["browse", "src/a b#c.rs", "--commit", "abc123"],
        &["issue", "create", "--web", "--title", "a title & more", "-b", "x#y"],
        &["issue", "create", "--web"],
        &["issue", "create", "--web", "-T", "bug", "-m", "v1", "--title", "t"],
        &["issue", "view", "5", "--web"],
        &["issue", "comment", "5", "--web"],
        &["issue", "list", "--web", "-s", "closed"],
        &["issue", "list", "--web", "-S", "a b", "-l", "bug", "-m", "v1", "-A", "@me"],
        &["issue", "list", "--web", "-a", "alice", "-l", "bug", "-l", "docs"],
        &["pr", "list", "--web", "-s", "merged"],
        &["pr", "list", "--web", "-S", "a b", "-l", "docs", "-A", "alice", "-a", "@me"],
        &["pr", "list", "--web", "-l", "nope"],
        &["pr", "create", "--web", "-B", "main", "-H", "feat/x", "--title", "t", "-b", "b"],
        &["pr", "create", "--web", "-B", "main", "-H", "feat/x"],
        &["pr", "view", "5", "--web"],
        &["pr", "checks", "5", "--web"],
        &["repo", "view", "--web"],
        &["repo", "view", "--web", "--ref", "feat/a b"],
        &["repo", "view", "--web", "--ref", "20240115"],
        &["repo", "view", "--web", "--ref", "branch/x"],
        &["repo", "view", "--web", "--ref", "1111111111111111111111111111111111111111"],
        &["repo", "list", "acme", "--web"],
        &["repo", "list", "--web"],
        &["repo", "list", "--web", "--source", "--archived", "--public"],
        &[
            "repo",
            "list",
            "acme",
            "--web",
            "--fork",
            "--no-archived",
            "--private",
            "--topic",
            "c++",
        ],
        &["search", "code", "c++ & go", "--web"],
    ];

    fn web_routes() -> Arc<FakeTransport> {
        let json = |body: &str| Canned::json(200, body);
        let mut fake = t::transport();
        for (path, reply) in [
            ("user", json(r#"{"id":3,"login":"me"}"#)),
            ("users/alice", json(r#"{"id":7,"login":"alice"}"#)),
            (
                "repos/o/r/labels",
                t::one_page(r#"[{"id":11,"name":"bug"},{"id":12,"name":"docs"}]"#),
            ),
            ("orgs/o/labels", Canned::json(404, "{}")),
            ("repos/o/r/milestones", t::one_page(r#"[{"id":21,"title":"v1"}]"#)),
            (
                "repos/o/r/issue_templates",
                json(
                    r#"[{"name":"Bug","file_name":".forgejo/issue_template/bug.md","title":"[bug]","content":"steps","labels":["bug"]}]"#,
                ),
            ),
            ("repos/o/r/git/commits/20240115", json(r#"{"sha":"2222"}"#)),
            ("repos/o/r/git/commits/branch%2Fx", json(r#"{"sha":"3333"}"#)),
            (
                "repos/o/r/pulls/5",
                json(r#"{"number":5,"html_url":"https://forge.test/o/r/pulls/5"}"#),
            ),
            (
                "repos/o/r/issues/5",
                json(r#"{"number":5,"html_url":"https://forge.test/o/r/issues/5"}"#),
            ),
        ] {
            fake = t::on(fake, "GET", &format!("/api/v1/{path}"), reply);
        }
        Arc::new(fake)
    }

    /// The address every `--web` prints in a pipe: the filters and the text the page takes are in
    /// it. Bug this prevents: `pr list --web -A alice` opening everybody's pull requests, and
    /// `pr checks --web` a page Forgejo does not have.
    #[test]
    fn every_web_flag_prints_the_address_it_would_open() {
        insta::assert_snapshot!(t::output_report(WEB_RUNS, &web_routes(), t::checkout));
    }

    /// Bug this prevents: `--web --output F` on a terminal opening the browser and leaving F as
    /// it was, where the same command in a pipe writes the address to it.
    #[test]
    fn a_web_address_goes_to_output_on_a_terminal_too() {
        for argv in WEB_RUNS.iter().filter(|argv| !argv.contains(&"nope")) {
            let (printed, saved) = t::printed_and_saved(argv, &web_routes(), t::checkout);
            assert!(printed.starts_with("https://forge.test/"), "{argv:?}: {printed}");
            assert_eq!(saved, printed, "{argv:?}");
        }
    }
}
