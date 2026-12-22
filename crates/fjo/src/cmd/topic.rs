//! `fjo topic` — a repository's topics.
//!
//! `gh` only reaches topics through `gh repo edit --add-topic`, which means removing one is a
//! different command from adding one and listing them is not a command at all. Forgejo has a
//! proper collection, so this is `list` / `add` / `remove` / `set`.
//!
//! # `set` replaces, `add` and `remove` mutate
//!
//! `PUT /repos/{o}/{r}/topics` replaces the whole list, and that is what `set` is for. `add` and
//! `remove` go through the per-topic `PUT`/`DELETE` routes so that they cannot discard a topic
//! somebody else added between the read and the write — the same reason
//! `docs/porcelain-conventions.md` insists edit commands use `--add-X`/`--remove-X`.
//!
//! # Which topic was rejected
//!
//! Forgejo validates topic names and answers a bad one with `422` and an
//! `{"invalidTopics": […], "message": "…"}` body. `forgejo_core::error::classify` now harvests
//! `invalidTopics` alongside the `message`, so the server's own 422 does name the offending
//! values — reachable today through `fjo raw repo update-topics`.
//!
//! This module still applies Forgejo's own rule — lowercase, trim, then `^[a-z0-9][a-z0-9-]*$`
//! and at most [`MAX_TOPIC_LEN`] characters — *before* sending. The classifier fix retires the
//! first of the three reasons for that and leaves the other two standing:
//!
//! 1. ~~The server's 422 does not say which name was wrong.~~ It does now.
//! 2. **Nothing half-applies.** This is the load-bearing one, and no server-side fix can reach
//!    it: `add` and `remove` are a *loop* of per-topic `PUT`/`DELETE` calls (see below), so
//!    `fjo topic add good bad` without this check adds `good`, then fails — leaving the
//!    repository in a state the user did not ask for and did not see coming. `set` is one
//!    request and would be atomic on its own, but having `set` validate and `add` not would be
//!    a worse tool than having both.
//! 3. **It costs no request**, so a typo is caught offline and instantly, and the rule can say
//!    *which* rule was broken — `contains ' '` — which the server's `invalidTopics` never does.
//!
//! The server stays authoritative: a name this rule accepts and Forgejo refuses still surfaces
//! the server's own message.
//!
//! # The refusal is a usage error, not a validation error
//!
//! Because the check happens here, **no request is made** — so this must not borrow
//! [`forgejo_core::ErrorKind::Validation`], whose renderer states "(HTTP 422)" and "the request reached the
//! server and its contents were rejected". Both sentences would be false, and an error that
//! misdescribes what just happened sends the reader to the server's logs to look for a request
//! that was never sent. It is a [`forgejo_core::ErrorKind::Usage`] — the command line named something the
//! command cannot use — which is also what the sibling [`MAX_TOPICS`] check already returns.

use clap::{Args as ClapArgs, Subcommand};
use forgejo_client::Api;
use forgejo_client::forgejo_model::RepoTopicOptions;
use forgejo_core::error::Result;
use forgejo_core::types::RepoSlug;

use crate::args::YesArg;
use crate::cmd::support::steps::Steps;
use crate::cmd::support::{self, Emit, FieldTable, Prepared, Window};
use crate::global::GlobalOpts;

/// Forgejo's limit on one topic name, from its own model validation.
pub const MAX_TOPIC_LEN: usize = 35;

/// Forgejo's limit on how many topics one repository may carry.
pub const MAX_TOPICS: usize = 25;

const OP_LIST: &str = "repoListTopics";

#[derive(Debug, ClapArgs)]
pub struct Args {
    #[command(subcommand)]
    pub command: Cmd,
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// List the repository's topics
    List,
    /// Add topics, leaving the existing ones alone
    Add(NamesArgs),
    /// Remove topics, leaving the rest alone
    Remove(NamesArgs),
    /// Replace the whole topic list with exactly these names
    Set(SetArgs),
}

#[derive(Debug, ClapArgs)]
pub struct NamesArgs {
    /// One or more topic names. Names are lowercased for you, as Forgejo does.
    #[arg(value_name = "TOPIC", value_parser = crate::args::topic_name, required = true)]
    pub topics: Vec<String>,
}

#[derive(Debug, ClapArgs)]
pub struct SetArgs {
    /// The complete new topic list. Pass none, with --yes, to clear every topic.
    #[arg(value_name = "TOPIC", value_parser = crate::args::topic_name)]
    pub topics: Vec<String>,

    #[command(flatten)]
    pub yes: YesArg,
}

