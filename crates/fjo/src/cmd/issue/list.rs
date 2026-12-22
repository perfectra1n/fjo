//! `fjo issue list`, and the table of issues `fjo milestone issues` prints too.
//!
//! **It sends `type=issues`.** `GET /repos/{o}/{r}/issues` answers with pull requests as well, so
//! without it `fjo issue list` would show pull requests, and `fjo issue close` on one of them is
//! refused. `--kind` asks for them.

use forgejo_client::query::IssueListIssuesQuery;
use forgejo_core::error::{Error, Result};
use forgejo_model::Issue;
use futures::TryStreamExt;

use super::ListArgs;
use super::shared::Cx;
use crate::args::{IssueKind, UserArg, check_window, resolve_users};
use crate::cmd::support;
use crate::cmd::support::filters::{self, RepoFilters, UsersInQuery};
use crate::cmd::support::render::Blank;
use crate::global::GlobalOpts;
use crate::output::Term;
use crate::output::table::Table;

pub async fn list(cx: &mut Cx, globals: &GlobalOpts, a: &ListArgs) -> Result<()> {
    check_window(a.since.as_ref(), a.until.as_ref())?;
    if a.web {
        return open_list(cx, a).await;
    }
    let support::Fetched { items: issues, total, window } = matching(cx, globals, a).await?;
    cx.trace(&format!("{} issue(s) after a cap of {}", issues.len(), window.cap()));

    if cx.emit.machine() {
        return cx.emit.json(&issues);
    }
    let repo = cx.repo()?.clone();
    let (one, many) = a.kind.noun();
    if issues.is_empty() {
        let otherwise = format!("no {} {many} in {repo}", a.state.as_query());
        support::note(&cx.term, &window.empty_note(total, otherwise));
    }
    let n = total.unwrap_or(issues.len() as u64);
    let noun = format!("{} {} in {repo}", a.state.as_query(), if n == 1 { one } else { many });
    let term = *cx.emit.term();
    // Still exit 0, with an empty table: emptiness is not an error.
    cx.emit.one(&issues, |table| {
        if issues.is_empty() {
            return;
        }
        rows(table, &issues, &term, a.kind);
        table.banner(support::banner(issues.len(), total, &noun));
    })
}

/// The issues that match every filter of `a`, whose names are looked up first.
async fn matching(cx: &Cx, globals: &GlobalOpts, a: &ListArgs) -> Result<support::Fetched<Issue>> {
    let words = UsersInQuery::of(a.search.as_slice());
    words.look_up(&cx.api).await?;
    let named = RepoFilters::resolve(&cx.api, cx.repo()?, &a.label, &a.milestone).await?;
    let users = Users::of(cx, a).await?;
    let query = list_query(a, &users, &named);
    let window = support::Window::new(globals);
    let (owner, name, ops) = (cx.owner()?, cx.name()?, cx.api.issue());
    let stream = ops.list_issues(owner, name, &query);
    let fetched = if a.no_assignee {
        // Forgejo has no filter for it, so it is applied while the list is walked: `-L 5` is five
        // unassigned issues, not five issues less the assigned ones. Nor does it count them.
        let unassigned = stream.try_filter(|i| std::future::ready(i.assignees.is_empty()));
        window.drain(unassigned).await.map(|items| support::Fetched { items, total: None, window })
    } else {
        support::fetch(globals, window, stream, |p| ops.list_issues_page(owner, name, &query, p))
            .await
    };
    let support::Fetched { items, total, window } = match fetched {
        Ok(fetched) => fetched,
        Err(e) => return Err(users.blamed_for(cx, e).await),
    };
    // Forgejo leaves out a filter it does not understand, and says nothing: what it answered is
    // held against what was asked.
    if let Some(login) = &users.author {
        filters::by_author(&cx.api, login, &items).await?;
    }
    let items = words.kept(&cx.api, a.search.as_deref(), items).await?;
    let items = named.kept(&cx.api, a.search.as_deref(), items).await?;
    Ok(support::Fetched { items, total, window })
}

/// Open the page that lists what `a` asks for, as far as it can.
async fn open_list(cx: &Cx, a: &ListArgs) -> Result<()> {
    let several = a.milestone.len() > 1;
    support::left_behind(
        "issue list",
        &[
            ("--kind all", a.kind == IssueKind::All),
            ("--no-assignee", a.no_assignee),
            ("--mention", a.mention.is_some()),
            ("more than one --milestone", several),
            ("--since", a.since.is_some()),
            ("--until", a.until.is_some()),
        ],
    );
    let filters = support::ListPage {
        state: a.state.as_query(),
        search: a.search.as_deref(),
        labels: &a.label,
        milestone: a.milestone.first().filter(|_| !several).map(String::as_str),
        author: a.author.as_ref(),
        assignee: a.assignee.as_ref(),
    };
    let page = match a.kind {
        IssueKind::Pulls => "pulls",
        IssueKind::Issues | IssueKind::All => "issues",
    };
    let query = filters.query(&cx.api, cx.repo()?).await?;
    cx.interact.open(&cx.web.clone().repo(cx.repo()?)?.segment(page)?.query(&query))
}

