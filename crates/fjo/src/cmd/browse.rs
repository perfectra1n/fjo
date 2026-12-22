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
//!   down. The exceptions are what only a checkout or the server knows: the default branch, for a
//!   file path with no branch given, and the commit a name or a short id stands for.
//! * **A number opens `/issues/{n}`.** Forgejo redirects that to `/pulls/{n}` when the index
//!   belongs to a pull request, so one flag-free form covers both — and it matches the fact that
//!   issues and pull requests share one numbering sequence.

use clap::Args as ClapArgs;
use forgejo_core::context::{RepoContext, RepoSource};
use forgejo_core::error::{Resource, Result};
use forgejo_core::http::encode;
use forgejo_core::types::CommitSha;

use crate::cmd::support::{self, Emit, FieldTable, Prepared, WebUrl};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct Args {
    /// An issue or pull request number (`42`), or a file path (`src/main.rs`, `src/main.rs:120`)
    #[arg(value_name = "NUMBER | PATH", value_parser = crate::args::repo_path)]
    pub target: Option<String>,

    /// Open the repository's settings
    #[arg(long, group = "where")]
    pub settings: bool,
    /// Open the wiki
    #[arg(long, group = "where")]
    pub wiki: bool,
    /// Open the releases
    #[arg(long, group = "where")]
    pub releases: bool,
    /// Open the Actions runs
    #[arg(long, group = "where")]
    pub actions: bool,
    /// Open the issues
    #[arg(long, group = "where")]
    pub issues: bool,
    /// Open the pull requests
    #[arg(long, group = "where")]
    pub pulls: bool,

    /// Print the URL instead of opening it
    #[arg(short = 'n', long = "no-browser")]
    pub no_browser: bool,
    /// Browse a branch other than the current one
    #[arg(short = 'b', long, value_name = "BRANCH", value_parser = crate::args::ref_name, conflicts_with = "commit")]
    pub branch: Option<String>,
    /// Browse one commit: an id, or anything that names one, such as `HEAD` or a tag
    #[arg(short = 'c', long, value_name = "SHA", value_parser = crate::args::ref_name)]
    pub commit: Option<String>,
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
        let cwd = working_dir(rt, &repo.source, args.target.as_deref())?;
        let root = WebUrl::root(rt).repo(&repo.slug)?;
        let url = build_url(root, args, &resolve_ref(rt, args, repo).await?, &cwd)?;
        if args.no_browser {
            // On stdout, with a newline: this is the command's *result*, meant for `$(…)`.
            return emit.line(url.as_str());
        }
        support::Interact::of(rt).open(&url)
    })
}

/// Refuse arguments that name two pages. A branch or a commit is one of the code alone: opening an
/// issue, or the releases, as if it had not been given would hide that it changed nothing.
fn one_destination(args: &Args) -> Result<()> {
    let page = [
        ("--settings", args.settings),
        ("--wiki", args.wiki),
        ("--releases", args.releases),
        ("--actions", args.actions),
        ("--issues", args.issues),
        ("--pulls", args.pulls),
    ]
    .into_iter()
    .find_map(|(flag, given)| given.then_some(flag));
    if let (Some(t), Some(_)) = (&args.target, page) {
        return Err(support::usage(format!(
            "{t:?} and a target flag are two different destinations; pass one or the other"
        )));
    }
    let at = args.commit.as_ref().map(|_| "--commit").or(args.branch.as_ref().map(|_| "--branch"));
    let number = args.target.as_deref().filter(|t| !looks_like_path(Some(t)));
    match (at, page.or(number)) {
        (Some(at), Some(page)) => Err(support::usage(format!(
            "{at} opens the code there, and {page} opens a page that is the same at every commit; \
             pass one or the other"
        ))),
        _ => Ok(()),
    }
}