pub fn run(globals: &GlobalOpts, args: &Args) -> Result<()> {
    // Every leaf prints the resulting list, so every leaf selects from the list's fields: the
    // write routes answer 204, and what follows them is the list `list` shows.
    let Prepared::Ready(emit) = Emit::prepare(globals, FieldTable::Op(OP_LIST))? else {
        return Ok(());
    };

    // Validated before the runtime exists, so a bad name costs no request and no configuration.
    let names = match &args.command {
        Cmd::Add(a) | Cmd::Remove(a) => normalize(&a.topics)?,
        Cmd::Set(a) => {
            let names = normalize(&a.topics)?;
            if names.len() > MAX_TOPICS {
                return Err(support::usage(format!(
                    "Forgejo allows at most {MAX_TOPICS} topics on a repository, and this is {}",
                    names.len()
                )));
            }
            names
        }
        Cmd::List => Vec::new(),
    };

    support::in_runtime(globals, emit, async |rt, emit| {
        let api = support::api(rt);
        let slug = rt.repo(globals)?.slug.clone();

        match &args.command {
            Cmd::List => {
                let window = Window::whole(globals);
                show(emit, window, &fetch(&api, &slug, window).await?)
            }
            Cmd::Add(_) => {
                let steps = each(&slug, &names, ("add", "added"), async |name| {
                    api.repo().add_topic(&slug.owner, &slug.name, name).await
                })
                .await?;
                emit.done(&plural("added", &names));
                show_now(emit, &api, &slug, &steps).await
            }
            Cmd::Remove(_) => {
                let steps = each(&slug, &names, ("remove", "removed"), async |name| {
                    api.repo().delete_topic(&slug.owner, &slug.name, name).await
                })
                .await?;
                emit.done(&plural("removed", &names));
                show_now(emit, &api, &slug, &steps).await
            }
            Cmd::Set(a) => {
                if names.is_empty() {
                    support::confirm(
                        a.yes,
                        support::Action::Fragment(&format!("remove every topic from {slug}")),
                    )?;
                }
                let body = RepoTopicOptions { topics: Some(names.clone()) };
                api.repo().update_topics(&slug.owner, &slug.name, &body).await?;
                let mut steps = Steps::default();
                steps.done(format!("{slug} now has {}", plural_count(names.len())));
                emit.done(&format!("{slug} now has {}", plural_count(names.len())));
                show_now(emit, &api, &slug, &steps).await
            }
        }
    })
}

/// `act` on each of `names`, one request each: the first that fails ends the command, with the
/// names before it said to be done and a command for the rest. `verb` is the subcommand, and
/// what it does to a topic.
async fn each(
    slug: &RepoSlug,
    names: &[String],
    (verb, done): (&str, &str),
    act: impl AsyncFn(&str) -> Result<()>,
) -> Result<Steps> {
    let mut steps = Steps::default();
    for (i, name) in names.iter().enumerate() {
        act(name).await.map_err(|e| {
            let retry = support::command(&format!("topic {verb}")).with_repo(slug);
            let retry = names[i..].iter().fold(retry, |cmd, name| cmd.operand(name));
            steps.failed(format!("{verb} topic {name}"), e, [retry.into()])
        })?;
        steps.done(format!("topic {name} was {done}"));
    }
    Ok(steps)
}

/// The list as it is once `steps` are done: read again, since the write routes answer nothing.
async fn show_now(emit: &mut Emit, api: &Api, slug: &RepoSlug, steps: &Steps) -> Result<()> {
    let topics = fetch(api, slug, Window::ALL).await.map_err(|e| {
        let retry = support::command("topic list").with_repo(slug);
        steps.failed("read the topics back", e, [retry.into()])
    })?;
    show(emit, Window::ALL, &topics)
}

/// The repository's topics, as the API returns them.
async fn fetch(api: &Api, slug: &RepoSlug, window: Window) -> Result<Vec<String>> {
    let topics = window.pages(api.client(), async |page, limit| {
        let q = forgejo_client::query::RepoListTopicsQuery { page: Some(page), limit };
        Ok((api.repo().list_topics(&slug.owner, &slug.name, &q).await?.topics, None))
    });
    Ok(topics.await?.0)
}

/// Human output is one topic per line; `--json` keeps the API's `{"topics": […]}` envelope so
/// that `--json topics` and `fjo raw repo list-topics --json topics` agree.
fn show(emit: &mut Emit, window: Window, topics: &[String]) -> Result<()> {
    if emit.machine() {
        return emit.json(&serde_json::json!({ "topics": topics }));
    }
    if topics.is_empty() {
        return emit.empty(&window.empty_note(None, "no topics".to_owned()));
    }
    emit.value(serde_json::json!({ "topics": topics }), |table| {
        for t in topics {
            table.row([t.clone()]);
        }
    })
}

// ------------------------------------------------------------------------------- validation

