//! `fjo pr diff` — the diff, with escape sequences defanged: see [`crate::cmd::diff_view`].
//!
//! Note that `--color` is the **global** flag: it already means "when to colourise", it is
//! propagated into every command, and declaring a second `--color` here would be a duplicate long
//! name, which clap answers with a panic. So `fjo pr diff --color never` works, and there is no
//! per-command flag to keep in step with it.

use std::io::Write as _;

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::http::{Request, encode};
use forgejo_core::types::sha::abbreviate;

use futures::StreamExt;

use super::common;
use super::review::last_look::Heads;
use crate::args::PrSelector;
use crate::cmd::diff_view::{self, DiffFilterArgs, Look, Summary};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Show a pull request diff.

On a terminal, and in colour, escape sequences are displayed as caret notation.
--allow-escape-sequences disables this protection; use it only for trusted content.
A pipe or an --output file gets the exact bytes of the diff.
Color is controlled by the global --color option.

--path and --exclude keep or leave out files: a file, a directory/, or a glob
('*.rs' is every Rust file, 'src/*.rs' only those directly in src). What is left
still applies with git apply. --name-only, --name-status and --stat list the files
instead. None of them goes with --patch.

  fjo pr diff
  fjo pr diff 42 --name-only
  fjo pr diff --path src/ --exclude '*.lock' --stat
  fjo pr diff --patch > change.patch
  fjo pr diff --color always | less -R")]
pub struct Args {
    /// Pull request number, URL, or branch. Defaults to the branch you are on
    #[arg(value_name = "PR")]
    pub pr: Option<PrSelector>,

    #[command(flatten)]
    pub filter: DiffFilterArgs,

    /// Produce a `git am`-applicable patch rather than a diff
    #[arg(long)]
    pub patch: bool,

    /// Include binary file changes, so the diff applies with `git apply`
    #[arg(long)]
    pub binary: bool,

    /// Print escape sequences in the diff verbatim. See this command's help for why you would not
    #[arg(long)]
    pub allow_escape_sequences: bool,

    /// Open the changed files in a browser
    #[arg(short = 'w', long, conflicts_with_all = [
        "patch", "binary", "paths", "exclude", "name_only", "name_status", "stat",
        "allow_escape_sequences",
    ])]
    pub web: bool,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    if args.allow_escape_sequences {
        crate::session::allow_escapes();
    }
    let api = support::api(rt);
    let found = common::find(rt, globals, &api, args.pr.as_ref()).await?;
    let look = Look::new(emit.term(), args.allow_escape_sequences);
    if args.web {
        let page = support::WebUrl::from_server(&found.pr.html_url).segment("files")?;
        return support::Interact::of(rt).open(&page);
    }
    of_the_head(&api, &found).await;
    // Of the whole pull request, the names `fjo pr files` lists. Of a part of it, they come from
    // the diff, which has both names of a file that moved for the filter to match.
    if args.filter.summary() == Summary::NameOnly && args.filter.filter().is_empty() {
        let query = forgejo_client::query::RepoGetPullRequestFilesQuery::default();
        let mut stream = api.repo().get_pull_request_files(
            &found.slug.owner,
            &found.slug.name,
            found.index(),
            &query,
        );
        let mut out = emit.whole()?;
        while let Some(item) = stream.next().await {
            // A name can hold an escape sequence as a hunk can, and a line end besides.
            let file = item?;
            writeln!(out, "{}", diff_view::quoted(&file.filename))?;
            out.flush()?;
        }
        return Ok(out.finish()?);
    }

    let mut query = forgejo_client::query::RepoDownloadPullDiffOrPatchQuery::default();
    if args.binary {
        query = query.with_binary(true);
    }
    let path = format!(
        "/repos/{}/{}/pulls/{}.{}",
        encode::seg(&found.slug.owner)?,
        encode::seg(&found.slug.name)?,
        found.index(),
        diff_view::kind(args.patch),
    );
    diff_view::show(rt, emit, query.apply(Request::get(path)), &args.filter, look).await
}

