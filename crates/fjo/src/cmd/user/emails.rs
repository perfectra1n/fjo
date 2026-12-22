//! `fjo user email` and `fjo admin user email`: the addresses of an account.
//!
//! Forgejo's delete routes answer `204` for an address that is not on the account, and refuse the
//! primary one, on the route of your own with a `500` that has no reason but for administrators. So `delete` looks each address up
//! first. An address is one whatever its case, to Forgejo as here.
//!
//! Forgejo has no administrator's route that adds an address, but the route of your own acts on the
//! account `--sudo` names: `fjo user email add EMAIL --sudo USERNAME`. `admin user edit --email`
//! adds one too, and makes it the primary one.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::{Error, Result};
use forgejo_model::{CreateEmailOption, DeleteEmailOption, Email};

use crate::args::{Refusal, YesArg};
use crate::cmd::support::render::YesNo;
use crate::cmd::support::resolve::{Matching, Miss, Noun, pick};
use crate::cmd::support::targets::Plan;
use crate::cmd::support::{self, Emit, FieldTable, Reach, not_made, usage};
use crate::global::GlobalOpts;

pub const FIELDS: FieldTable = FieldTable::Model(forgejo_client::fields::FIELDS_EMAIL);

const ADDRESS: Noun = Noun {
    one: "email address",
    many: "email addresses",
    called: "spelled",
    keys: "addresses",
    field: "email",
};

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List your email addresses
    List,
    #[command(about = "Add email addresses to your account")]
    Add(AddArgs),
    /// Delete email addresses from your account; the primary one stays
    Delete(Unwanted),
}

#[derive(Debug, ClapArgs)]
#[command(long_about = "\
Add email addresses to your account.

On an instance that wants addresses confirmed, one added here starts unverified, and Forgejo sends
no mail about it: ask for that under the account's settings on the web. Which address is the
primary one is chosen there as well.

A site administrator adds addresses to another account with --sudo:

  fjo user email add ada@example.org --sudo ada")]
pub struct AddArgs {
    /// The addresses
    #[arg(value_name = "EMAIL", required = true, value_parser = address)]
    pub emails: Vec<String>,
}

/// Not called `DeleteArgs`: `admin user email delete` flattens it into its own, and clap wants the
/// names of the two groups to differ.
#[derive(Debug, ClapArgs)]
pub struct Unwanted {
    /// The addresses, in any case
    #[arg(value_name = "EMAIL", required = true, value_parser = address)]
    pub emails: Vec<String>,
    #[command(flatten)]
    pub yes: YesArg,
}

/// An address, as far as it can be told from a login typed in its place. Forgejo judges the rest.
pub fn address(s: &str) -> std::result::Result<String, Refusal> {
    match s.split_once('@') {
        Some((name, host))
            if !name.is_empty() && !host.is_empty() && !s.contains(char::is_whitespace) =>
        {
            Ok(s.to_owned())
        }
        _ => Err(Refusal::new("this is not an email address; give one like ada@example.org")),
    }
}

/// Whose addresses.
#[derive(Debug, Clone, Copy)]
pub enum Whose<'a> {
    /// The account the request acts as: your own, or the one `--sudo` names.
    Yours(Option<&'a str>),
    /// Another account's, as a site administrator.
    Account(&'a str),
}

impl Whose<'_> {
    async fn list(self, api: &Api) -> Result<Vec<Email>> {
        match self {
            Self::Yours(_) => api.user().list_emails().await,
            Self::Account(login) => api.admin().list_user_emails(login).await,
        }
    }

    async fn delete_one(self, api: &Api, email: &str) -> Result<()> {
        let body = DeleteEmailOption { emails: Some(vec![email.to_owned()]) };
        match self {
            Self::Yours(_) => api.user().delete_email(&body).await,
            Self::Account(login) => api.admin().delete_user_emails(login, &body).await,
        }
    }

    /// "your account", "ada's account".
    fn account(self) -> String {
        match self {
            Self::Yours(None) => "your account".to_owned(),
            Self::Yours(Some(login)) | Self::Account(login) => format!("{login}'s account"),
        }
    }

    /// The refusal to delete the primary address, with what makes another one primary.
    fn primary_stays(self, email: &str, reach: Reach<'_>) -> Error {
        let (edit, login) = match self {
            Self::Yours(None) => {
                return usage(format!(
                    "{email} is the primary address of your account, which stays; make another \
                     one primary under your account's settings on the web first"
                ));
            }
            // The account `--sudo` names need not be an administrator; who named it is.
            Self::Yours(Some(login)) => (reach.without_sudo("admin user edit"), login),
            Self::Account(login) => (reach.command("admin user edit"), login),
        };
        let edit = edit.operand(login).flag_value("--email", "NEW-EMAIL");
        let how =
            format!("`{edit}` makes NEW-EMAIL the primary one, and this one can be deleted then");
        usage(format!("{email} is the primary address of {}, which stays; {how}", self.account()))
    }
}