/// The logins the user filters name, `@me` looked up.
struct Users {
    assignee: Option<String>,
    author: Option<String>,
    mention: Option<String>,
}

impl Users {
    async fn of(cx: &Cx, a: &ListArgs) -> Result<Self> {
        // One `GET /user` however many of these say `@me`.
        let wanted = [a.assignee.clone(), a.author.clone(), a.mention.clone()];
        let given: Vec<UserArg> = wanted.iter().flatten().cloned().collect();
        let mut logins = resolve_users(&cx.api, &given).await?.into_iter();
        let [assignee, author, mention] = wanted.map(|user| user.and_then(|_| logins.next()));
        Ok(Self { assignee, author, mention })
    }

    /// `e`, or that one of these users does not exist when that may be what a 404 was about.
    async fn blamed_for(&self, cx: &Cx, e: Error) -> Error {
        if e.answered_not_found() {
            for login in [&self.assignee, &self.author, &self.mention].into_iter().flatten() {
                if let Err(missing) = filters::exists(&cx.api, login).await {
                    return missing;
                }
            }
        }
        e
    }
}

/// The `GET /issues` query `a`'s filters describe.
fn list_query(a: &ListArgs, users: &Users, named: &RepoFilters) -> IssueListIssuesQuery {
    IssueListIssuesQuery {
        state: Some(a.state.as_query().to_owned()),
        r#type: a.kind.as_query().map(str::to_owned),
        labels: named.labels(),
        milestones: named.milestones(),
        // Both compare the time an issue was last updated.
        since: a.since.map(|t| t.0),
        before: a.until.map(|t| t.0),
        q: a.search.clone(),
        assigned_by: users.assignee.clone(),
        created_by: users.author.clone(),
        mentioned_by: users.mention.clone(),
        ..IssueListIssuesQuery::default()
    }
}

