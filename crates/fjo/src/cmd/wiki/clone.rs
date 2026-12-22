//! `fjo wiki clone`: the git repository a wiki is kept in.
//!
//! The protocol, the credentials and the TLS settings are those of `fjo repo clone`, whose
//! `clone_url` this is with the wiki's own addresses.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::Args as ClapArgs;
use forgejo_client::Api;
use forgejo_core::Result;
use forgejo_core::error::Error;
use forgejo_core::http::Paging;
use forgejo_core::types::{RepoSlug, written_as_ssh_remote, written_as_url};
use forgejo_model::Repository;

use crate::cmd::repo::clone::clone_url;
use crate::cmd::repo::protocol::ProtocolArgs;
use crate::cmd::support;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Clone the git repository of a wiki.

Every page is a Markdown file in it, and a push to it changes the wiki. The protocol and the
credentials are those of `fjo repo clone`. Arguments after -- are passed to git clone.

  fjo wiki clone
  fjo wiki clone -R them/proj ~/src/proj-wiki
  fjo wiki clone --ssh -- --depth 1")]
pub struct Args {
    /// Directory to clone into. Defaults to the repository name with .wiki after it
    #[arg(value_name = "DIRECTORY")]
    pub directory: Option<PathBuf>,

    #[command(flatten)]
    pub protocol: ProtocolArgs,

    /// Extra arguments for `git clone`
    #[arg(last = true, value_name = "GIT-ARGS")]
    pub git_args: Vec<OsString>,
}

/// Refuse a repository where the directory goes: git would make a directory called `https:`.
pub fn check(args: &Args) -> Result<()> {
    let Some(given) = args.directory.as_ref().and_then(|dir| dir.to_str()) else { return Ok(()) };
    if written_as_url(given) || written_as_ssh_remote(given) {
        return Err(support::usage(
            "the argument is the directory to clone into; name the repository with -R, as \
             OWNER/NAME or its URL",
        ));
    }
    Ok(())
}

pub async fn run(rt: &Runtime, api: &Api, slug: &RepoSlug, args: &Args) -> Result<()> {
    let repo = api.repo().get(&slug.owner, &slug.name).await?;
    has_a_wiki(api, slug, &repo).await?;
    rt.learn_instance_root(&repo);
    let wiki = Repository {
        clone_url: repo.wiki_clone_url.clone(),
        ssh_url: repo.wiki_ssh_url.clone(),
        ..Repository::default()
    };
    let url = args.protocol.url_of(rt, &wiki);
    let dir = args.directory.clone().unwrap_or_else(|| format!("{}.wiki", repo.name).into());
    clone_url(rt, &url, dir, args.git_args.iter().cloned())?;
    Ok(())
}

/// Refuse a repository with no wiki to clone, saying which kind of nothing it is.
async fn has_a_wiki(api: &Api, slug: &RepoSlug, repo: &Repository) -> Result<()> {
    if let Some(outside) = &repo.external_wiki {
        return Err(no_wiki(
            slug,
            format!(
                "The wiki of {slug} is kept elsewhere, at {}, which Forgejo only links to.",
                outside.external_wiki_url.as_deref().unwrap_or("an address it does not give")
            ),
        ));
    }
    if !repo.has_wiki {
        let enable = support::command("repo edit").operand(&slug.to_string()).flag("--enable-wiki");
        return Err(no_wiki(slug, format!("The wiki is switched off. `{enable}` switches it on.")));
    }
    if has_pages(api, slug, repo).await? {
        return Ok(());
    }
    let create = support::command("wiki create TITLE -b TEXT").with_repo(slug);
    Err(no_wiki(
        slug,
        format!("The wiki has no pages, so there is no repository yet. `{create}` makes both."),
    ))
}

/// Whether the built-in wiki of `repo` has a page, and with it a git repository.
pub(crate) async fn has_pages(api: &Api, slug: &RepoSlug, repo: &Repository) -> Result<bool> {
    if repo.has_wiki_contents {
        return Ok(true);
    }
    // A Forgejo from before `has_wiki_contents` says nothing about it.
    let query = forgejo_client::query::RepoGetWikiPagesQuery::default();
    let one = Paging::limit(1);
    match api.repo().get_wiki_pages_page(&slug.owner, &slug.name, &query, one).await {
        Ok((pages, _)) => Ok(!pages.is_empty()),
        Err(e) if e.answered_not_found() => Ok(false),
        Err(e) => Err(e),
    }
}