pub async fn run(api: &Api, globals: &GlobalOpts, emit: &mut Emit, cmd: &Cmd) -> Result<()> {
    let yours = Whose::Yours(globals.sudo.as_deref());
    match cmd {
        Cmd::List => list(api, globals, emit, yours).await,
        Cmd::Add(a) => add(api, emit, yours, a, Reach::of(globals)).await,
        Cmd::Delete(a) => delete(api, emit, yours, a, Reach::of(globals)).await,
    }
}

pub async fn list(
    api: &Api,
    globals: &GlobalOpts,
    emit: &mut Emit,
    whose: Whose<'_>,
) -> Result<()> {
    let found = support::Window::whole(globals).of_whole(whose.list(api).await?);
    let shown = found.counted("email addresses");
    let yes_no = |yes| support::render::yes_no(yes, YesNo::YesBlank).to_owned();
    emit.list(&found.items, shown, |t| {
        t.headers(["EMAIL", "PRIMARY", "VERIFIED"]);
        for e in &found.items {
            t.row([e.email.clone(), yes_no(e.primary), yes_no(e.verified)]);
        }
    })
}

/// One request for each address: Forgejo adds those of a list one by one, and answers the first
/// it refuses as if nothing had been added.
async fn add(
    api: &Api,
    emit: &mut Emit,
    whose: Whose<'_>,
    args: &AddArgs,
    reach: Reach<'_>,
) -> Result<()> {
    let plan =
        Plan::resolve(&args.emails, async |e: &String| Ok(e.clone()), |e| e.to_lowercase()).await?;
    plan.run(async |email| {
        let body = CreateEmailOption { emails: Some(vec![email.clone()]) };
        // The answer is every address of the account.
        let all = api.user().add_email(&body).await?;
        let Ok(added) = pick(&all, &email, |e| &e.email, Matching::IgnoreCase) else {
            return Err(not_made(format!(
                "{email} was not added: Forgejo answered without it among the addresses of {}",
                whose.account()
            ))
            .look_with(reach.command("user email list")));
        };
        emit.done(&format!("added {} to {}", added.email, whose.account()));
        if !added.verified {
            support::warn(&format!(
                "{} is not verified yet, and Forgejo sends no mail for an address added like \
                 this; ask for one under the account's settings on the web",
                added.email
            ));
        }
        emit.detail(
            support::to_value(added)?,
            vec![
                ("email".to_owned(), added.email.clone()),
                ("verified".to_owned(), added.verified.to_string()),
            ],
        )
    })
    .await
}