/// `issues` as rows of `table`, with a `KIND` column when the list holds both kinds.
pub fn rows(table: &mut Table, issues: &[Issue], term: &Term, kind: IssueKind) {
    let both = kind == IssueKind::All;
    let mut headers = vec!["NUMBER"];
    if both {
        headers.push("KIND");
    }
    headers.extend(["STATE", "TITLE", "LABELS", "UPDATED"]);
    table.headers(headers);
    for issue in issues {
        let mut row = vec![format!("#{}", issue.number)];
        if both {
            row.push(if issue.pull_request.is_some() { "pr" } else { "issue" }.to_owned());
        }
        let labels = issue.labels.iter().map(|l| support::render::label_chip(term, l));
        row.extend([
            issue.state.to_string(),
            issue.title.clone(),
            labels.collect::<Vec<_>>().join(", "),
            support::render::ago(issue.updated_at.as_ref(), Blank::EmDash),
        ]);
        table.row(row);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use forgejo_core::http::FakeTransport;
    use forgejo_core::http::transport::{Canned, RecordedCall};
    use forgejo_core::types::same_name_ci;

    use super::*;
    use crate::cmd::support::testing as t;

    const ISSUES: &str = "/api/v1/repos/o/r/issues";
    const LABELS: &[&str] = &["a", "b"];
    const MILESTONES: &[(i64, &str)] = &[(7, "v1"), (8, "V2")];

    /// An issue as Forgejo holds it.
    struct Held {
        number: i64,
        by: &'static str,
        assigned: &'static [&'static str],
        labels: &'static [&'static str],
        /// A label the search index still finds it by.
        indexed: &'static [&'static str],
        milestone: Option<(i64, &'static str)>,
        pull: bool,
    }

    const HELD: &[Held] = &[
        Held {
            number: 4,
            by: "Bob",
            assigned: &["ada"],
            labels: &["a", "b"],
            indexed: &[],
            milestone: Some((7, "v1")),
            pull: false,
        },
        Held {
            number: 5,
            by: "ada",
            assigned: &[],
            labels: &["a"],
            indexed: &["b"],
            milestone: Some((8, "V2")),
            pull: false,
        },
        Held {
            number: 6,
            by: "ada",
            assigned: &[],
            labels: &[],
            indexed: &[],
            milestone: None,
            pull: true,
        },
    ];

    impl Held {
        fn json(&self) -> serde_json::Value {
            let named = |name: &&str| serde_json::json!({ "id": 1, "name": name });
            let user = |login: &&str| serde_json::json!({ "id": 2, "login": login });
            serde_json::json!({
                "id": self.number, "number": self.number, "title": "It broke", "state": "open",
                "user": user(&self.by),
                "assignees": self.assigned.iter().map(user).collect::<Vec<_>>(),
                "labels": self.labels.iter().map(named).collect::<Vec<_>>(),
                "milestone": self.milestone.map(|(id, title)| {
                    serde_json::json!({ "id": id, "title": title })
                }),
                "pull_request": self.pull.then(|| serde_json::json!({ "merged": false })),
            })
        }
    }

    /// `GET /repos/o/r/issues` as Forgejo answers it (`ListIssues`): label and milestone names it
    /// does not know are left out of the filter, and a user it does not know is a 404.
    fn listed(c: &RecordedCall) -> Canned {
        let names = |key: &str| -> Vec<String> {
            let value = c.query_param(key).unwrap_or_default().replace("%2C", ",");
            value.split(',').filter(|n| !n.is_empty()).map(str::to_owned).collect()
        };
        let mut labels = names("labels");
        labels.retain(|l| LABELS.contains(&l.as_str()));
        let mut milestones = names("milestones");
        milestones.retain(|m| MILESTONES.iter().any(|(_, title)| title == m));
        let users = ["created_by", "assigned_by", "mentioned_by"].map(|k| c.query_param(k));
        if users.iter().flatten().any(|u| !["bob", "ada"].contains(u)) {
            return Canned::json(404, r#"{"message":"The target couldn't be found."}"#);
        }
        let [author, assignee, _] = users;
        let found: Vec<_> = HELD
            .iter()
            .filter(|h| {
                labels.iter().all(|l| {
                    h.labels.contains(&l.as_str())
                        || (c.query_param("q").is_some() && h.indexed.contains(&l.as_str()))
                }) && (milestones.is_empty()
                    || h.milestone.is_some_and(|(_, t)| milestones.iter().any(|m| m == t)))
                    && author.is_none_or(|login| same_name_ci(h.by, login))
                    && assignee.is_none_or(|login| h.assigned.contains(&login))
                    && match c.query_param("type") {
                        Some("issues") => !h.pull,
                        Some("pulls") => h.pull,
                        _ => true,
                    }
            })
            .map(Held::json)
            .collect();
        t::paged(c, &serde_json::Value::from(found).to_string())
    }

    fn server() -> Arc<FakeTransport> {
        let settings = Canned::json(200, r#"{"max_response_items":50}"#);
        let fake = t::on(t::transport(), "GET", "/api/v1/settings/api", settings);
        let fake = t::on_fn(fake, "GET", ISSUES, listed);
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/labels", |c| {
            t::paged(c, r#"[{"id":1,"name":"a"},{"id":2,"name":"b"}]"#)
        });
        let fake = t::on_fn(fake, "GET", "/api/v1/repos/o/r/milestones", |c| {
            t::paged(c, r#"[{"id":7,"title":"v1"},{"id":8,"title":"V2"}]"#)
        });
        let missing = || Canned::json(404, r#"{"message":"no such name"}"#);
        let mut fake = t::on(fake, "GET", "/api/v1/orgs/o/labels", missing());
        for user in ["bob", "ada"] {
            let body = format!(r#"{{"id":2,"login":"{user}"}}"#);
            fake = t::on(fake, "GET", &format!("/api/v1/users/{user}"), Canned::json(200, body));
        }
        fake = t::on(fake, "GET", "/api/v1/users/typo", missing());
        let me = Canned::json(200, r#"{"id":2,"login":"ada"}"#);
        Arc::new(t::on(fake, "GET", "/api/v1/user", me))
    }

    /// `issue list <flags>`: the numbers listed, what stderr said, and the requests.
    fn run(flags: &[&str]) -> (Result<Vec<i64>>, String, Arc<FakeTransport>) {
        let fake = server();
        let argv = [&["issue", "list", "--json", "number"], flags].concat();
        let t::Said { result, out, err: said } = t::run_both(&argv, &fake, t::checkout);
        let numbers = result.map(|()| {
            let rows: Vec<serde_json::Value> = serde_json::from_str(&out).expect("a JSON list");
            rows.iter().map(|r| r["number"].as_i64().expect("a number")).collect()
        });
        (numbers, said, fake)
    }

    #[test]
    fn each_filter_narrows_the_list() {
        for (flags, found) in [
            (&[][..], &[4, 5][..]),
            (&["--kind", "all"], &[4, 5, 6]),
            (&["--kind", "pulls"], &[6]),
            (&["-l", "a", "-l", "b"], &[4]),
            (&["-m", "v1"], &[4]),
            (&["-m", "v1", "-m", "V2"], &[4, 5]),
            (&["-A", "@me"], &[5]),
            (&["-a", "ada"], &[4]),
            (&["--no-assignee"], &[5]),
            (&["--no-assignee", "--kind", "all", "-L", "2"], &[5, 6]),
        ] {
            assert_eq!(run(flags).0.unwrap(), found, "{flags:?}");
        }
    }

    /// Bug this prevents: Forgejo leaving out a label or milestone it does not know, whose name
    /// may only be written in another case, and every issue printed as if it matched.
    #[test]
    fn a_name_that_does_not_exist_is_refused_before_anything_is_listed() {
        for (flags, says) in [
            (&["-l", "a", "-l", "typo"][..], "it has: a, b"),
            (&["-l", "A"], "did you mean \"a\"?"),
            (&["-m", "v9"], "it has: V2, v1"),
            (&["-m", "V1"], "did you mean \"v1\"?"),
            (&["-l", ""], "no name"),
        ] {
            let (result, _, fake) = run(flags);
            let e = result.expect_err("refused");
            assert_eq!(e.exit_code(), 2, "{flags:?}: {e}");
            assert!(e.to_string().contains(says), "{flags:?}: {e}");
            assert!(t::calls(&fake, "GET", ISSUES).is_empty(), "{flags:?}");
        }
    }

    #[test]
    fn a_user_who_does_not_exist_is_named() {
        for flags in [
            &["-A", "typo"][..],
            &["-a", "typo"],
            &["--mention", "typo"],
            // One that exists does not hide the other.
            &["-A", "ada", "--mention", "typo"],
            // Forgejo skips an unknown login in a query, and answers with everything.
            &["-S", "assignee:typo"],
            &["-S", "mentions:typo"],
        ] {
            let e = run(flags).0.expect_err("refused");
            assert_eq!(e.exit_code(), 5, "{flags:?}: {e}");
            assert!(e.to_string().contains("typo"), "{flags:?}: {e}");
        }
    }

    /// The search index is behind when a label was just taken off: that issue is left out.
    #[test]
    fn an_issue_that_no_longer_matches_is_left_out() {
        let (found, said, _) = run(&["-l", "b", "-S", "broke"]);
        assert_eq!(found.unwrap(), [4]);
        assert!(said.contains("left out 1"), "{said}");
    }

    #[test]
    fn the_time_window_is_sent_and_a_backwards_one_refused() {
        let (_, _, fake) =
            run(&["--since", "2026-01-01T00:00:00Z", "--until", "2026-02-01T00:00:00Z"]);
        let sent = &t::calls(&fake, "GET", ISSUES)[0].query;
        assert!(sent.contains("since=2026-01-01") && sent.contains("before=2026-02-01"), "{sent}");
        let (result, _, fake) = run(&["--since", "2026-02-01", "--until", "2026-01-01"]);
        assert_eq!(result.expect_err("backwards").exit_code(), 2);
        assert!(t::requests(&fake).is_empty());
    }

    /// A list of both kinds says which each row is: only one of them takes the `issue` verbs.
    #[test]
    fn a_list_of_both_kinds_says_which_is_which() {
        let table = |flags: &[&str]| {
            let argv = [&["issue", "list"], flags].concat();
            let (result, out) = t::run_captured(&argv, server(), t::checkout);
            result.unwrap();
            out.lines()
                .map(|l| l.split('\t').take(2).collect::<Vec<_>>().join(" "))
                .collect::<Vec<_>>()
        };
        assert_eq!(table(&["--kind", "all"]), ["#4 issue", "#5 issue", "#6 pr"]);
        assert_eq!(table(&[]), ["#4 open", "#5 open"]);
    }

    #[test]
    fn the_page_is_the_one_for_the_kind_and_says_what_it_cannot_show() {
        let open = |flags: &[&str]| {
            let argv = [&["issue", "list", "-w"], flags].concat();
            let t::Said { result, out, err: said } = t::run_both(&argv, &server(), t::checkout);
            result.unwrap();
            (out, said)
        };
        let (out, said) = open(&["--kind", "pulls", "-m", "v1"]);
        assert!(out.contains("/o/r/pulls?") && out.contains("milestone=7"), "{out}");
        assert!(!said.contains("cannot be given"), "{said}");
        let (out, said) = open(&["-m", "v1", "-m", "V2", "--no-assignee"]);
        assert!(!out.contains("milestone="), "{out}");
        assert!(said.contains("--no-assignee, more than one --milestone"), "{said}");
    }
}
