//! `fjo repo convert`: make a mirror an ordinary repository.
//!
//! Forgejo drops the record of what was mirrored, with the login it was fetched with, and has no
//! way to make a repository a mirror again. What is not a mirror is refused here: the server's
//! answer to that is two JSON documents, one after the other, which no client can read.

use clap::Args as ClapArgs;
use forgejo_core::Result;
use forgejo_core::http::redact;

use crate::args::{RepoArg, YesArg};
use crate::cmd::support::{self, Emit};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Convert a mirror into an ordinary repository. This cannot be undone.

Forgejo stops fetching from the address it mirrors and forgets the login it used
for it. Branches, tags, issues and settings stay, and the repository takes pushes.

You will be asked to confirm. Without a terminal, --yes is required.

  fjo repo convert me/mirror
  fjo repo convert me/mirror --yes --json mirror")]
pub struct Args {
    /// `owner/name`, a bare name in your own account, or a URL
    #[arg(value_name = "REPOSITORY")]
    pub repo: Option<RepoArg>,

    #[command(flatten)]
    pub yes: YesArg,
}

pub async fn run(rt: &Runtime, globals: &GlobalOpts, args: &Args, emit: &mut Emit) -> Result<()> {
    let api = support::api(rt);
    let slug = super::target(rt, globals, &api, args.repo.as_ref()).await?;
    let repo = api.repo().get(&slug.owner, &slug.name).await?;
    if !repo.mirror {
        return Err(support::usage(format!(
            "{slug} is not a mirror that Forgejo fetches from elsewhere, so there is nothing to \
             convert"
        )));
    }
    let from = match repo.original_url.as_str() {
        "" => "the repository it mirrors".to_owned(),
        url => redact::url(url).to_string(),
    };
    let question = format!(
        "Convert {slug} into an ordinary repository? Forgejo stops fetching from {from} for good, \
         and cannot make it a mirror again."
    );
    support::confirm(args.yes, support::Action::Question(&question))?;
    let repo = api.repo().convert(&slug.owner, &slug.name).await?;
    let ended = match repo.mirror {
        true => Err(support::not_made(format!("Forgejo answered that {slug} is still a mirror"))
            .look_with(support::command("repo view").operand(&slug.to_string()))),
        false => Ok(()),
    };
    if ended.is_ok() {
        emit.done(&format!(
            "{slug} is an ordinary repository now, and is no longer updated from {from}"
        ));
    }
    support::print_and_end(ended, || if emit.machine() { emit.json(&repo) } else { Ok(()) })
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    fn server(mirror: bool) -> Arc<FakeTransport> {
        let repo = format!(
            r#"{{"full_name":"o/r","mirror":{mirror},"original_url":"https://user:pw@example.org/a/b"}}"#
        );
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r", Canned::json(200, repo));
        let after = Canned::json(202, r#"{"full_name":"o/r","mirror":false}"#);
        Arc::new(t::on(fake, "POST", "/api/v1/repos/o/r/convert", after))
    }

    #[test]
    fn a_mirror_is_converted_once_it_is_said_what_stops() {
        let fake = server(true);
        let err = t::run_argv(&["repo", "convert", "o/r"], fake.clone(), t::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{err}");
        let said = err.to_string();
        assert!(said.contains("example.org/a/b") && said.contains("--yes"), "{said}");
        assert!(!said.contains("pw"), "{said}");
        assert!(!t::requests(&fake).iter().any(|r| r.starts_with("POST")));

        let argv = ["repo", "convert", "-R", "o/r", "--yes", "--json", "mirror"];
        let (result, out) = t::run_captured(&argv, fake, t::checkout);
        result.unwrap();
        assert_eq!(out, "{\"mirror\":false}\n");
    }

    /// Bug this prevents: "could not decode the response" for a repository that is no mirror.
    #[test]
    fn what_is_no_mirror_is_refused_before_the_server_is_asked() {
        let fake = server(false);
        let err = t::run_argv(&["repo", "convert", "o/r", "--yes"], fake.clone(), t::checkout)
            .unwrap_err();
        assert!(err.exit_code() == 2 && err.to_string().contains("is not a mirror"), "{err}");
        assert_eq!(t::requests(&fake), ["GET /api/v1/repos/o/r"]);
    }
}