pub async fn delete(
    api: &Api,
    emit: &Emit,
    whose: Whose<'_>,
    args: &Unwanted,
    reach: Reach<'_>,
) -> Result<()> {
    let all = whose.list(api).await?;
    let check = async |typed: &String| {
        let found = pick(&all, typed, |e| &e.email, Matching::IgnoreCase);
        let email = found.map_err(|miss: Miss<'_, Email>| {
            let one = |e: &Email| e.email.clone();
            miss.refusal(ADDRESS, typed, &whose.account(), one, |_| String::new())
        })?;
        match email.primary {
            true => Err(whose.primary_stays(&email.email, reach.clone())),
            false => Ok(email.email.clone()),
        }
    };
    let plan = Plan::resolve(&args.emails, check, Clone::clone).await?;
    plan.confirm(args.yes, |email| format!("delete {email} from {}", whose.account()))?;
    plan.run(async |email| {
        whose.delete_one(api, &email).await?;
        emit.done(&format!("deleted {email} from {}", whose.account()));
        Ok(())
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use serde_json::json;

    use crate::cmd::support::testing as t;

    const MINE: &str = "/api/v1/user/emails";
    const ADAS: &str = "/api/v1/admin/users/ada/emails";
    const ALL: &str = r#"[
        {"email":"ada@x.test","primary":true,"verified":true},
        {"email":"Ada@Work.test","primary":false,"verified":false},
        {"email":"old@x.test","primary":false,"verified":true}]"#;

    fn server() -> Arc<FakeTransport> {
        let fake = [MINE, ADAS].into_iter().fold(t::transport(), |fake, at| {
            let fake = t::on(fake, "GET", at, Canned::json(200, ALL));
            t::on(fake, "DELETE", at, t::empty())
        });
        Arc::new(t::on(fake, "POST", MINE, Canned::json(201, ALL)))
    }

    /// Both groups act on their own route, in the spelling the account has.
    #[test]
    fn each_address_is_deleted_as_the_account_spells_it() {
        for (group, at) in [
            (&["user", "email", "delete"][..], MINE),
            (&["admin", "user", "email", "delete", "ada"], ADAS),
        ] {
            let fake = server();
            let argv = [group, &["ada@work.TEST", "old@x.test", "Ada@Work.test", "--yes"]].concat();
            t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap();
            let sent: Vec<_> = t::calls(&fake, "DELETE", at).iter().map(|c| c.body_str()).collect();
            assert_eq!(sent, [r#"{"emails":["Ada@Work.test"]}"#, r#"{"emails":["old@x.test"]}"#]);
        }
    }

    /// Bug this prevents: Forgejo's `204` for an address that is not on the account reported as
    /// a deletion, and its bare `500` for the primary one as a broken server. Every address is
    /// looked at before the first is deleted.
    #[test]
    fn an_address_that_is_not_there_or_is_primary_deletes_nothing() {
        for (group, at) in [
            (&["user", "email", "delete"][..], MINE),
            (&["admin", "user", "email", "delete", "ada"], ADAS),
        ] {
            for (typed, says) in [
                ("nope@x.test", "has no email address spelled"),
                ("ADA@x.test", "ada@x.test is the primary address"),
            ] {
                let fake = server();
                for several in [&[typed][..], &["old@x.test", typed]] {
                    let argv = [group, several, &["--yes"]].concat();
                    let e = t::run_captured(&argv, Arc::clone(&fake), t::checkout).0.unwrap_err();
                    assert_eq!(e.exit_code(), 2, "{e}");
                    assert!(format!("{e:?}").contains(says), "{e:?}");
                }
                assert!(t::calls(&fake, "DELETE", at).is_empty());
            }
        }
    }

    #[test]
    fn the_refusal_for_another_account_names_the_command_that_changes_the_primary_address() {
        let argv = ["admin", "user", "email", "delete", "ada", "ada@x.test", "--yes"];
        let e = t::run_captured(&argv, server(), t::checkout).0.unwrap_err().to_string();
        assert!(e.contains("fjo admin user edit ada --host forge.test --email NEW-EMAIL"), "{e}");
        t::assert_pasteable(&e);
    }

    /// Bug this prevents: an administrator who adds or deletes an address of ada's told that it
    /// was their own, and pointed at a page on the web where ada is not signed in.
    #[test]
    fn with_sudo_the_account_named_is_the_one_that_is_spoken_of() {
        let sudo = ["--sudo", "ada"];
        let run = |words: &[&str]| {
            let argv = [&["user", "email"], words, &sudo].concat();
            t::run_both(&argv, &server(), t::checkout)
        };
        let e = run(&["delete", "ada@x.test", "--yes"]).result.unwrap_err().to_string();
        assert!(e.contains("the primary address of ada's account"), "{e}");
        assert!(e.contains("`fjo admin user edit ada --host forge.test --email NEW-EMAIL`"), "{e}");
        let e = run(&["delete", "nope@x.test", "--yes"]).result.unwrap_err().to_string();
        assert!(e.contains("ada's account has no email address"), "{e}");
        let e = run(&["delete", "old@x.test"]).result.unwrap_err().to_string();
        assert!(e.contains("from ada's account"), "{e}");
        let e = run(&["add", "new@x.test"]).result.unwrap_err();
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(said.contains("among the addresses of ada's account"), "{said}");
        assert!(said.contains("fjo user email list --host forge.test --sudo ada"), "{said}");
    }

    /// Each address is a request of its own, and one that is not verified is said, since no mail
    /// will come.
    #[test]
    fn an_added_address_is_shown_as_the_account_has_it_now() {
        let fake = server();
        let argv = ["user", "email", "add", "ada@work.test", "old@x.test"];
        let said =
            t::run_both(&[&argv[..], &["--json", "email,verified"]].concat(), &fake, t::checkout);
        said.result.unwrap();
        let out: serde_json::Value = serde_json::from_str(&said.out).unwrap();
        assert_eq!(
            out,
            json!([{"email": "Ada@Work.test", "verified": false},
                   {"email": "old@x.test", "verified": true}])
        );
        assert_eq!(said.err.matches("is not verified yet").count(), 1, "{}", said.err);
        assert_eq!(t::calls(&fake, "POST", MINE).len(), 2);
    }

    /// Bug this prevents: a success that does not have the address in it taken for one.
    #[test]
    fn an_answer_without_the_address_is_an_error() {
        let argv = ["user", "email", "add", "new@x.test"];
        let e = t::run_captured(&argv, server(), t::checkout).0.unwrap_err();
        assert_eq!(e.exit_code(), 1, "{e:?}");
        let said =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        assert!(said.contains("fjo user email list --host forge.test"), "{said}");
    }

    #[test]
    fn what_is_no_address_is_a_usage_error() {
        for typed in ["ada", "@x.test", "ada@", "a b@x.test", ""] {
            for argv in [&["user", "email", "add", typed][..], &["user", "email", "delete", typed]]
            {
                let argv = [&["fjo"], argv].concat();
                assert!(crate::cli::command().try_get_matches_from(&argv).is_err(), "{argv:?}");
            }
        }
    }

    #[test]
    fn both_lists_have_the_same_columns() {
        for argv in [&["user", "email", "list"][..], &["admin", "user", "email", "list", "ada"]] {
            let (result, out) = t::run_captured(argv, server(), t::checkout);
            result.unwrap();
            insta::assert_snapshot!("addresses", out);
        }
        let (_, out) = t::run_captured(
            &["user", "email", "list", "--limit", "1", "--json", "email"],
            server(),
            t::checkout,
        );
        assert_eq!(out, "[{\"email\":\"ada@x.test\"}]\n");
    }
}