/// Normalise and validate a list of topic names the way Forgejo does.
///
/// Normalisation is `trim` then `to_lowercase`, matching the server: `fjo topic add Rust` and
/// `fjo topic add rust` are the same request, and echoing back `Rust` when the repository now
/// carries `rust` would be a small lie the user would later trip over.
fn normalize(input: &[String]) -> Result<Vec<String>> {
    let mut bad: Vec<String> = Vec::new();
    let mut out: Vec<String> = Vec::new();
    for raw in input {
        let name = raw.trim().to_lowercase();
        match reject(&name) {
            Some(why) => bad.push(format!("{raw:?} {why}")),
            // A repeated name is not an error; it is one topic.
            None if out.contains(&name) => {}
            None => out.push(name),
        }
    }
    if !bad.is_empty() {
        // One line, lowercase, and it says what did *not* happen. A `Usage` message is the whole
        // explanation the user gets, so the "nothing was sent" half belongs in it: without that
        // sentence the natural reading of a rejection is that the server did the rejecting.
        let subject = match bad.len() {
            1 => "that is not a topic name Forgejo accepts".to_owned(),
            n => format!("{n} of those are not topic names Forgejo accepts"),
        };
        return Err(support::usage(format!("{subject}. No request was made: {}", bad.join("; "))));
    }
    Ok(out)
}

/// Why Forgejo would refuse this name, or `None` if it would accept it.
///
/// Kept as one function returning the *reason* rather than a bool, so the error can say which
/// rule was broken instead of restating the regex at the user.
fn reject(name: &str) -> Option<String> {
    if name.is_empty() {
        return Some("a topic name cannot be empty".to_owned());
    }
    if name.chars().count() > MAX_TOPIC_LEN {
        return Some(format!(
            "{} characters; Forgejo allows at most {MAX_TOPIC_LEN}",
            name.chars().count()
        ));
    }
    let first = name.chars().next()?;
    if !first.is_ascii_alphanumeric() {
        return Some(format!("starts with {first:?}; a topic must start with a letter or a digit"));
    }
    if let Some(c) = name.chars().find(|c| !c.is_ascii_alphanumeric() && *c != '-') {
        return Some(format!("contains {c:?}; a topic may only hold letters, digits and hyphens"));
    }
    None
}

fn plural(verb: &str, names: &[String]) -> String {
    format!("{verb} {}: {}", plural_count(names.len()), names.join(", "))
}

fn plural_count(n: usize) -> String {
    if n == 1 { "1 topic".to_owned() } else { format!("{n} topics") }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::support::testing;
    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::Canned;
    use std::sync::Arc;

    /// The bug this exists to prevent: reporting a bad topic without saying which of the names
    /// was wrong, or which rule it broke.
    #[test]
    fn a_rejected_topic_name_says_which_topic_and_which_rule() {
        let e = normalize(&[
            "rust".to_owned(),
            "not a topic".to_owned(),
            "-leading-hyphen".to_owned(),
            "x".repeat(36),
        ])
        .unwrap_err();
        let message = e.to_string();
        assert!(!message.contains("rust\""), "the good name must not be reported: {message}");
        insta::assert_snapshot!(message);
    }

    /// Bug this prevents — the reported one. The validation never sends a request, so borrowing
    /// `Validation` made the tool print "(HTTP 422)" and "the request reached the server and its
    /// contents were rejected" about a round trip that provably did not happen (it is absent from
    /// the server's own access log). A client-side refusal is a `Usage` error: exit 2, and a
    /// message that says nothing was sent.
    #[test]
    fn a_client_side_refusal_claims_no_http_round_trip() {
        let e = normalize(&["not a topic".to_owned()]).unwrap_err();
        assert!(
            matches!(&*e.kind, forgejo_core::ErrorKind::Usage(_)),
            "a check that sends nothing must not be a server-side Validation: {:?}",
            e.kind
        );
        assert_eq!(e.exit_code(), 2, "a bad command line is exit 2");

        let rendered =
            forgejo_core::error::render::render(&e, forgejo_core::error::render::Color::Never);
        for lie in ["422", "reached the server"] {
            assert!(!rendered.contains(lie), "{lie:?} is not true of this error:\n{rendered}");
        }
    }

    #[test]
    fn names_are_lowercased_trimmed_and_deduplicated_like_the_server_does() {
        assert_eq!(
            normalize(&["Rust".to_owned(), " cli ".to_owned(), "RUST".to_owned()]).unwrap(),
            vec!["rust".to_owned(), "cli".to_owned()]
        );
        // Hyphens and digits are legal anywhere but the first character.
        assert_eq!(normalize(&["c99-tools".to_owned()]).unwrap(), vec!["c99-tools".to_owned()]);
    }

    /// Bug this prevents: `add` going through the replace-everything `PUT /topics`, which
    /// discards any topic added by someone else since the list was read.
    #[tokio::test]
    async fn add_uses_the_per_topic_route_not_the_replace_route() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "PUT",
            "/api/v1/repos/acme/widget/topics/rust",
            testing::empty(),
        ));
        let api = testing::api(fake.clone());
        api.repo().add_topic("acme", "widget", "rust").await.unwrap();
        assert_eq!(fake.calls().len(), 1);
        assert_eq!(fake.calls()[0].path, "/api/v1/repos/acme/widget/topics/rust");
        assert!(fake.calls()[0].method == "PUT");
    }

    /// Bug this prevents: `set` sending the topics as a query string or as bare strings, which
    /// the API answers with a 422 that says nothing useful.
    #[tokio::test]
    async fn set_sends_the_whole_list_in_one_body() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "PUT",
            "/api/v1/repos/acme/widget/topics",
            testing::empty(),
        ));
        let api = testing::api(fake.clone());
        let body = RepoTopicOptions { topics: Some(vec!["rust".into(), "cli".into()]) };
        api.repo().update_topics("acme", "widget", &body).await.unwrap();
        let sent: serde_json::Value = serde_json::from_str(&fake.calls()[0].body_str()).unwrap();
        assert_eq!(sent, serde_json::json!({"topics": ["rust", "cli"]}));
    }

    #[tokio::test]
    async fn list_renders_one_topic_per_line_and_keeps_the_json_envelope() {
        let fake = Arc::new(testing::on(
            FakeTransport::new(),
            "GET",
            "/api/v1/repos/acme/widget/topics",
            Canned::json(200, r#"{"topics":["cli","forgejo","rust"]}"#),
        ));
        let api = testing::api(fake);
        let slug: RepoSlug = "acme/widget".parse().unwrap();
        let topics = fetch(&api, &slug, Window::ALL).await.unwrap();

        let human = testing::emitted(
            &GlobalOpts::default(),
            crate::cmd::support::FieldTable::REPORTS,
            &crate::output::Term::piped(),
            |e| show(e, Window::ALL, &topics),
        );
        assert_eq!(human, "cli\nforgejo\nrust\n");

        let g = GlobalOpts { json: Some("topics".into()), ..GlobalOpts::default() };
        let json =
            testing::emitted(&g, FieldTable::Op(OP_LIST), &crate::output::Term::piped(), |e| {
                show(e, Window::ALL, &topics)
            });
        assert_eq!(json, "{\"topics\":[\"cli\",\"forgejo\",\"rust\"]}\n");
    }
}

