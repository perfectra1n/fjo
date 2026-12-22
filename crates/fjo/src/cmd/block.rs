//! `fjo block` — the users you (or an organization you run) have blocked.
//!
//! `gh` has nothing here at all. Forgejo has two parallel collections, and `--org` is what picks
//! between them:
//!
//! ```text
//! /user/list_blocked  ·  PUT /user/block/{username}  ·  PUT /user/unblock/{username}
//! /orgs/{org}/list_blocked  ·  PUT /orgs/{org}/block/{u}  ·  PUT /orgs/{org}/unblock/{u}
//! ```
//!
//! Note that *unblocking* is a `PUT` to a different path rather than a `DELETE`, which is why
//! `remove` cannot be guessed from `add`.
//!
//! # `list` resolves the names, because the API does not
//!
//! `GET /user/list_blocked` answers with `[{"block_id": 4, "created_at": …}]` — and that is the
//! whole model, in the specification and in the server. `block_id` is the blocked account's user
//! id, so the raw response tells you *that* you blocked somebody and never *who*, which makes the
//! endpoint almost unusable on its own. That is the entire justification for this being a
//! porcelain command: `list` follows each id through `GET /users/search?uid=N` and prints logins.
//!
//! Two consequences worth knowing:
//!
//! * It is one extra request per blocked account. `list` is not a hot path and a blocklist is
//!   short, so that is the right trade; `--json` skips the resolution entirely and gives you the
//!   API's own shape, because `--json` promises the API's field names and inventing a `login` key
//!   would break that promise (`docs/output.md`).
//!
//!   The *count* is not negotiable — there is no batch route and `UserSearchQuery` takes a single
//!   `uid` — but the *waiting* is. The lookups are independent reads of one server, so `list`
//!   keeps [`LOOKUPS_AT_ONCE`] of them in flight instead of paying a full round trip per row:
//!   a blocklist of twenty against a WAN instance is three waves rather than twenty waits.
//! * A lookup that fails — the account was deleted, or the token cannot see it — leaves the id in
//!   place rather than dropping the row. A blocklist that silently omits entries would be worse
//!   than one with a bare number in it.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_client::forgejo_model::BlockedUser;
use forgejo_client::query::{OrgListBlockedUsersQuery, UserListBlockedUsersQuery};
use forgejo_core::error::Result;

use crate::args::UserArg;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Window};
use crate::global::GlobalOpts;
use crate::runtime::Runtime;

const OP_LIST: &str = "userListBlockedUsers";

/// How many `GET /users/search?uid=N` lookups `list` keeps in flight at once.
///
/// Bounded rather than "all of them": a self-hosted instance behind a modest reverse proxy answers
/// a wide burst with 429s, and the retry layer then spends back — with backoff on top — exactly the
/// latency the concurrency won. Eight is deep enough that a typical blocklist finishes in one or
/// two waves and shallow enough that no proxy notices.
const LOOKUPS_AT_ONCE: usize = 8;

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List blocked accounts, resolving each id to a login
    List(Scope),
    /// Block an account
    Add(Who),
    /// Unblock an account
    Remove(Who),
}

/// Whose blocklist: yours, or an organization's.
#[derive(Debug, Clone, ClapArgs)]
pub struct Scope {
    /// Act on this organization's blocklist instead of your own account's
    #[arg(long, value_name = "NAME", value_parser = crate::args::account_name)]
    pub org: Option<String>,
}

#[derive(Debug, ClapArgs)]
pub struct Who {
    /// The account to block or unblock
    #[arg(value_name = "USER")]
    pub user: UserArg,

    #[command(flatten)]
    pub scope: Scope,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    let table = match &args.command {
        Cmd::List(_) => FieldTable::Op(OP_LIST),
        // Blocking and unblocking answer 204.
        Cmd::Add(_) | Cmd::Remove(_) => FieldTable::REPORTS,
    };
    let Prepared::Ready(emit) = Emit::prepare(globals, table)? else { return Ok(()) };