fn no_wiki(slug: &RepoSlug, why: String) -> Error {
    support::not_found(forgejo_core::error::Resource::Other("wiki"), slug, slug).with_advice(why)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::context::git::FakeGit;
    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    thread_local!(static GIT: FakeGit = FakeGit::repo());

    /// `fjo wiki clone <argv>` where the server answers `repo` for o/r and `pages` for its wiki:
    /// how it ended, and the git commands it ran.
    fn cloned(argv: &[&str], repo: &str, pages: Canned) -> (forgejo_core::Result<()>, String) {
        let before = GIT.with(|git| git.command_lines().len());
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r", Canned::json(200, repo));
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r/wiki/pages", pages);
        let argv = [&["wiki", "clone"], argv].concat();
        let result = t::run_argv(&argv, Arc::new(fake), || GIT.with(Clone::clone));
        (result, GIT.with(|git| git.command_lines()[before..].join("\n")))
    }

    fn repo(fields: &str) -> String {
        format!(
            r#"{{"name":"r","full_name":"o/r","clone_url":"https://forge.test/o/r.git",
            "wiki_clone_url":"https://forge.test/o/r.wiki.git",
            "wiki_ssh_url":"git@forge.test:o/r.wiki.git",{fields}}}"#
        )
    }

    fn none() -> Canned {
        Canned::json(404, r#"{"message":"not found"}"#)
    }

    #[test]
    fn the_wiki_is_cloned_by_its_own_address() {
        let there = repo(r#""has_wiki":true,"has_wiki_contents":true"#);
        for (argv, wants) in [
            (&["-R", "o/r"][..], "clone https://forge.test/o/r.wiki.git r.wiki"),
            (
                &["-R", "o/r", "--ssh", "docs", "--", "--depth", "1"],
                "clone git@forge.test:o/r.wiki.git docs --depth 1",
            ),
            // What a clone of the wiki is called names the same wiki.
            (
                &["-R", "https://forge.test/o/r.wiki.git"],
                "clone https://forge.test/o/r.wiki.git r.wiki",
            ),
        ] {
            let (result, git) = cloned(argv, &there, none());
            result.unwrap_or_else(|e| panic!("{argv:?}: {e}"));
            assert!(git.contains(wants), "{argv:?}: {git}");
        }
    }

    /// Bug this prevents: git asking for a password, or answering "repository not found", for a
    /// wiki that is switched off, empty or somewhere else.
    #[test]
    fn a_wiki_that_is_not_there_says_why_and_runs_no_git() {
        for (fields, says) in [
            (r#""has_wiki":false"#, "`fjo repo edit o/r --host forge.test --enable-wiki`"),
            (r#""has_wiki":true"#, "The wiki has no pages"),
            (
                r#""has_wiki":true,"external_wiki":{"external_wiki_url":"https://me:s3cret@docs.example/r"}"#,
                "docs.example/r",
            ),
        ] {
            let (result, git) = cloned(&["-R", "o/r"], &repo(fields), none());
            let err = result.unwrap_err();
            assert_eq!(err.exit_code(), 5, "{fields}: {err}");
            let shown = forgejo_core::error::render::render(
                &err,
                forgejo_core::error::render::Color::Never,
            );
            assert!(shown.contains(says), "{fields}: {shown}");
            assert!(!shown.contains("identifier"), "{fields}: {shown}");
            assert!(!shown.contains("s3cret"), "{fields}: {shown}");
            assert_eq!(git, "", "{fields}");
        }
    }

    /// `has_wiki_contents` is newer than some servers.
    #[test]
    fn a_server_that_does_not_say_whether_there_are_pages_is_asked_for_them() {
        let silent = repo(r#""has_wiki":true"#);
        let (result, git) = cloned(&["-R", "o/r"], &silent, t::one_page(r#"[{"title":"Home"}]"#));
        result.unwrap();
        assert!(git.contains("clone https://forge.test/o/r.wiki.git r.wiki"), "{git}");
    }

    /// Bug this prevents: `fjo wiki clone https://…/o/r` cloning another wiki into `https:/…`.
    #[test]
    fn an_address_is_no_directory() {
        for address in ["https://forge.test/o/r/wiki", "git@forge.test:o/r.wiki.git"] {
            let (result, git) = cloned(&[address], "{}", none());
            let err = result.unwrap_err();
            assert_eq!(err.exit_code(), 2, "{err}");
            assert!(err.to_string().contains("-R"), "{err}");
            assert_eq!(git, "");
        }
    }
}