#[cfg(test)]
mod output_contract {
    use std::sync::Arc;

    use forgejo_core::http::transport::Canned;

    use crate::cmd::support::testing as t;

    /// Human (piped), `--json <fields>`, `--jq`, bare `--json`, and the empty list, per leaf.
    #[test]
    fn every_leaf_in_every_output_mode() {
        let topics = Canned::json(200, r#"{"topics":["cli","rust"]}"#);
        let fake = t::on(t::transport(), "GET", "/api/v1/repos/o/r/topics", topics);
        let fake = t::on(
            fake,
            "GET",
            "/api/v1/repos/o/empty/topics",
            Canned::json(200, r#"{"topics":[]}"#),
        );
        let fake = t::on(fake, "PUT", "/api/v1/repos/o/r/topics/cli", t::empty());
        let fake = t::on(fake, "DELETE", "/api/v1/repos/o/r/topics/cli", t::empty());
        let fake = t::on(fake, "PUT", "/api/v1/repos/o/r/topics", t::empty());

        let runs: [&[&str]; 14] = [
            &["topic", "list"],
            &["topic", "list", "--json", "topics"],
            &["topic", "list", "--jq", ".topics[0]"],
            &["topic", "list", "--json"],
            &["topic", "list", "-R", "o/empty"],
            &["topic", "list", "-R", "o/empty", "--json", "topics"],
            &["topic", "add", "cli"],
            &["topic", "add", "cli", "--json", "topics"],
            &["topic", "add", "cli", "--jq", ".topics"],
            &["topic", "remove", "cli"],
            &["topic", "remove", "cli", "--jq", ".topics"],
            &["topic", "set", "cli", "rust"],
            &["topic", "set", "cli", "rust", "--json"],
            &["topic", "set", "cli", "rust", "--jq", ".topics | length"],
        ];
        let fake = Arc::new(fake);
        insta::assert_snapshot!(t::output_report(&runs, &fake, t::checkout));

        // `--output` gets what stdout would have, and stdout gets nothing.
        let (printed, saved) = t::printed_and_saved(&["topic", "add", "cli"], &fake, t::checkout);
        assert_eq!(printed, saved);
        assert!(!saved.is_empty());

        // Bug this prevents: a repository with no topics leaving an earlier run's topics in
        // `--output`'s file, read by a script as this repository's.
        assert_eq!(
            t::saved_over_stale(&["topic", "list", "-R", "o/empty"], &fake, t::checkout),
            ""
        );
    }
}
