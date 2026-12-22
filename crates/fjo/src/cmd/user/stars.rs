//! `fjo user star|unstar|stars` and `watch|unwatch|watches`: the two marks you leave on a
//! repository, which Forgejo keeps in the same way.
//!
//! # A 404 means no, unless it means something else
//!
//! The two routes that say whether a mark is there answer 204 or 200 for yes and 404 for no. They
//! answer 404 for a repository that is not there as well, and the star's route for every
//! repository where `[repository] DISABLE_STARS` is set. So [`check`] looks further before it
//! passes a 404 on as a no.

use clap::Args as ClapArgs;
use forgejo_client::{Api, query};
use forgejo_core::error::{Error, ErrorKind, Resource, Result};
use forgejo_core::types::RepoSlug;
use forgejo_model::Repository;

use crate::args::{DefaultOwner, RepoArg, UserArg};
use crate::cmd::support::render::{Blank, ago};
use crate::cmd::support::{self, Emit, Shown};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

#[derive(Debug, ClapArgs)]
pub struct RepoArgs {
    /// The repository as `owner/name`; defaults to the one you are in
    #[arg(value_name = "REPO")]
    pub repo: Option<RepoArg>,
}

#[derive(Debug, ClapArgs)]
pub struct MarkArgs {
    #[command(flatten)]
    pub on: RepoArgs,

    /// Change nothing; say whether it is so already, and exit 0 for yes or 1 for no
    #[arg(long)]
    pub check: bool,
}

#[derive(Debug, ClapArgs)]
pub struct ListArgs {
    /// Whose list; defaults to you
    #[arg(value_name = "USER")]
    pub user: Option<UserArg>,
}

/// Which of the two a command is about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Star,
    Watch,
}

impl Mark {
    /// `starred`, for a repository that has it.
    fn on_it(self) -> &'static str {
        match self {
            Self::Star => "starred",
            Self::Watch => "watched",
        }
    }
}

pub async fn mark(
    rt: &Runtime,
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    mark: Mark,
    args: &MarkArgs,
) -> Result<()> {
    let slug = target(rt, globals, api, &args.on).await?;
    if args.check {
        return check(emit, api, mark, &slug).await;
    }
    let done = match mark {
        Mark::Star => {
            api.user().current_put_star(&slug.owner, &slug.name).await?;
            format!("starred {slug}")
        }
        Mark::Watch => {
            let info = api.user().current_put_subscription(&slug.owner, &slug.name).await?;
            if !info.subscribed {
                let look =
                    support::command("user watch").flag("--check").operand(&slug.to_string());
                return Err(support::not_made(format!(
                    "Forgejo answered that you are not watching {slug}"
                ))
                .look_with(look));
            }
            format!("watching {slug}")
        }
    };
    support::note(rt.term(), &done);
    Ok(())
}

pub async fn unmark(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    mark: Mark,
    args: &RepoArgs,
) -> Result<()> {
    let slug = target(rt, globals, api, args).await?;
    let done = match mark {
        Mark::Star => {
            api.user().current_delete_star(&slug.owner, &slug.name).await?;
            format!("unstarred {slug}")
        }
        Mark::Watch => {
            api.user().current_delete_subscription(&slug.owner, &slug.name).await?;
            format!("no longer watching {slug}")
        }
    };
    support::note(rt.term(), &done);
    Ok(())
}

/// Say whether `slug` has `mark` from you.
async fn check(emit: &mut Emit, api: &Api, mark: Mark, slug: &RepoSlug) -> Result<()> {
    let asked = match mark {
        Mark::Star => api.user().current_check_starring(&slug.owner, &slug.name).await,
        Mark::Watch => {
            api.user().current_check_subscription(&slug.owner, &slug.name).await.map(|_| ())
        }
    };
    let state = mark.on_it();
    match asked {
        Ok(()) => return emit.line(&format!("{slug} is {state}")),
        Err(e) if e.answered_not_found() || e.is_not_found() => {}
        Err(e) => return Err(e),
    }
    // A repository that is not there fails here, as it would for any other command.
    api.repo().get(&slug.owner, &slug.name).await?;
    if mark == Mark::Star && api.settings().get_general_repository_settings().await?.stars_disabled
    {
        return Err(support::not_found(Resource::Other("star on"), slug, slug)
            .with_advice("Stars are switched off on this instance."));
    }
    let no = Err(Error::new(ErrorKind::AnsweredNo));
    support::print_and_end(no, || emit.line(&format!("{slug} is not {state}")))
}

