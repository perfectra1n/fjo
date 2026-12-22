//! `fjo admin email` — find an account by its email address.
//!
//! One verb, because there is one useful question: somebody wrote in from
//! `alice@example.invalid` and you need to know which account that is. `GET /admin/emails/search`
//! answers it, and it is the only route on the instance that maps an address back to a login —
//! `/admin/users` cannot be searched by email at all.
//!
//! With no query it falls back to `GET /admin/emails`, which lists every address on the instance.
//! That is the same command with the argument left off rather than a second verb, because "list
//! them all" and "find one" differ only in whether you know what you are looking for.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_core::error::Result;

use crate::cmd::support::{self, Emit, FieldTable};
use crate::global::GlobalOpts;

pub const OP_EMAIL: &str = "adminSearchEmails";

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// Find which account owns an email address
    ///
    /// Without QUERY, lists all email addresses on the server.
    Search(SearchArgs),
}

#[derive(Debug, ClapArgs)]
pub struct SearchArgs {
    /// Part of an email address, or a whole one
    #[arg(value_name = "QUERY")]
    pub query: Option<String>,
}

pub fn fields(cmd: &Cmd) -> FieldTable {
    match cmd {
        Cmd::Search(_) => FieldTable::Op(OP_EMAIL),
    }
}

pub async fn run(api: &Api, globals: &GlobalOpts, emit: &mut Emit, cmd: &Cmd) -> Result<()> {
    let Cmd::Search(args) = cmd;

    // Two endpoints rather than one with an empty `q`: `/admin/emails/search` with no keyword
    // returns nothing on some releases, which would look like "no such address" for a command that
    // was asked to list everything.
    let emails = match &args.query {
        Some(q) => {
            let query = forgejo_client::query::AdminSearchEmailsQuery::default().with_q(q);
            let ops = api.admin();
            support::fetch(globals, support::Window::new(globals), ops.search_emails(&query), |p| {
                ops.search_emails_page(&query, p)
            })
            .await?
        }
        None => {
            let query = forgejo_client::query::AdminGetAllEmailsQuery::default();
            let ops = api.admin();
            support::fetch(
                globals,
                support::Window::new(globals),
                ops.get_all_emails(&query),
                |p| ops.get_all_emails_page(&query, p),
            )
            .await?
        }
    };

    let shown = emails.counted("email addresses");
    let emails = emails.items;
    emit.list(&emails, shown, |table| {
        table.headers(["EMAIL", "ACCOUNT", "PRIMARY", "VERIFIED"]);
        for e in &emails {
            table.row([
                e.email.clone(),
                e.username.clone(),
                e.primary.to_string(),
                e.verified.to_string(),
            ]);
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::http::FakeTransport;
    use std::sync::Arc;

    const FOUND: &str = r#"[{"email":"ada@example.invalid","username":"ada","primary":true,
                             "verified":true}]"#;

    fn instance() -> Arc<FakeTransport> {
        let fake = testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/admin/emails/search",
            testing::one_page(FOUND),
        );
        Arc::new(testing::on(fake, "GET", "/api/v1/admin/emails", testing::one_page(FOUND)))
    }

    /// Bug this prevents: sending an empty `q` to the search route when no query was given. Some
    /// Forgejo releases answer that with nothing at all, which reads as "no such account" for a
    /// command that was asked to list every address.
    #[tokio::test]
    async fn a_query_searches_and_no_query_lists_everything() {
        let fake = instance();
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::piped(),
                &buf,
            );
            run(&api, &globals, &mut emit, &Cmd::Search(SearchArgs { query: Some("ada".into()) }))
                .await
                .unwrap();
            run(&api, &globals, &mut emit, &Cmd::Search(SearchArgs { query: None })).await.unwrap();
        }
        let searched = testing::calls(&fake, "GET", "/api/v1/admin/emails/search");
        let listed = testing::calls(&fake, "GET", "/api/v1/admin/emails");
        assert_eq!((searched.len(), listed.len()), (1, 1));
        assert_eq!(searched[0].query_param("q"), Some("ada"));
        assert_eq!(listed[0].query_param("q"), None);
    }

    /// The whole reason this command exists is the `ACCOUNT` column: an address on its own is not
    /// an answer to "who is this?".
    #[tokio::test]
    async fn the_view_names_the_account_that_owns_the_address() {
        let api = testing::api(instance());
        let globals = GlobalOpts::default();
        let buf = crate::output::capture::Buffer::default();
        {
            let mut emit = testing::emit_into(
                &globals,
                crate::cmd::support::FieldTable::REPORTS,
                &crate::output::Term::tty(80),
                &buf,
            );
            run(&api, &globals, &mut emit, &Cmd::Search(SearchArgs { query: Some("ada".into()) }))
                .await
                .unwrap();
        }
        insta::assert_snapshot!(buf.text());
    }
}