/// Which branch or commit a file path is relative to.
///
/// Order: `--commit`, `--branch`, the branch currently checked out in a checkout of the
/// repository, the repository's default
/// branch. Only the last of these costs a request, and it is reached only when someone browses a
/// file from outside a checkout — otherwise the command stays offline.
async fn resolve_ref(rt: &Runtime, args: &Args, repo: &RepoContext) -> Result<Ref> {
    if let Some(rev) = &args.commit {
        return Ok(Ref::Commit(commit_id(rt, rev, repo).await?));
    }
    if let Some(b) = &args.branch {
        return Ok(Ref::Branch(b.clone()));
    }
    // Only a file path is ref-relative; every other target is a repository-level page, and
    // shelling out to `git` for one would be pure cost.
    if !looks_like_path(args.target.as_deref()) {
        return Ok(Ref::None);
    }
    let branch =
        support::resolve::current_or_default_branch(rt.git(), &support::api(rt), repo).await?;
    Ok(Ref::Branch(branch))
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
fn working_dir(rt: &Runtime, source: &RepoSource, target: Option<&str>) -> Result<String> {
    if !source.is_checkout() || !target.is_some_and(|t| starts_at_a_dot(split_line(t).0)) {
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
    if args.settings {
        return root.segment("settings");
    }
    if args.wiki {
        return root.segment("wiki");
    }
    if args.releases {
        return root.segment("releases");
    }
    if args.actions {
        return root.segment("actions");
    }
    if args.issues {
        return root.segment("issues");
    }
    if args.pulls {
        return root.segment("pulls");
    }

    match args.target.as_deref() {
        // Issues and pull requests share one numbering sequence, and Forgejo redirects
        // `/issues/{n}` to the pull request when that is what `n` is.
        Some(t) if t.chars().all(|c| c.is_ascii_digit()) && !t.is_empty() => {
            root.segment("issues")?.segment(t)
        }
        Some(t) => {
            let (path, line) = split_line(t);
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
fn split_line(target: &str) -> (&str, Option<&str>) {
    match target.rsplit_once(':') {
        Some((path, line))
            if !line.is_empty() && line.chars().all(|c| c.is_ascii_digit()) && !path.is_empty() =>
        {
            (path, Some(line))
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

fn looks_like_path(target: Option<&str>) -> bool {
    match target {
        None => false,
        // A non-empty run of digits is an issue or pull request number; anything else,
        // including the empty string, is treated as a path.
        Some(t) => t.is_empty() || !t.chars().all(|c| c.is_ascii_digit()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = "https://git.example.org/perf3ct/fjo";

    fn args(target: Option<&str>) -> Args {
        Args {
            target: target.map(str::to_owned),
            settings: false,
            wiki: false,
            releases: false,
            actions: false,
            issues: false,
            pulls: false,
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
        type SetFlag = fn(&mut Args);

        assert_eq!(url(&args(None), &Ref::None), ROOT);
        let flags: [(SetFlag, &str); 6] = [
            (|a| a.settings = true, "/settings"),
            (|a| a.wiki = true, "/wiki"),
            (|a| a.releases = true, "/releases"),
            (|a| a.actions = true, "/actions"),
            (|a| a.issues = true, "/issues"),
            (|a| a.pulls = true, "/pulls"),
        ];
        for (set, suffix) in flags {
            let mut one = args(None);
            set(&mut one);
            assert_eq!(url(&one, &Ref::None), format!("{ROOT}{suffix}"));
        }
    }

    /// A bare number is an issue *or* a pull request: Forgejo redirects, and the two share one
    /// numbering sequence. Bug this prevents: guessing `/pulls/42` for a number that is an issue,
    /// which 404s.
    #[test]
    fn a_number_opens_the_shared_issue_route() {
        assert_eq!(url(&args(Some("42")), &Ref::None), format!("{ROOT}/issues/42"));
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
        assert_eq!(split_line("a/b.rs:12"), ("a/b.rs", Some("12")));
        assert_eq!(split_line("notes:draft.md"), ("notes:draft.md", None));
        assert_eq!(split_line("a/b.rs:"), ("a/b.rs:", None));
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

    /// Bug this prevents: resolving a branch (a `git` subprocess, or an API call for the default
    /// branch) for a target that does not need one — `fjo browse --releases` must be offline.
    #[test]
    fn only_a_file_path_needs_a_ref() {
        assert!(looks_like_path(Some("src/main.rs")));
        assert!(!looks_like_path(Some("42")));
        assert!(!looks_like_path(None));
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
        let runs: [&[&str]; 6] = [
            &["browse", "-n"],
            &["browse", "-n", "42"],
            &["browse", "-n", "--releases"],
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