pub async fn list(
    emit: &mut Emit,
    globals: &GlobalOpts,
    api: &Api,
    mark: Mark,
    args: &ListArgs,
) -> Result<()> {
    let window = support::Window::new(globals);
    let user = args.user.as_ref().and_then(UserArg::login);
    let repos: Vec<Repository> = match (mark, user) {
        (Mark::Star, Some(u)) => {
            let q = query::UserListStarredQuery::default();
            window.drain(api.user().list_starred(u, &q)).await?
        }
        (Mark::Star, None) => {
            let q = query::UserCurrentListStarredQuery::default();
            window.drain(api.user().current_list_starred(&q)).await?
        }
        (Mark::Watch, Some(u)) => {
            let q = query::UserListSubscriptionsQuery::default();
            window.drain(api.user().list_subscriptions(u, &q)).await?
        }
        (Mark::Watch, None) => {
            let q = query::UserCurrentListSubscriptionsQuery::default();
            window.drain(api.user().current_list_subscriptions(&q)).await?
        }
    };

    let nouns = match mark {
        Mark::Star => "starred repositories",
        Mark::Watch => "watched repositories",
    };
    let shown = Shown::truncated(nouns).window(window);
    emit.list_value(support::to_value(&repos)?, repos.len(), shown, |t| {
        t.headers(["REPOSITORY", "STARS", "DESCRIPTION", "UPDATED"]);
        for r in &repos {
            t.row([
                r.full_name.clone(),
                r.stars_count.to_string(),
                r.description.clone(),
                ago(r.updated_at.as_ref(), Blank::Empty),
            ]);
        }
    })
}

/// The repository a command acts on: the argument, then `-R`, then the checkout.
async fn target(
    rt: &Runtime,
    globals: &GlobalOpts,
    api: &Api,
    args: &RepoArgs,
) -> Result<RepoSlug> {
    match &args.repo {
        Some(r) => r.complete(rt.host_of(r)?, api, DefaultOwner::Me).await,
        None => Ok(rt.repo(globals)?.slug.clone()),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const STAR: &str = "/api/v1/user/starred/o/r";
    const WATCH: &str = "/api/v1/repos/o/r/subscription";

    fn gone() -> Canned {
        Canned::json(404, r#"{"message":"The target couldn't be found."}"#)
    }

    /// A server that answers both questions with `mark`, and has o/r or not.
    fn server(mark: &Canned, repo: bool, stars_disabled: bool) -> Arc<FakeTransport> {
        let fake = t::on(t::transport(), "GET", STAR, mark.clone());
        let fake = t::on(fake, "GET", WATCH, mark.clone());
        let there = if repo { Canned::json(200, r#"{"full_name":"o/r"}"#) } else { gone() };
        let fake = t::on(fake, "GET", "/api/v1/repos/o/r", there);
        let settings = format!(r#"{{"stars_disabled":{stars_disabled}}}"#);
        let settings = Canned::json(200, settings);
        Arc::new(t::on(fake, "GET", "/api/v1/settings/repository", settings))
    }

    #[test]
    fn yes_and_no_are_a_line_and_an_exit_code() {
        let yes = Canned::json(200, r#"{"subscribed":true}"#);
        for (verb, state) in [("star", "starred"), ("watch", "watched")] {
            for (answer, code, says) in [(&yes, 0, "is"), (&gone(), 1, "is not")] {
                let fake = server(answer, true, false);
                let argv = ["user", verb, "--check", "o/r"];
                let (result, out) = t::run_captured(&argv, fake.clone(), t::checkout);
                assert_eq!(result.map_or_else(|e| e.exit_code(), |()| 0), code, "{verb}");
                assert_eq!(out, format!("o/r {says} {state}\n"));
                assert!(t::requests(&fake).iter().all(|r| r.starts_with("GET")));
            }
        }
    }

    /// Bug this prevents: a mistyped repository, or an instance without stars, answered with "no".
    #[test]
    fn a_404_for_another_reason_is_not_a_no() {
        for verb in ["star", "watch"] {
            let argv = ["user", verb, "--check", "o/r"];
            let (result, out) = t::run_captured(&argv, server(&gone(), false, false), t::checkout);
            assert_eq!(result.unwrap_err().exit_code(), 5, "{verb}");
            assert_eq!(out, "");
        }
        let argv = ["user", "star", "--check", "o/r"];
        let err = t::run_argv(&argv, server(&gone(), true, true), t::checkout).unwrap_err();
        let shown = forgejo_core::error::render::render(&err, Default::default());
        assert!(err.exit_code() == 5 && shown.contains("Stars are switched off"), "{shown}");
        // A failure is itself.
        let broken = Canned::json(500, r#"{"message":"x"}"#);
        let err = t::run_argv(&argv, server(&broken, true, false), t::checkout).unwrap_err();
        assert_eq!(err.exit_code(), 7, "{err}");
    }

    /// Bug this prevents: "watching o/r" for a watch that Forgejo answered with success and did
    /// not take.
    #[test]
    fn a_watch_that_is_not_taken_is_a_failure() {
        for (subscribed, code) in [(true, 0), (false, 1)] {
            let answer = Canned::json(200, format!(r#"{{"subscribed":{subscribed}}}"#));
            let fake = Arc::new(t::on(t::transport(), "PUT", WATCH, answer));
            let said = t::run_both(&["user", "watch", "o/r"], &fake, t::checkout);
            assert_eq!(said.result.as_ref().map_or_else(|e| e.exit_code(), |()| 0), code);
            if let Err(e) = said.result {
                let shown = forgejo_core::error::render::render(&e, Default::default());
                assert!(shown.contains("user watch") && shown.contains("--check"), "{shown}");
            }
        }
    }
}