/// Say so when what is shown is not the diff of the head: Forgejo moves its own ref of a pull request
/// a little after a push ([`super::review::last_look`]), and a review sent on the strength of this
/// diff would be of the newer commit. That it cannot be told is no reason not to show the diff.
async fn of_the_head(api: &forgejo_client::Api, found: &common::Found) {
    let Ok(heads) = Heads::settled(api, &found.slug, &found.pr).await else { return };
    if !heads.differ() {
        return;
    }
    let short = |sha: &Option<String>| {
        sha.as_deref().map_or("another commit", |sha| abbreviate(sha, 10)).to_owned()
    };
    support::warn(&format!(
        "this is the diff of {}, and the head of #{} is {}: Forgejo has not caught up with the push",
        short(&heads.own),
        found.pr.number,
        short(&heads.branch)
    ));
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `--name-only` and `--patch` are two different outputs; accepting both would silently pick one.
    #[test]
    fn name_only_and_patch_are_mutually_exclusive() {
        #[derive(clap::Parser)]
        struct Harness {
            #[command(flatten)]
            args: Args,
        }
        assert!(
            <Harness as clap::Parser>::try_parse_from(["fjo", "--name-only", "--patch"]).is_err()
        );
    }

    /// `--web` opens the files page and prints nothing, so every flag that shapes the
    /// diff beside it would be silently dropped: refused at parse time instead.
    #[test]
    fn web_refuses_the_flags_it_would_ignore() {
        use clap::Parser;
        let base = ["fjo", "pr", "diff", "5", "-w"];
        for extra in [
            &["--patch"][..],
            &["--binary"],
            &["--path", "src/"],
            &["--exclude", "*.lock"],
            &["--name-only"],
            &["--name-status"],
            &["--stat"],
            &["--allow-escape-sequences"],
        ] {
            let argv: Vec<&str> = base.iter().chain(extra).copied().collect();
            let Err(e) = crate::cli::Cli::try_parse_from(&argv) else {
                panic!("{extra:?} with --web parses");
            };
            assert_eq!(e.exit_code(), 2, "{extra:?}");
        }
        assert!(crate::cli::Cli::try_parse_from(base).is_ok());
    }

    /// A pull request whose diff touches `a.rs`, `docs/x.md` and `b.txt`.
    fn forge() -> std::sync::Arc<forgejo_core::http::FakeTransport> {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let pr = r#"{"number":7,"state":"open","html_url":"https://forge.test/o/r/pulls/7"}"#;
        let diff = "diff --git a/a.rs b/a.rs\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-x\n+y\n\
                    diff --git a/docs/x.md b/docs/x.md\n--- a/docs/x.md\n+++ b/docs/x.md\n@@ -1 +1,2 @@\n x\n+z\n\
                    diff --git a/b.txt b/b.txt\nnew file mode 100644\n--- /dev/null\n+++ b/b.txt\n@@ -0,0 +1 @@\n+b\n";
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/pulls/7", Canned::json(200, pr));
        std::sync::Arc::new(t::on(
            fake,
            "GET",
            "/api/v1/repos/o/r/pulls/7.diff",
            Canned::text(200, diff),
        ))
    }

    #[test]
    fn path_exclude_and_summaries_reach_the_pr_diff() {
        use crate::cmd::support::testing as t;
        let run = |extra: &[&str]| {
            let mut argv = vec!["pr", "diff", "7", "-R", "o/r"];
            argv.extend_from_slice(extra);
            let (result, out) = t::run_captured(&argv, forge(), t::checkout);
            result.unwrap_or_else(|e| panic!("{extra:?}: {e}"));
            out
        };
        assert_eq!(run(&["--path", "*.rs", "--name-only"]), "a.rs\n");
        assert_eq!(run(&["--exclude", "docs/", "--name-status"]), "M\ta.rs\nA\tb.txt\n");
        assert!(run(&["--path", "docs/"]).starts_with("diff --git a/docs/x.md"));
        assert!(run(&["--stat"]).ends_with(" 3 files changed, 3 insertions(+), 1 deletion(-)\n"));
    }

    /// Bug this prevents: an approval of the head on the strength of an older diff, which Forgejo
    /// serves for a while after a push.
    #[test]
    fn a_diff_that_is_not_of_the_head_says_so() {
        use crate::cmd::support::testing as t;
        use forgejo_core::http::transport::Canned;
        let at = |own: &str, state: &str| {
            let pr = format!(
                r#"{{"number":7,"state":"{state}","head":{{"sha":"{}"}}}}"#,
                "b".repeat(40)
            );
            let own = format!(
                r#"[{{"ref":"refs/pull/7/head","object":{{"sha":"{}"}}}}]"#,
                own.repeat(40)
            );
            let fake = t::transport();
            let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/7", Canned::json(200, pr));
            let own = Canned::json(200, own);
            let fake = t::on(fake, "GET", "/api/v1/repos/o/r/git/refs/pull/7/head", own);
            let diff = Canned::text(200, "diff --git a/a b/a\n");
            let fake = t::on(fake, "GET", "/api/v1/repos/o/r/pulls/7.diff", diff);
            let fake = std::sync::Arc::new(fake);
            let said = t::run_both(&["pr", "diff", "7", "-R", "o/r"], &fake, t::checkout);
            said.result.unwrap();
            assert!(said.out.starts_with("diff --git"), "{}", said.out);
            said.err
        };
        let said = at("a", "open");
        assert!(
            said.contains("this is the diff of aaaaaaaaaa, and the head of #7 is bbbbbbbbbb"),
            "{said}"
        );
        assert_eq!(at("b", "open"), "");
        assert_eq!(at("a", "closed"), "");
    }

    #[test]
    fn a_filter_does_not_apply_to_a_patch() {
        let err = crate::cli::command()
            .try_get_matches_from(["fjo", "pr", "diff", "7", "--patch", "--path", "a.rs"])
            .expect_err("filters apply to diffs");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }
}