    crate::runtime::block_on(async move {
        let rt = Runtime::new(globals)?;
        let api = Api::new(rt.client().clone());
        let mut emit = emit.bind(rt.term());

        match &args.command {
            Cmd::List(scope) => list(&api, scope.org.as_deref(), globals, &mut emit).await,
            Cmd::Add(w) => {
                let user = w.user.resolve(&api).await?;
                match &w.scope.org {
                    Some(org) => api.org().block_user(org, &user).await?,
                    None => api.user().block_user(&user).await?,
                }
                emit.done(&format!("blocked {user} {}", whose(w.scope.org.as_deref())));
                Ok(())
            }
            Cmd::Remove(w) => {
                let user = w.user.resolve(&api).await?;
                match &w.scope.org {
                    Some(org) => api.org().unblock_user(org, &user).await?,
                    None => api.user().unblock_user(&user).await?,
                }
                emit.done(&format!("unblocked {user} {}", whose(w.scope.org.as_deref())));
                Ok(())
            }
        }
    })
}

async fn list(api: &Api, org: Option<&str>, globals: &GlobalOpts, emit: &mut Emit) -> Result<()> {
    use futures::StreamExt;

    let window = Window::new(globals);
    let blocked = match org {
        Some(org) => {
            let q = OrgListBlockedUsersQuery::default();
            let ops = api.org();
            support::fetch(globals, window, ops.list_blocked_users(org, &q), |p| {
                ops.list_blocked_users_page(org, &q, p)
            })
            .await?
        }
        None => {
            let q = UserListBlockedUsersQuery::default();
            let ops = api.user();
            support::fetch(globals, window, ops.list_blocked_users(&q), |p| {
                ops.list_blocked_users_page(&q, p)
            })
            .await?
        }
    };

    // Under `--json`/`--jq`/`--template` the API's own shape is what the caller asked for, and
    // resolving names would neither be visible nor honest.
    if emit.machine() {
        return emit.json(&blocked.items);
    }
    // `buffered`, never `buffer_unordered`: the rows are consumed positionally just below, so the
    // printed order is the order the server listed the blocklist in. `buffer_unordered` would hand
    // back whichever lookup answered first, which turns a stable list into one that shuffles
    // itself between invocations depending on how the server felt.
    let rows: Vec<(String, String)> = futures::stream::iter(&blocked.items)
        .map(|b| async move { (login_of(api, b).await, created(b)) })
        .buffered(LOOKUPS_AT_ONCE)
        .collect()
        .await;
    emit.list(&blocked.items, blocked.counted("blocked accounts"), |table| {
        table.headers(["USER", "SINCE"]);
        for (login, since) in &rows {
            table.row([login.clone(), since.clone()]);
        }
    })
}

/// The blocked account's login, or its bare id when the lookup cannot answer.
///
/// A failed lookup is not propagated: `block list` failing entirely because one blocked account
/// has since been deleted would be a worse outcome than a row that shows `#4`.
async fn login_of(api: &Api, b: &BlockedUser) -> String {
    let q = forgejo_client::query::UserSearchQuery::default().with_uid(b.block_id);
    match api.user().search(&q).await {
        Ok(found) => match found.data.first() {
            Some(u) if !u.login.is_empty() => u.login.clone(),
            _ => format!("#{}", b.block_id),
        },
        Err(_) => format!("#{}", b.block_id),
    }
}

fn created(b: &BlockedUser) -> String {
    b.created_at.as_ref().map(ToString::to_string).unwrap_or_default()
}

fn whose(org: Option<&str>) -> String {
    match org {
        Some(org) => format!("for {org}"),
        None => "for your account".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use crate::output::Term;
    use crate::output::capture::Buffer;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use std::sync::Arc;

    fn buffered(globals: &GlobalOpts) -> (Emit, Buffer) {
        testing::buffered(globals, FieldTable::Op(OP_LIST), &Term::piped())
    }

    const BLOCKED: &str = r#"[{"block_id":4,"created_at":"2024-03-01T09:00:00Z"},
                              {"block_id":9,"created_at":"2024-03-02T09:00:00Z"}]"#;

    fn resolver(fake: FakeTransport) -> FakeTransport {
        testing::on_fn(fake, "GET", "/api/v1/users/search", |call| {
            match call.query_param("uid") {
                Some("4") => Canned::json(200, r#"{"ok":true,"data":[{"login":"spammer"}]}"#),
                // The second account has been deleted since it was blocked.
                _ => Canned::json(200, r#"{"ok":true,"data":[]}"#),
            }
        })
    }

    /// Bug this prevents: `--org` and the bare form sharing a path, so blocking somebody for an
    /// organization blocks them for you instead. Also pins the surprise that *unblocking* is a
    /// `PUT`, not a `DELETE`.
    #[tokio::test]
    async fn the_org_and_account_scopes_use_different_paths() {
        let fake = testing::on(
            FakeTransport::new(),
            "PUT",
            "/api/v1/user/block/mallory",
            testing::empty(),
        );
        let fake = testing::on(fake, "PUT", "/api/v1/user/unblock/mallory", testing::empty());
        let fake = testing::on(fake, "PUT", "/api/v1/orgs/acme/block/mallory", testing::empty());
        let fake = Arc::new(testing::on(
            fake,
            "PUT",
            "/api/v1/orgs/acme/unblock/mallory",
            testing::empty(),
        ));
        let api = testing::api(fake.clone());

        api.user().block_user("mallory").await.unwrap();
        api.user().unblock_user("mallory").await.unwrap();
        api.org().block_user("acme", "mallory").await.unwrap();
        api.org().unblock_user("acme", "mallory").await.unwrap();

        let seen: Vec<String> =
            fake.calls().into_iter().map(|c| format!("{} {}", c.method.as_str(), c.path)).collect();
        insta::assert_snapshot!(seen.join("\n"));
    }

    /// The reason this command exists: the API answers with ids only, so a human `list` that did
    /// not resolve them would print `4` and `9` and be useless.
    #[tokio::test]
    async fn list_turns_block_ids_into_logins() {
        let fake = testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/user/list_blocked",
            testing::one_page(BLOCKED),
        );
        let fake = Arc::new(resolver(fake));
        let api = testing::api(fake);
        let globals = GlobalOpts::default();
        let (mut emit, buf) = buffered(&globals);
        list(&api, None, &globals, &mut emit).await.unwrap();
        // The deleted account keeps its id rather than vanishing from the list.
        insta::assert_snapshot!(buf.text());
    }

    /// Bug this prevents: the concurrent id lookups deciding the row order.
    ///
    /// The lookups run `LOOKUPS_AT_ONCE` at a time, so the answers no longer arrive in the order
    /// they were asked for. `buffered` re-serialises them onto the listing's order; a
    /// `buffer_unordered` would print whichever account the server answered for first, so the
    /// same blocklist would render differently from one invocation to the next.
    ///
    /// Ten accounts — more than one `buffered` wave, so the wave boundary is covered — whose ids
    /// are shuffled and whose logins sort in the opposite direction to their ids. The expected
    /// order is therefore neither id order nor alphabetical order, only the listing's own, so a
    /// row/lookup mis-zip or any ordering rule keyed on the *data* fails here.
    ///
    /// What it honestly cannot catch is completion-order reordering: `FakeTransport` answers
    /// synchronously, so every lookup is ready on its first poll and `buffer_unordered` would
    /// happen to drain in input order too. That half of the property needs a fake that can be
    /// slow; `auth status` has one (a host nothing listens on) and pins it there.
    #[tokio::test]
    async fn the_rendered_rows_follow_the_listing_order_not_the_lookup_order() {
        // `login_for` makes a uid's login sort against its uid: uid 20 becomes u79, uid 1 u98.
        fn login_for(uid: u64) -> String {
            format!("u{:02}", 99 - uid)
        }
        const UIDS: [u64; 10] = [20, 1, 13, 4, 17, 8, 11, 2, 19, 6];

        let listing: String = {
            let rows: Vec<String> = UIDS
                .iter()
                .map(|u| format!(r#"{{"block_id":{u},"created_at":"2024-03-01T09:00:00Z"}}"#))
                .collect();
            format!("[{}]", rows.join(","))
        };
        let fake = testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/user/list_blocked",
            testing::one_page(&listing),
        );
        let fake = Arc::new(testing::on_fn(fake, "GET", "/api/v1/users/search", |call| {
            let uid: u64 = call.query_param("uid").expect("a uid").parse().expect("a number");
            Canned::json(200, format!(r#"{{"ok":true,"data":[{{"login":"{}"}}]}}"#, login_for(uid)))
        }));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts::default();
        let (mut emit, buf) = buffered(&globals);
        list(&api, None, &globals, &mut emit).await.unwrap();
        let out = buf.text();
        let printed: Vec<&str> = out.lines().filter_map(|l| l.split('\t').next()).collect();
        let expected: Vec<String> = UIDS.iter().copied().map(login_for).collect();
        assert_eq!(printed, expected, "rows must follow the listing, not the lookups:\n{out}");
        // Still exactly one lookup per blocked account: concurrency changed the waiting, not the
        // request count the module doc justifies.
        assert_eq!(testing::calls(&fake, "GET", "/api/v1/users/search").len(), UIDS.len());
        assert_eq!(testing::calls(&fake, "GET", "/api/v1/user/list_blocked").len(), 1);
    }

    /// Bug this prevents: inventing a `login` key in `--json` output. `--json` promises the API's
    /// own field names, so the machine path must show `block_id` and make no extra request.
    #[tokio::test]
    async fn json_output_keeps_the_apis_own_shape_and_resolves_nothing() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/user/list_blocked",
            testing::one_page(BLOCKED),
        ));
        let api = testing::api(fake.clone());
        let globals = GlobalOpts { json: Some("block_id".to_owned()), ..GlobalOpts::default() };
        let (mut emit, buf) = buffered(&globals);
        list(&api, None, &globals, &mut emit).await.unwrap();
        assert_eq!(buf.text(), "[{\"block_id\":4},{\"block_id\":9}]\n");
        let lookups = testing::calls(&fake, "GET", "/api/v1/users/search");
        assert!(lookups.is_empty(), "no id lookups under --json: {lookups:?}");
        assert_eq!(testing::calls(&fake, "GET", "/api/v1/user/list_blocked").len(), 1);
    }

    /// Bug this prevents: `--page 2` printing the first page, or an empty page past the end
    /// reading as an empty blocklist.
    #[tokio::test]
    async fn a_page_skips_the_accounts_before_it() {
        let globals = |page: u32| GlobalOpts {
            json: Some("block_id".to_owned()),
            limit: Some(1),
            page: page.to_string().parse().ok(),
            ..GlobalOpts::default()
        };
        for (page, expected) in
            [(1, "[{\"block_id\":4}]\n"), (2, "[{\"block_id\":9}]\n"), (3, "[]\n")]
        {
            let fake = Arc::new(testing::on(
                FakeTransport::new(),
                "GET",
                "/api/v1/user/list_blocked",
                testing::one_page(BLOCKED),
            ));
            let globals = globals(page);
            let (mut emit, buf) = buffered(&globals);
            list(&testing::api(fake), None, &globals, &mut emit).await.unwrap();
            assert_eq!(buf.text(), expected, "page {page}");
        }
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    const BLOCKED: &str = r#"[{"block_id":7,"created_at":"2024-03-01T09:00:00Z"}]"#;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let fake = t::on(t::transport(), "GET", "/api/v1/user/list_blocked", t::one_page(BLOCKED));
        let fake = t::on(fake, "GET", "/api/v1/orgs/acme/list_blocked", t::one_page("[]"));
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/users/search",
            Canned::json(200, r#"{"ok":true,"data":[{"login":"mallory"}]}"#),
        );
        let fake = t::on(fake, "PUT", "/api/v1/user/block/mallory", t::empty());
        let fake = t::on(fake, "PUT", "/api/v1/user/unblock/mallory", t::empty());

        let runs: [&[&str]; 10] = [
            &["block", "list"],
            &["block", "list", "--json", "block_id"],
            &["block", "list", "--jq", ".[].block_id"],
            &["block", "list", "--json"],
            &["block", "list", "--org", "acme"],
            &["block", "list", "--org", "acme", "--json", "block_id"],
            &["block", "add", "mallory"],
            &["block", "add", "mallory", "--json", "block_id"],
            &["block", "remove", "mallory"],
            &["block", "remove", "mallory", "--jq", "."],
        ];
        let fake = Arc::new(fake);
        insta::assert_snapshot!(t::output_report(&runs, &fake, t::checkout));

        // `--output` gets what stdout would have, and stdout gets nothing.
        let (printed, saved) = t::printed_and_saved(&["block", "list"], &fake, t::checkout);
        assert_eq!(printed, saved);
        assert!(!saved.is_empty());
    }
}
